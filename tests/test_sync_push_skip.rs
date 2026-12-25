//! A sync that has nothing to publish opens one connection, not two: the
//! fetch it just made already told it that the remote has this commit.
#![cfg(unix)]

use crate::support;

use std::path::{Path, PathBuf};
use std::process::Command;
use support::MusterEnv;

struct Machine {
    env: MusterEnv,
    bare: PathBuf,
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

impl Machine {
    /// A machine in sync with a remote whose fake ssh logs each connection.
    fn new() -> Self {
        let env = MusterEnv::new();
        env.fake_exe(
            "fake-ssh",
            "for a; do c=$a; done\n\
             case \"$c\" in *upload-pack*) echo fetch ;; *) echo push ;; esac >> \"$CONNECTIONS\"\n\
             exec sh -c \"$c\"",
        );
        env.run(&["--yes", "init"]).assert().success();
        let bare = env.path().join("fleet.git");
        std::fs::create_dir(&bare).unwrap();
        git(
            &bare,
            &["init", "--quiet", "--bare", "--initial-branch=main"],
        );
        let url = format!("ssh://fakehost{}", bare.display());
        git(&env.config_dir(), &["remote", "add", "origin", &url]);
        let machine = Self { env, bare };
        assert_eq!(machine.sync(&[]), "fetch push");
        machine
    }

    /// Runs a sync that must work and returns the kinds of connection it
    /// opened, in order; several fetches in a row count as one.
    fn sync(&self, flags: &[&str]) -> String {
        let log = self.env.path().join("connections");
        std::fs::write(&log, "").unwrap();
        let mut args = vec!["--format", "json", "--yes", "sync"];
        args.extend(flags);
        let mut cmd = self.env.run(&args);
        cmd.env("GIT_SSH_COMMAND", self.env.bin.join("fake-ssh"))
            .env("GIT_SSH_VARIANT", "ssh")
            .env("CONNECTIONS", &log);
        let (_, envelope) = support::json(cmd);
        assert!(envelope.ok(), "{}", envelope.raw);
        let pushed = &envelope.result()["transport"]["pushed"];
        assert_eq!(*pushed, !flags.contains(&"--pull"), "the report stays");
        let log = std::fs::read_to_string(&log).unwrap();
        let mut kinds: Vec<&str> = log.split_whitespace().collect();
        kinds.dedup();
        kinds.join(" ")
    }

    fn config(&self, args: &[&str]) {
        git(&self.env.config_dir(), &[&["config"], args].concat());
    }

    fn assert_published(&self) {
        let head = git(&self.env.config_dir(), &["rev-parse", "HEAD"]);
        assert_eq!(git(&self.bare, &["rev-parse", "refs/heads/main"]), head);
    }

    fn publish_elsewhere(&self) {
        let clone = self.env.path().join("clone");
        let (from, to) = (self.bare.to_str().unwrap(), clone.to_str().unwrap());
        git(&self.env.path(), &["clone", "--quiet", from, to]);
        std::fs::write(clone.join("theirs"), "theirs").unwrap();
        git(&clone, &["add", "theirs"]);
        git(&clone, &["commit", "--quiet", "-m", "theirs"]);
        git(&clone, &["push", "--quiet", "origin", "HEAD:main"]);
    }
}

#[test]
fn a_sync_with_nothing_to_publish_only_fetches() {
    let machine = Machine::new();
    assert_eq!(machine.sync(&[]), "fetch");
    assert_eq!(machine.sync(&["--push"]), "push", "asked for by name");
    machine.publish_elsewhere();
    assert_eq!(machine.sync(&[]), "fetch");
    machine.assert_published();
    // On top of what another machine published.
    std::fs::write(machine.env.config_dir().join("mine"), "mine").unwrap();
    assert_eq!(machine.sync(&[]), "fetch push");
    machine.assert_published();
}

#[test]
fn a_branch_the_remote_lost_or_never_tracked_is_pushed() {
    let machine = Machine::new();
    // The tracking ref still claims the remote has it.
    git(&machine.bare, &["update-ref", "-d", "refs/heads/main"]);
    assert_eq!(machine.sync(&[]), "fetch push");
    machine.assert_published();
    // An older commit on the remote, too.
    let config = machine.env.config_dir();
    std::fs::write(config.join("mine"), "mine").unwrap();
    machine.sync(&[]);
    let old = git(&config, &["rev-parse", "HEAD~1"]);
    git(&machine.bare, &["update-ref", "refs/heads/main", &old]);
    assert_eq!(machine.sync(&[]), "fetch push");
    machine.assert_published();
    // `push -u` also sets the upstream.
    machine.config(&["--unset", "branch.main.merge"]);
    assert_eq!(machine.sync(&[]), "fetch push");
    assert_eq!(machine.sync(&[]), "fetch");
}

#[test]
fn settings_that_change_where_a_push_goes_keep_the_push() {
    let machine = Machine::new();
    let url = git(&machine.env.config_dir(), &["remote", "get-url", "origin"]);
    for (key, value) in [
        ("remote.origin.pushurl", url.as_str()),
        ("push.followTags", "true"),
        ("url.ssh://fakehost/.pushInsteadOf", "ssh://fakehost/"),
    ] {
        machine.config(&[key, value]);
        assert_eq!(machine.sync(&[]), "fetch push", "{key}");
        machine.config(&["--unset", key]);
        assert_eq!(machine.sync(&[]), "fetch", "{key} removed");
    }
}
