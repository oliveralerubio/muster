//! Who waits for whom while an approved secret is being read. The fake vendor
//! CLI stays inside its read until the test lets it go, so every order below is
//! forced, never timed: the deadlines only turn a deadlock into a failure.
use crate::support;

use std::fs::{self, File, TryLockError};
use std::path::PathBuf;
use std::process::Output;
use std::thread;
use std::time::{Duration, Instant};

use muster::secret_leases::{Data, Lease, Store};
use support::MusterEnv;

const REFERENCE: &str = "op://team/item/credential";
const DEADLINE: Duration = Duration::from_secs(60);

struct Machine {
    env: MusterEnv,
}

/// Lets every fake vendor CLI finish, also when the test fails.
struct Release<'a>(&'a Machine);
impl Drop for Release<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.0.reads().join("go"), "");
    }
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            env: MusterEnv::new(),
        };
        machine.ok(&["init", "--yes", "--machine", "laptop"]);
        let manifest = machine.env.config_dir().join("muster.toml");
        let mut text = fs::read_to_string(&manifest).unwrap();
        text.push_str(&format!(
            "\n[secrets.\"{REFERENCE}\"]\nallow = [\"claude\"]\napproval = \"each\"\n"
        ));
        fs::write(manifest, text).unwrap();
        machine.ok(&["trust", "resign", "--yes"]);
        fs::create_dir(machine.reads()).unwrap();
        machine.env.fake_exe(
            "op",
            &format!(
                r#"cd '{}' || exit 1
: > "in.$$"
tries=0
while [ ! -e go ]; do
  tries=$((tries + 1)); [ "$tries" -lt 6000 ] || exit 1
  sleep 0.02
done
printf value"#,
                machine.reads().display()
            ),
        );
        machine
    }

    fn state(&self) -> PathBuf {
        self.env.path().join(".local/state/muster")
    }

    /// Where the fake vendor CLI marks each read it is inside of.
    fn reads(&self) -> PathBuf {
        self.env.path().join("reads")
    }

    fn reads_started(&self) -> usize {
        let names = fs::read_dir(self.reads()).unwrap();
        names
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with("in.")
            })
            .count()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.env.run(args).timeout(DEADLINE).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        out
    }

    /// Starts an MCP server that needs the secret.
    fn launch(&self) -> Output {
        let binding = format!("TOKEN={REFERENCE}");
        self.run(&[
            "secret", "exec", "--agent", "claude", "--env", &binding, "--", "true",
        ])
    }

    fn approve(&self) {
        let refused = self.launch();
        assert_refused(&refused);
        let mut store = Store::open(&self.state()).unwrap();
        let id = store.data.requests[0].id.clone();
        store
            .approve(&self.state(), &id, None, "human", &self.env.config_dir())
            .unwrap();
    }

    /// Whether a command is queued for the lease lock, or was a moment ago.
    fn someone_waits(&self) -> bool {
        File::open(self.state().join("secret-leases.gate"))
            .is_ok_and(|gate| matches!(gate.try_lock(), Err(TryLockError::WouldBlock)))
    }

    /// The audited secret events, oldest first.
    fn audit(&self) -> Vec<String> {
        muster::audit::events(&self.state())
            .unwrap()
            .iter()
            .filter_map(|e| e["action"].as_str())
            .filter(|action| action.starts_with("secret."))
            .map(str::to_owned)
            .collect()
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE / 2;
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_refused(out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{stderr}");
    assert!(stderr.contains("secret_approval_required"), "{stderr}");
}

#[test]
fn approved_reads_overlap_and_listing_waits_for_none() {
    let machine = Machine::new();
    machine.approve();
    thread::scope(|scope| {
        let release = Release(&machine);
        let servers = [(); 2].map(|()| scope.spawn(|| machine.launch()));
        // Neither read ends before both have begun.
        wait_until("two reads at the same moment", || {
            machine.reads_started() == 2
        });
        for args in [
            &["status"][..],
            &["doctor", "--offline"],
            &["secret", "requests"],
            &["secret", "leases"],
        ] {
            let out = machine.run(args);
            assert!(out.status.code().is_some(), "{args:?} waited for a read");
        }
        drop(release);
        for server in servers {
            assert!(server.join().unwrap().status.success());
        }
    });
    assert_eq!(
        machine.audit(),
        [
            "secret.request",
            "secret.approve",
            "secret.exec",
            "secret.exec"
        ]
    );
}

#[test]
fn a_revoke_waits_for_reads_in_progress_and_goes_before_later_ones() {
    let machine = Machine::new();
    machine.approve();
    thread::scope(|scope| {
        let release = Release(&machine);
        let servers = [(); 2].map(|()| scope.spawn(|| machine.launch()));
        wait_until("two reads at the same moment", || {
            machine.reads_started() == 2
        });
        let revoke = scope.spawn(|| machine.run(&["secret", "revoke", "--all", "--yes"]));
        wait_until("the revoke queues", || {
            assert!(!revoke.is_finished(), "the revoke did not wait");
            machine.someone_waits()
        });
        // The approval is still in the file, but this one is behind the revoke.
        let late = scope.spawn(|| machine.launch());
        machine.ok(&["status"]);
        assert!(!revoke.is_finished(), "the revoke did not wait");
        drop(release);
        for server in servers {
            assert!(server.join().unwrap().status.success());
        }
        assert!(revoke.join().unwrap().status.success());
        assert_refused(&late.join().unwrap());
    });
    assert_eq!(machine.reads_started(), 2, "a read began after the revoke");
    assert_eq!(
        machine.audit()[2..],
        [
            "secret.exec",
            "secret.exec",
            "secret.revoke",
            "secret.request"
        ]
    );
}

#[test]
fn servers_refused_at_once_share_one_request() {
    let machine = Machine::new();
    thread::scope(|scope| {
        let servers = [(); 8].map(|()| scope.spawn(|| machine.launch()));
        for server in servers {
            assert_refused(&server.join().unwrap());
        }
    });
    let store = Store::open(&machine.state()).unwrap();
    assert_eq!(store.data.requests.len(), 1);
    assert_eq!(machine.audit(), ["secret.request"]);
}

#[test]
fn a_missing_approval_is_checked_again_under_the_exclusive_lock() {
    let machine = Machine::new();
    drop(Release(&machine));
    // Another command (any version: it only knows this lock) is in the middle.
    drop(Store::open(&machine.state()).unwrap());
    let lock = File::open(machine.state().join("secret-leases.lock")).unwrap();
    lock.lock_shared().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| machine.launch());
        wait_until("the server queues to record its request", || {
            assert!(!server.is_finished(), "it did not wait");
            machine.someone_waits()
        });
        let now = muster::secret_leases::now();
        let data = Data {
            requests: Vec::new(),
            leases: vec![Lease {
                id: "granted-meanwhile".into(),
                reference: REFERENCE.into(),
                agent: "claude".into(),
                project: None,
                granted_at: now,
                expires_at: now + 900,
                granted_by: "human".into(),
            }],
        };
        let new = machine.state().join("leases.new");
        fs::write(&new, serde_json::to_vec(&data).unwrap()).unwrap();
        fs::rename(new, machine.state().join("secret-leases.json")).unwrap();
        lock.unlock().unwrap();
        assert!(server.join().unwrap().status.success());
    });
    assert_eq!(machine.audit(), ["secret.exec"]);
}
