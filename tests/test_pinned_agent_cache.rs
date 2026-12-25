//! The converged stat cache with agents pinned in `muster.lock`: used while
//! every pinned agent is installed as the pinned artifact, and never when one
//! was removed, replaced or shadowed.
//!
//! A run that plans in full launches the agent it finds for its version, and a
//! run that may be cached replaces the cache file; a run served from the cache
//! does neither, and never has anything to install.
#![cfg(unix)]

use crate::support;

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use support::MusterEnv;

/// A native agent that logs each launch. `note` changes its bytes, not its
/// version.
fn agent(env: &MusterEnv, version: &str, note: &str) -> Vec<u8> {
    let dir = env.path().join("build");
    fs::create_dir_all(&dir).unwrap();
    let (source, exe) = (dir.join("agent.c"), dir.join("agent"));
    let log = env.path().join("launches");
    let text = format!(
        "#include <stdio.h>\nint main(void) {{\n  FILE *log = fopen({:?}, \"a\");\n  \
         if (log) {{ fputs(\"run\\n\", log); fclose(log); }}\n  \
         puts(\"{version} (agent) {note}\");\n  return 0;\n}}\n",
        log.to_str().unwrap()
    );
    fs::write(&source, text).unwrap();
    // The linker driver that built this test.
    let built = std::process::Command::new("cc")
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap();
    assert!(built.success());
    fs::read(exe).unwrap()
}

fn write_exe(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Moves a finished file over `path`, as installers do.
fn replace_exe(path: &Path, bytes: &[u8]) {
    let new = path.with_extension("new");
    write_exe(&new, bytes);
    fs::rename(new, path).unwrap();
}

fn pin(env: &MusterEnv, pins: &[(&str, &str, &[u8])]) {
    let mut lock = String::new();
    for (id, version, text) in pins {
        let artifact = env.path().join(format!("artifacts/{id}-{version}"));
        write_exe(&artifact, text);
        lock.push_str(&format!(
            "[agents.{id}]\nversion = {version:?}\nurl = \"file://{}\"\nsha256 = \"{:x}\"\n",
            artifact.display(),
            Sha256::digest(text)
        ));
    }
    fs::write(env.config_dir().join("muster.lock"), lock).unwrap();
}

fn local(env: &MusterEnv, name: &str) -> PathBuf {
    env.path().join(".local/bin").join(name)
}

fn launches(env: &MusterEnv) -> usize {
    fs::read_to_string(env.path().join("launches")).map_or(0, |log| log.lines().count())
}

fn cache(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster/converged-cache.bin")
}

/// Past the margin in which a file is too new to be trusted by its times.
fn settle() {
    std::thread::sleep(Duration::from_millis(150));
}

struct Run {
    out: Value,
    cached: bool,
}

impl Run {
    fn installs(&self) -> usize {
        self.out["result"]["installs"].as_array().unwrap().len()
    }

    fn assert_full(&self, installs: usize, when: &str) {
        assert_eq!(self.installs(), installs, "{when}: {}", self.out);
        // With no executable to launch, only the pending install tells.
        assert!(
            installs > 0 || !self.cached,
            "{when}: answered from the cache"
        );
    }
}

fn run_with_path(env: &MusterEnv, args: &[&str], path: &str) -> Run {
    let inode = || fs::metadata(cache(env)).ok().map(|m| m.ino());
    let before = (inode(), launches(env));
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let mut command = env.run(&full);
    command.env("PATH", path);
    let (output, envelope) = support::json(command);
    assert!(output.status.success(), "{args:?}: {}", envelope.raw);
    let after = (inode(), launches(env));
    Run {
        out: envelope.raw,
        cached: before.0.is_some() && before == after,
    }
}

fn run(env: &MusterEnv, args: &[&str]) -> Run {
    run_with_path(env, args, &env.path_var())
}

fn plan(env: &MusterEnv) -> Run {
    run(env, &["plan"])
}

fn setup() -> MusterEnv {
    let env = MusterEnv::new();
    let dir = env.config_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("AGENTS.md"), "Rule\n").unwrap();
    fs::write(
        dir.join("muster.toml"),
        "version = 1\n[agents]\nenabled = [\"claude\"]\n[mcp.docs]\ncommand = \"docs\"\n",
    )
    .unwrap();
    env
}

/// Installs what is pinned and plans until the cache answers.
fn converge(env: &MusterEnv) {
    run(env, &["sync", "--yes"]);
    settle();
    let full = plan(env);
    full.assert_full(0, "first plan");
    settle();
    assert!(plan(env).cached, "a converged plan is not reused");
}

/// `claude` 1.0.0 pinned, installed by Muster and cached.
fn converged() -> MusterEnv {
    let env = setup();
    pin(&env, &[("claude", "1.0.0", &agent(&env, "1.0.0", ""))]);
    converge(&env);
    env
}

#[test]
fn an_installed_pin_keeps_the_cache() {
    let env = converged();
    let before = launches(&env);
    let cached = plan(&env);
    assert!(cached.cached);
    assert!(run(&env, &["sync", "--yes"]).cached);
    assert_eq!(launches(&env), before, "a cached run launched the agent");
    fs::remove_file(cache(&env)).unwrap();
    assert_eq!(cached.out, plan(&env).out, "the cached plan differs");
}

#[test]
fn a_removed_executable_is_installed_again() {
    let env = converged();
    fs::remove_file(local(&env, "claude")).unwrap();
    plan(&env).assert_full(1, "removed");
    run(&env, &["sync", "--yes"]).assert_full(1, "sync after removing");
    assert!(local(&env, "claude").is_file());
}

#[test]
fn a_replaced_executable_is_noticed_even_with_the_same_size_and_time() {
    let old = Duration::from_secs(1_600_000_000);
    let in_place: fn(&Path, &[u8]) = |path, text| fs::write(path, text).unwrap();
    for (how, replace) in [
        ("renamed over", replace_exe as fn(&Path, &[u8])),
        ("in place", in_place),
    ] {
        let env = setup();
        pin(&env, &[("claude", "1.0.1", &agent(&env, "1.0.1", ""))]);
        run(&env, &["sync", "--yes"]);
        let exe = local(&env, "claude");
        let set_time = || {
            let file = fs::File::options().append(true).open(&exe).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + old).unwrap();
        };
        set_time();
        settle();
        plan(&env);
        settle();
        assert!(plan(&env).cached, "{how}");
        let before = fs::metadata(&exe).unwrap();
        replace(&exe, &agent(&env, "1.0.0", ""));
        set_time();
        let after = fs::metadata(&exe).unwrap();
        assert_eq!((before.len(), before.mtime()), (after.len(), after.mtime()));
        plan(&env).assert_full(1, how);
    }
}

#[test]
fn a_newer_executable_is_reported_on_every_run() {
    let env = converged();
    replace_exe(&local(&env, "claude"), &agent(&env, "2.0.0", ""));
    settle();
    for _ in 0..3 {
        let run = plan(&env);
        run.assert_full(0, "newer");
        let diagnostics = run.out["diagnostics"].as_array().unwrap();
        assert!(diagnostics
            .iter()
            .any(|d| d["code"] == "agent_newer_than_pin"));
    }
}

/// The pinned version, but not the pinned artifact.
#[test]
fn another_file_with_the_pinned_version_is_asked_every_time() {
    let env = setup();
    write_exe(&local(&env, "claude"), agent(&env, "1.0.0", "other"));
    pin(&env, &[("claude", "1.0.0", &agent(&env, "1.0.0", ""))]);
    run(&env, &["sync", "--yes"]);
    settle();
    for _ in 0..2 {
        plan(&env).assert_full(0, "other bytes");
        assert!(!cache(&env).exists());
    }
}

/// The pinned artifact itself, unchanged, can report another version when it
/// is a script that reads it from another file.
#[test]
fn a_pinned_script_is_asked_every_time() {
    let env = setup();
    let version = env.path().join("active-version");
    fs::write(&version, "1.0.0\n").unwrap();
    let script = format!("#!/bin/sh\ncat '{}'\n", version.display());
    let native = agent(&env, "1.0.0", "");
    // Next to a native agent, which would be remembered on its own.
    pin(
        &env,
        &[
            ("claude", "1.0.0", &native),
            ("codex", "1.0.0", script.as_bytes()),
        ],
    );
    run(&env, &["sync", "--yes"]);
    assert_eq!(fs::read(local(&env, "codex")).unwrap(), script.as_bytes());
    settle();
    for _ in 0..2 {
        plan(&env).assert_full(0, "script");
        assert!(!cache(&env).exists());
    }

    fs::write(&version, "2.0.0\n").unwrap();
    let newer = plan(&env);
    newer.assert_full(0, "newer");
    assert!(newer.out["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == "agent_newer_than_pin"));
    fs::write(&version, "0.9.0\n").unwrap();
    plan(&env).assert_full(1, "older");
}

/// Native, but it runs code unpacked elsewhere.
#[test]
fn a_known_launcher_is_asked_every_time() {
    for bin in ["", "bin = \"copilot\"\n"] {
        let env = setup();
        let id = if bin.is_empty() { "copilot" } else { "tool" };
        pin(&env, &[(id, "1.0.0", &agent(&env, "1.0.0", ""))]);
        let lock = env.config_dir().join("muster.lock");
        let text = fs::read_to_string(&lock).unwrap() + bin;
        fs::write(&lock, text).unwrap();
        run(&env, &["sync", "--yes"]);
        assert!(local(&env, "copilot").is_file());
        settle();
        for _ in 0..2 {
            plan(&env).assert_full(0, id);
            assert!(!cache(&env).exists());
        }
    }
}

#[test]
fn an_executable_that_shadows_the_pinned_one_is_noticed() {
    let env = setup();
    let pinned = agent(&env, "1.0.0", "");
    let old = agent(&env, "0.9.0", "");
    pin(&env, &[("claude", "1.0.0", &pinned)]);
    let first = env.path().join("first");
    fs::create_dir_all(&first).unwrap();
    // Found on PATH only, behind an empty directory.
    write_exe(&env.bin.join("claude"), &pinned);
    let path = format!("{}:{}", first.display(), env.path_var());
    let plan = || run_with_path(&env, &["plan"], &path);
    run_with_path(&env, &["sync", "--yes"], &path);
    assert!(!local(&env, "claude").exists());
    settle();
    plan();
    settle();
    assert!(plan().cached);

    for shadow in [first.join("claude"), local(&env, "claude")] {
        write_exe(&shadow, &old);
        plan().assert_full(1, "shadowed");
        fs::remove_file(&shadow).unwrap();
        assert!(plan().cached, "the pinned executable is first again");
    }
    // Another PATH, as in another terminal or a timer.
    let other = env.path().join("other");
    write_exe(&other.join("claude"), &old);
    let other = format!("{}:{path}", other.display());
    run_with_path(&env, &["plan"], &other).assert_full(1, "another PATH");
    fs::remove_file(env.bin.join("claude")).unwrap();
    plan().assert_full(1, "gone from PATH");
}

#[test]
fn a_link_switched_to_another_release_is_noticed() {
    let env = setup();
    let pinned = agent(&env, "1.0.0", "");
    pin(&env, &[("claude", "1.0.0", &pinned)]);
    let releases = env.path().join("releases");
    write_exe(&releases.join("1.0.0"), &pinned);
    write_exe(&releases.join("0.9.0"), &agent(&env, "0.9.0", ""));
    let link = local(&env, "claude");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(releases.join("1.0.0"), &link).unwrap();
    converge(&env);
    fs::remove_file(&link).unwrap();
    symlink(releases.join("0.9.0"), &link).unwrap();
    plan(&env).assert_full(1, "switched");
    fs::remove_file(releases.join("0.9.0")).unwrap();
    plan(&env).assert_full(1, "dangling");
}

#[test]
fn a_changed_pin_is_noticed() {
    let env = converged();
    pin(&env, &[("claude", "1.1.0", &agent(&env, "1.1.0", ""))]);
    plan(&env).assert_full(1, "new version pinned");
    let lock = env.config_dir().join("muster.lock");
    fs::write(&lock, "[agents.claude]\n").unwrap();
    let (output, _) = env.run_json(&["plan", "--format", "json"]);
    assert!(!output.status.success(), "an invalid lock was ignored");
}

#[test]
fn every_pinned_agent_counts() {
    let env = setup();
    let claude = agent(&env, "1.0.0", "claude");
    let codex = agent(&env, "1.0.0", "codex");
    pin(
        &env,
        &[("claude", "1.0.0", &claude), ("codex", "1.0.0", &codex)],
    );
    converge(&env);
    fs::remove_file(local(&env, "codex")).unwrap();
    plan(&env).assert_full(1, "the second one is missing");
}

#[test]
fn a_pending_install_is_never_cached() {
    let env = setup();
    run(&env, &["sync", "--yes"]);
    pin(&env, &[("claude", "1.0.0", &agent(&env, "1.0.0", ""))]);
    // Without --yes and without a terminal, the install waits for approval.
    let _ = fs::remove_file(cache(&env));
    run(&env, &["sync"]);
    assert!(!local(&env, "claude").exists());
    settle();
    for _ in 0..3 {
        plan(&env).assert_full(1, "pending");
    }
    assert!(!cache(&env).exists());
}

#[test]
fn a_lost_or_broken_checksum_record_only_costs_a_full_plan() {
    let env = converged();
    let record = env.path().join(".local/state/muster/pinned-agents.json");
    let mode = fs::metadata(&record).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    fs::write(&record, "{").unwrap();
    plan(&env).assert_full(0, "broken");
    settle();
    assert!(plan(&env).cached);
    fs::remove_file(&record).unwrap();
    plan(&env).assert_full(0, "lost");
}
