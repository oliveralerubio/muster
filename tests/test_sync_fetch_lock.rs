//! `muster sync` waits for the Git remote before it takes the mutation lock,
//! so a remote that is slow or never answers blocks no other command. What it
//! downloads then only fills the object store: the locked part of the sync
//! checks and decides everything as if it had not been there.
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
[ -z "$JITTER" ] || sleep "0.0$(($$ % 10))"
hold() { [ -s "$T/$1" ] || return 0; : > "$T/$1"; echo here > "$T/reached"; read _ < "$T/release"; }
hold hold-before
if [ -s "$T/fail" ]; then : > "$T/fail"; echo "the remote is broken" >&2; exit 1; fi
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

    /// How often a sync that must work asked the remote what it has.
    fn fetches(&self) -> usize {
        self.sync().1.matches("fetch").count()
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

    /// Everything another command could read: all refs but the private ones,
    /// the index and the files.
    fn visible(&self) -> String {
        let config = self.env.config_dir();
        let refs = git(&config, &["for-each-ref"]);
        let refs: Vec<&str> = refs
            .lines()
            .filter(|line| !line.contains("refs/muster/incoming/"))
            .collect();
        let status = git(&config, &["status", "--porcelain", "--branch"]);
        // Shared by every git that fetches here.
        let fetched = std::fs::read_to_string(config.join(".git/FETCH_HEAD")).unwrap();
        format!("{}\n{}\n{status}\n{fetched}", self.head(), refs.join("\n"))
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
    // The change made meanwhile was published by that same sync.
    assert_eq!(fleet.published(), fleet.head());
    git(
        &fleet.bare(),
        &["merge-base", "--is-ancestor", &changed, "main"],
    );
}

/// The remote-tracking refs decide what counts as published or as edited on
/// this machine: they move under the lock or not at all.
#[test]
fn the_download_changes_nothing_other_commands_read() {
    let fleet = Fleet::new();
    let theirs = fleet.publish_elsewhere("note");
    let before = fleet.visible();
    let sync = fleet.held_sync("hold-after", "0");
    let lock = fleet.mutation_lock();
    let skipped = fleet.release(sync);
    assert_eq!(skipped["result"]["skipped"], "locked", "{skipped}");
    assert_eq!(fleet.visible(), before);
    drop(lock);
    fleet.sync();
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));
}

#[test]
fn only_a_download_that_found_nothing_new_replaces_the_locked_fetch() {
    let fleet = Fleet::new();
    let config = fleet.env.config_dir();
    assert_eq!(fleet.fetches(), 1);

    let theirs = fleet.publish_elsewhere("note");
    assert_eq!(fleet.fetches(), 2);
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));

    // The remote lost the branch, though the tracking ref still has it.
    git(&fleet.bare(), &["branch", "other", "main"]);
    git(&fleet.bare(), &["update-ref", "-d", "refs/heads/main"]);
    assert_eq!(fleet.fetches(), 2);
    assert_eq!(fleet.published(), fleet.head());

    // A remote mapped in another way is only fetched as before.
    let narrow = "+refs/heads/main:refs/remotes/origin/main";
    git(&config, &["config", "remote.origin.fetch", narrow]);
    assert_eq!(fleet.fetches(), 1);
}

#[test]
fn a_download_that_no_longer_matches_is_not_trusted() {
    let fleet = Fleet::new();
    let config = fleet.env.config_dir();
    let bare = fleet.bare();
    // Another fetch moved the tracking ref meanwhile.
    let sync = fleet.held_sync("hold-after", "5000");
    let theirs = fleet.publish_elsewhere("newer");
    let refspec = "+refs/heads/main:refs/remotes/origin/main";
    git(
        &config,
        &["fetch", "--quiet", bare.to_str().unwrap(), refspec],
    );
    let done = fleet.release(sync);
    assert_eq!(done["ok"], true, "{done}");
    assert!(fleet.connections().starts_with("fetch fetch"));
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));

    // The remote itself was changed meanwhile.
    let sync = fleet.held_sync("hold-after", "5000");
    let moved = format!("ssh://otherhost{}", bare.display());
    git(&config, &["remote", "set-url", "origin", &moved]);
    let done = fleet.release(sync);
    assert_eq!(done["ok"], true, "{done}");
    assert!(fleet.connections().starts_with("fetch fetch"));
}

#[test]
fn a_failed_download_only_counts_for_the_remote_that_failed() {
    let fleet = Fleet::new();
    let config = fleet.env.config_dir();
    let sync = fleet.held_sync("hold-before", "5000");
    std::fs::write(fleet.remote.join("fail"), "fail").unwrap();
    let failed = fleet.release(sync);
    assert_eq!(failed["ok"], false, "{failed}");
    assert!(failed.to_string().contains("the remote is broken"));
    assert_eq!(fleet.connections(), "fetch", "not asked twice");

    // Another command pointed `origin` at a working remote meanwhile.
    let sync = fleet.held_sync("hold-before", "5000");
    std::fs::write(fleet.remote.join("fail"), "fail").unwrap();
    let theirs = fleet.publish_elsewhere("note");
    let moved = format!("ssh://otherhost{}", fleet.bare().display());
    git(&config, &["remote", "set-url", "origin", &moved]);
    let done = fleet.release(sync);
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));
}

#[test]
fn a_leftover_of_a_killed_download_does_not_stop_the_next_sync() {
    let fleet = Fleet::new();
    let refs = fleet.env.config_dir().join(".git/refs/muster/incoming");
    std::fs::create_dir_all(&refs).unwrap();
    std::fs::write(refs.join("main.lock"), "").unwrap();
    let theirs = fleet.publish_elsewhere("note");
    assert_eq!(fleet.fetches(), 2);
    assert_eq!((fleet.head(), fleet.tracking()), (theirs.clone(), theirs));
}

#[test]
fn a_sync_the_trust_guard_refuses_contacts_nobody() {
    let fleet = Fleet::new();
    let state = fleet.env.config_dir().join("fleet.state.json");
    let signed = std::fs::read_to_string(&state).unwrap();
    let mut forged: serde_json::Value = serde_json::from_str(&signed).unwrap();
    forged["payload"]["epoch"] = 99.into();
    std::fs::write(&state, forged.to_string()).unwrap();
    fleet.forget_connections();
    let (out, refused) = support::json(fleet.command(&["--format", "json", "sync"]));
    assert_eq!(out.status.code(), Some(5), "{}", refused.raw);
    assert_eq!(fleet.connections(), "");
    std::fs::write(&state, signed).unwrap();
    assert_eq!(fleet.fetches(), 1);
}

/// Pseudo-random, so a failure can be repeated with its seed.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn pause(&mut self) {
        std::thread::sleep(Duration::from_millis(self.below(300)));
    }
}

/// Changes on this machine, syncs and pushes of another machine at random
/// moments: nothing is lost and the signed history stays one unbroken chain.
/// `MUSTER_TEST_SEED` picks another run.
#[test]
fn random_interleavings_lose_no_change() {
    let seed = std::env::var("MUSTER_TEST_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    eprintln!("MUSTER_TEST_SEED={seed}");
    let fleet = Fleet::new();
    let clone = fleet.env.path().join("clone-start");
    fleet.publish_elsewhere("start");
    let random = |worker: u64| Random((seed ^ (worker << 32)).max(1));
    std::thread::scope(|scope| {
        for worker in 0..3 {
            let (fleet, mut random) = (&fleet, random(worker));
            scope.spawn(move || {
                for n in 0..3 {
                    random.pause();
                    let name = format!("app/s{worker}{n}");
                    fleet
                        .command(&["--yes", "secret", "add", &name, "--value-stdin"])
                        .env("MUSTER_LOCK_WAIT_MS", "120000")
                        .write_stdin(name.clone())
                        .assert()
                        .success();
                }
            });
        }
        for worker in 3..5 {
            let (fleet, mut random) = (&fleet, random(worker));
            scope.spawn(move || {
                for _ in 0..4 {
                    random.pause();
                    let mut sync = fleet.command(&["--format", "json", "--yes", "sync"]);
                    let (_, done) = support::json({
                        sync.env("JITTER", "1");
                        sync
                    });
                    // Losing the race for the push three times is no loss.
                    let raced = done.raw.to_string().contains("git push failed");
                    assert!(done.ok() || raced, "{}", done.raw);
                }
            });
        }
        let (clone, mut random) = (&clone, random(5));
        scope.spawn(move || {
            for n in 0..4 {
                random.pause();
                let note = format!("theirs{n}");
                std::fs::write(clone.join(&note), &note).unwrap();
                git(clone, &["add", &note]);
                git(clone, &["commit", "--quiet", "-m", &note]);
                // Until no sync gets in between.
                loop {
                    git(clone, &["pull", "--quiet", "--rebase", "origin", "main"]);
                    let push = Command::new("git")
                        .arg("-C")
                        .arg(clone)
                        .args(["push", "--quiet", "origin", "HEAD:main"])
                        .output();
                    if push.unwrap().status.success() {
                        break;
                    }
                }
            }
        });
    });
    fleet.sync();
    fleet.sync();

    let config = fleet.env.config_dir();
    assert_eq!(fleet.published(), fleet.head(), "seed {seed}");
    assert_eq!(git(&config, &["status", "--porcelain"]), "");
    git(&config, &["fsck", "--no-dangling"]);
    for n in 0..4 {
        assert!(config.join(format!("theirs{n}")).exists(), "seed {seed}");
    }
    for name in (0..9).map(|n| format!("app/s{}{}", n / 3, n % 3)) {
        let reference = format!("native://{name}");
        let out = fleet
            .command(&["--yes", "secret", "get", &reference, "--reveal"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(&name), "seed {seed}: {name}: {out:?}");
    }
    // One signed state per change, each naming the one before it.
    let log = ["log", "--reverse", "--format=%H", "--", "fleet.state.json"];
    let mut previous = None;
    for commit in git(&config, &log).lines() {
        let text = git(&config, &["show", &format!("{commit}:fleet.state.json")]);
        let state: muster::fleet_state::FleetState = serde_json::from_str(&text).unwrap();
        if let Some((epoch, hash)) = previous {
            assert_eq!(state.payload.epoch, epoch + 1, "seed {seed}");
            assert_eq!(state.payload.prev, hash, "seed {seed}");
        }
        previous = Some((state.payload.epoch, Some(state.payload_hash().unwrap())));
    }
    fleet.command(&["trust", "show"]).assert().success();
    let (_, status) = support::json(fleet.command(&["--format", "json", "status"]));
    assert!(status.ok(), "{}", status.raw);
}
