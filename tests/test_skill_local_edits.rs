//! An own skill edited on this machine (by hand, by an agent, committed with
//! plain git) takes effect on the next sync: sync pins it like `muster skill
//! pin` would. An edit that reached the remote without its pin is still
//! skipped and flagged for review.

use crate::support;

use support::{Envelope, MusterEnv};

fn ok(env: &MusterEnv, args: &[&str]) -> Envelope {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (out, envelope) = env.run_json(&full);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    envelope
}

fn codes(envelope: &Envelope) -> Vec<String> {
    envelope.raw["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

fn git(env: &MusterEnv, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(env.config_dir())
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A machine with a remote and one pinned own skill, `review`.
fn machine_with_skill() -> (tempfile::TempDir, MusterEnv) {
    let remote_dir = tempfile::TempDir::new().unwrap();
    let remote = remote_dir.path().join("origin.git");
    assert!(std::process::Command::new("git")
        .args(["init", "--bare", "--quiet", "--initial-branch=main"])
        .arg(&remote)
        .status()
        .unwrap()
        .success());
    let env = MusterEnv::new();
    ok(&env, &["init", "--yes", "--machine", "box"]);
    let skill = env.config_dir().join("skills/review");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: review\ndescription: Review code\n---\nReview carefully.\n",
    )
    .unwrap();
    ok(&env, &["skill", "pin", "review"]);
    ok(
        &env,
        &["sync", "--remote", remote.to_str().unwrap(), "--push"],
    );
    (remote_dir, env)
}

fn edit(env: &MusterEnv) {
    let path = env.config_dir().join("skills/review/SKILL.md");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("Check the tests too.\n");
    std::fs::write(path, text).unwrap();
}

#[test]
fn an_own_skill_edited_here_and_committed_with_git_is_pinned_on_sync() {
    let (_remote, env) = machine_with_skill();
    let lock_before = std::fs::read_to_string(env.config_dir().join("skills.lock")).unwrap();
    edit(&env);
    git(&env, &["commit", "-qam", "edit the review skill"]);

    let synced = ok(&env, &["sync"]);
    let found = codes(&synced);
    assert!(
        found.contains(&"skills_pinned".to_owned()),
        "{}",
        synced.raw
    );
    assert!(
        !found.contains(&"skill_verification_failed".to_owned()),
        "{}",
        synced.raw
    );
    assert_ne!(
        std::fs::read_to_string(env.config_dir().join("skills.lock")).unwrap(),
        lock_before
    );
    let again = ok(&env, &["sync"]);
    assert!(
        !codes(&again).contains(&"skill_verification_failed".to_owned()),
        "{}",
        again.raw
    );
}

#[test]
fn an_uncommitted_edit_is_pinned_too() {
    let (_remote, env) = machine_with_skill();
    edit(&env);
    let synced = ok(&env, &["sync"]);
    assert!(
        codes(&synced).contains(&"skills_pinned".to_owned()),
        "{}",
        synced.raw
    );
}

#[test]
fn an_edit_already_on_the_remote_without_its_pin_is_still_flagged() {
    let (_remote, env) = machine_with_skill();
    edit(&env);
    git(&env, &["commit", "-qam", "edit the review skill"]);
    git(&env, &["push", "-q", "origin", "HEAD"]);

    let synced = ok(&env, &["sync"]);
    let found = codes(&synced);
    assert!(
        found.contains(&"skill_verification_failed".to_owned()),
        "{}",
        synced.raw
    );
    assert!(
        !found.contains(&"skills_pinned".to_owned()),
        "{}",
        synced.raw
    );
}
