//! `muster sync` downloads from the Git remote before it takes the mutation
//! lock, so a remote that is slow or never answers blocks no other command.
//! The fake `ssh` here logs every connection and can hold one open until the
//! test lets it go: the tests wait for events, never for time to pass.
#![cfg(unix)]

use crate::support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use support::MusterEnv;

/// `$T` is the directory of the remote. A non-empty `hold-before` or
/// `hold-after` holds one connection before or after the repository answered.
const SSH: &str = r#"for a; do c=$a; done
case "$c" in *upload-pack*) echo fetch ;; *) echo push ;; esac >> "$T/connections"
hold() { [ -s "$T/$1" ] || return 0; : > "$T/$1"; echo here > "$T/reached"; read _ < "$T/release"; }
hold hold-before
sh -c "$c" || exit
hold hold-after"#;

struct Fleet {
    env: MusterEnv,
    remote: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

impl Fleet {
    /// One machine whose config repo is published and in sync.
    fn new() -> Self {
        let env = MusterEnv::new();
        env.fake_exe("fake-ssh", SSH);
        env.run(&["--yes", "init", "--machine", "alpha"])
            .assert()
            .success();
        let remote = env.path().join("remote");
        let bare = remote.join("fleet.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(
            &bare,
            &["init", "--quiet", "--bare", "--initial-branch=main"],
        );
        for fifo in ["reached", "release"] {
            let made = Command::new("mkfifo").arg(remote.join(fifo)).status();
            assert!(made.unwrap().success());
        }
        let url = format!("ssh://fakehost{}", bare.display());
        git(&env.config_dir(), &["remote", "add", "origin", &url]);
        let fleet = Self { env, remote };
        assert_eq!(fleet.sync().0["pulled"], "remote_empty");
        fleet
    }

    fn bare(&self) -> PathBuf {
        self.remote.join("fleet.git")
    }

    fn command(&self, args: &[&str]) -> assert_cmd::Command {
        let mut cmd = self.env.run(args);
        cmd.env("GIT_SSH_COMMAND", self.env.bin.join("fake-ssh"))
            // Known to git, so it does not probe the program with `-G` first.
            .env("GIT_SSH_VARIANT", "ssh")
            .env("T", &self.remote);
        cmd
    }

    /// Runs a sync that must work: its transport report and its connections.
    fn sync(&self) -> (serde_json::Value, String) {
        self.forget_connections();
        let (_, envelope) = support::json(self.command(&["--format", "json", "--yes", "sync"]));
        assert!(envelope.ok(), "{}", envelope.raw);
        let report = envelope.result()["transport"].clone();
        (report, self.connections())
    }

    fn forget_connections(&self) {
        std::fs::write(self.remote.join("connections"), "").unwrap();
    }

    fn connections(&self) -> String {
        std::fs::read_to_string(self.remote.join("connections"))
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Starts a sync and returns once its connection is being held.
    fn held_sync(&self, hold: &str, lock_wait_ms: &str) -> Child {
        self.forget_connections();
        std::fs::write(self.remote.join(hold), "hold").unwrap();
        let ready = self.command(&["--format", "json", "--yes", "sync"]);
        let mut cmd = Command::new(ready.get_program());
        cmd.args(ready.get_args());
        for (key, value) in ready.get_envs() {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        let child = cmd
            .env("MUSTER_LOCK_WAIT_MS", lock_wait_ms)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let reached = self.remote.join("reached");
        std::thread::spawn(move || tx.send(std::fs::read(reached)));
        let reached = rx.recv_timeout(Duration::from_secs(120));
        assert_eq!(reached.expect("the sync connects").unwrap(), b"here\n");
        child
    }

    /// Lets the held connection go on and returns the sync's result.
    fn release(&self, sync: Child) -> serde_json::Value {
        std::fs::write(self.remote.join("release"), "go\n").unwrap();
        let out = sync.wait_with_output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    fn head(&self) -> String {
        git(&self.env.config_dir(), &["rev-parse", "HEAD"])
    }

    fn tracking(&self) -> String {
        let name = "refs/remotes/origin/main";
        git(&self.env.config_dir(), &["rev-parse", name])
    }

    fn published(&self) -> String {
        git(&self.bare(), &["rev-parse", "refs/heads/main"])
    }

    /// Another machine publishes a note.
    fn publish_elsewhere(&self, note: &str) -> String {
        let clone = self.env.path().join(format!("clone-{note}"));
        let bare = self.bare();
        let (from, to) = (bare.to_str().unwrap(), clone.to_str().unwrap());
        git(&self.remote, &["clone", "--quiet", from, to]);
        std::fs::write(clone.join(note), note).unwrap();
        git(&clone, &["add", note]);
        git(&clone, &["commit", "--quiet", "-m", note]);
        git(&clone, &["push", "--quiet", "origin", "HEAD:main"]);
        self.published()
    }

    fn mutation_lock(&self) -> std::fs::File {
        let path = self.env.path().join(".local/state/muster/mutation.lock");
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.try_lock().expect("no command holds the lock");
        file
    }
}

/// A failed assertion must not leave a held connection behind.
impl Drop for Fleet {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let release = self.remote.join("release");
            // Opened for both, a FIFO never blocks.
            let fifo = std::fs::File::options()
                .read(true)
                .write(true)
                .open(release);
            if let Ok(mut fifo) = fifo {
                let _ = std::io::Write::write_all(&mut fifo, b"go\n");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

#[test]
fn a_change_succeeds_while_the_remote_does_not_answer() {
    let fleet = Fleet::new();
    let sync = fleet.held_sync("hold-before", "5000");

    // No waiting at all: the lock has to be free.
    fleet
        .command(&["--yes", "secret", "add", "app/key", "--value-stdin"])
        .env("MUSTER_LOCK_WAIT_MS", "0")
        .write_stdin("value")
        .assert()
        .success();
    let changed = fleet.head();

    // A second sync still yields to the first one, without connecting.
    let (_, second) = support::json(fleet.command(&["--format", "json", "sync"]));
    assert_eq!(second.result()["skipped"], "locked", "{}", second.raw);
    assert_eq!(second.diagnostics()[0]["code"], "sync_skipped_locked");
    assert_eq!(fleet.connections(), "fetch");

    let first = fleet.release(sync);
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(fleet.connections(), "fetch push");
    // The change made meanwhile was published by that same sync.
    assert_eq!(fleet.published(), fleet.head());
    git(
        &fleet.bare(),
        &["merge-base", "--is-ancestor", &changed, "main"],
    );
}

#[test]
fn a_sync_only_pushes_when_the_remote_lacks_something() {
    let fleet = Fleet::new();
    let config = fleet.env.config_dir();
    fleet.sync();
    let (report, connections) = fleet.sync();
    assert_eq!(connections, "fetch");
    assert_eq!(report["pushed"], true, "the report stays the same");

    let theirs = fleet.publish_elsewhere("note");
    assert_eq!(fleet.sync().1, "fetch");
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));

    std::fs::write(config.join("mine"), "mine").unwrap();
    assert_eq!(fleet.sync().1, "fetch push");
    assert_eq!(fleet.published(), fleet.head());

    // The remote lost the branch: the tracking ref alone would hide it.
    git(&fleet.bare(), &["update-ref", "-d", "refs/heads/main"]);
    assert_eq!(fleet.sync().1, "fetch push");
    assert_eq!(fleet.published(), fleet.head());

    // Pushes that go somewhere else say nothing about what was fetched.
    let url = git(&config, &["remote", "get-url", "origin"]);
    git(&config, &["remote", "set-url", "--push", "origin", &url]);
    assert_eq!(fleet.sync().1, "fetch push");
}

/// The tracking refs decide what counts as published or as edited on this
/// machine, so they move only under the mutation lock.
#[test]
fn a_sync_that_loses_the_lock_changed_nothing_other_commands_read() {
    let fleet = Fleet::new();
    let (head, tracking) = (fleet.head(), fleet.tracking());
    let theirs = fleet.publish_elsewhere("note");
    let sync = fleet.held_sync("hold-after", "0");
    let lock = fleet.mutation_lock();
    let skipped = fleet.release(sync);
    assert_eq!(skipped["result"]["skipped"], "locked", "{skipped}");
    assert_eq!((fleet.head(), fleet.tracking()), (head, tracking));
    drop(lock);
    fleet.sync();
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));
}

#[test]
fn a_download_overtaken_by_another_fetch_is_dropped() {
    let fleet = Fleet::new();
    let sync = fleet.held_sync("hold-after", "5000");
    let theirs = fleet.publish_elsewhere("newer");
    let bare = fleet.bare();
    git(
        &fleet.env.config_dir(),
        &[
            "fetch",
            "--quiet",
            bare.to_str().unwrap(),
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    let done = fleet.release(sync);
    assert_eq!(done["ok"], true, "{done}");
    assert!(
        fleet.connections().starts_with("fetch fetch"),
        "{}",
        fleet.connections()
    );
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));
}

/// A killed sync can leave its download running, or the lock file of a ref.
#[test]
fn a_leftover_of_a_killed_download_does_not_stop_the_next_sync() {
    let fleet = Fleet::new();
    fleet.sync();
    let refs = fleet.env.config_dir().join(".git/refs/muster/incoming");
    std::fs::create_dir_all(&refs).unwrap();
    std::fs::write(refs.join("main.lock"), "").unwrap();
    let theirs = fleet.publish_elsewhere("note");
    let connections = fleet.sync().1;
    assert!(connections.starts_with("fetch fetch"), "{connections}");
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));
}

#[test]
fn a_silent_ssh_remote_is_limited_unless_the_user_chose() {
    let fleet = Fleet::new();
    let log = fleet.remote.join("args");
    let sync = |settings: &str| {
        // `-G` is what a real ssh is asked first; it opens no connection.
        fleet.env.fake_exe(
            "ssh",
            &format!(
                "case \"$*\" in *-G*) printf '{settings}'; exit 0 ;; esac\n\
                 echo \"$*\" > '{}'\nexec fake-ssh \"$@\"",
                log.display()
            ),
        );
        let mut cmd = fleet.command(&["--yes", "sync"]);
        for key in ["GIT_SSH_COMMAND", "GIT_SSH_VARIANT", "GIT_SSH"] {
            cmd.env_remove(key);
        }
        cmd.assert().success();
        std::fs::read_to_string(&log).unwrap()
    };
    let args = sync(r"serveraliveinterval 0\nconnecttimeout none\n");
    assert!(
        args.starts_with("-o ConnectTimeout=30 -o ServerAliveInterval=15 "),
        "{args}"
    );
    let jump = sync(r"proxyjump relay\nserveraliveinterval 0\nconnecttimeout none\n");
    assert!(jump.starts_with("-o ConnectTimeout=60 "), "{jump}");
    let own = sync(r"serveraliveinterval 300\nconnecttimeout 90\n");
    assert!(!own.contains("ServerAlive"), "{own}");
    assert!(!own.contains("ConnectTimeout"), "{own}");

    // The user's own ssh command is run as it is.
    let config = fleet.env.config_dir();
    git(&config, &["config", "core.sshCommand", "fake-ssh"]);
    std::fs::write(&log, "").unwrap();
    fleet.forget_connections();
    fleet
        .command(&["--yes", "sync"])
        .env_remove("GIT_SSH_COMMAND")
        .assert()
        .success();
    assert_eq!(fleet.connections(), "fetch");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
}

#[test]
fn a_silent_http_remote_ends_with_an_error_and_the_users_limit_wins() {
    let fleet = Fleet::new();
    // Accepts connections (the kernel does) and never answers one.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/fleet.git", silent.local_addr().unwrap());
    let config = fleet.env.config_dir();
    git(&config, &["remote", "set-url", "origin", &url]);
    git(&config, &["config", "http.lowSpeedLimit", "1000"]);
    git(&config, &["config", "http.lowSpeedTime", "1"]);
    let (out, envelope) = support::json(fleet.command(&["--format", "json", "sync"]));
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    let error = envelope.raw.to_string();
    assert!(error.contains("git fetch failed"), "{error}");
    assert!(error.contains("1000 bytes/sec"), "{error}");
}
