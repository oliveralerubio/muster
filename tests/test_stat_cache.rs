//! The converged stat cache a sync leaves behind (`converged-cache.bin`): the
//! run after an applied change reuses it, and it never hides a later edit.
//!
//! A run that computes a full plan of a converged machine replaces the cache
//! file, and a hit leaves it alone, so its inode tells them apart.
#![cfg(unix)]

use crate::support::MusterEnv;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::Value;

const MANIFEST: &str = "version = 1\n[agents]\nenabled = [\"claude\", \"codex\", \"cursor\"]\n\
    [agents.skills]\nsource = \"skills\"\n[mcp.docs]\ncommand = \"docs\"\n\
    [files.\"sample/tool\"]\nsource = \"files/tool\"\nexecutable = true\n";

/// An installed file with the text of the instructions in it.
const RULES: &str = ".codex/AGENTS.md";

fn fixture(manifest: &str) -> MusterEnv {
    let env = MusterEnv::new();
    let dir = env.config_dir();
    fs::create_dir_all(dir.join("skills/solo/scripts")).unwrap();
    fs::create_dir_all(dir.join("files")).unwrap();
    fs::write(dir.join("AGENTS.md"), "Rule one\n").unwrap();
    fs::write(dir.join("files/tool"), "#!/bin/sh\n").unwrap();
    fs::write(
        dir.join("skills/solo/SKILL.md"),
        "---\nname: solo\ndescription: Solo\n---\nBody\n",
    )
    .unwrap();
    fs::write(dir.join("skills/solo/scripts/run.sh"), "echo 1\n").unwrap();
    fs::write(dir.join("muster.toml"), manifest).unwrap();
    env.run(&["skill", "pin", "solo", "--yes"])
        .assert()
        .success();
    env
}

fn cache(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster/converged-cache.bin")
}

fn inode(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path).ok().map(|meta| meta.ino())
}

fn run(env: &MusterEnv, args: &[&str]) -> (Value, Value) {
    let (out, envelope) = env.run_json(args);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    (envelope.result().clone(), envelope.diagnostics().clone())
}

fn sync(env: &MusterEnv) -> Value {
    run(env, &["sync", "--yes", "--format", "json"]).0
}

fn plan(env: &MusterEnv) -> (Value, Value) {
    run(env, &["plan", "--format", "json"])
}

fn edit_instructions(env: &MusterEnv, text: &str) {
    fs::write(env.config_dir().join("AGENTS.md"), text).unwrap();
}

/// The next `plan` answers from the cache, with exactly what a full plan says.
fn assert_hit(env: &MusterEnv, when: &str) {
    let saved = inode(&cache(env));
    assert!(saved.is_some(), "{when}: the apply saved no cache");
    let cached = plan(env);
    assert_eq!(inode(&cache(env)), saved, "{when}: computed a full plan");
    let aside = cache(env).with_extension("aside");
    fs::rename(cache(env), &aside).unwrap();
    assert_eq!(cached, plan(env), "{when}: the cached plan differs");
    fs::rename(&aside, cache(env)).unwrap();
}

#[test]
fn the_run_after_an_applied_change_reuses_its_plan() {
    let env = fixture(MANIFEST);
    assert_eq!(sync(&env)["applied"], true);
    assert_hit(&env, "first apply");

    edit_instructions(&env, "Rule two\n");
    assert_eq!(sync(&env)["applied"], true);
    let saved = inode(&cache(&env));
    let again = sync(&env);
    assert_eq!(
        (&again["applied"], &again["changes"]),
        (&false.into(), &0.into())
    );
    assert_eq!(inode(&cache(&env)), saved, "the next sync planned again");
    assert_hit(&env, "changed instructions");

    // A new definition for the merged configuration files, one agent less for
    // a skill, and a skill file gone.
    let changed = MANIFEST.replace("command = \"docs\"", "command = \"docs-v2\"")
        + "[agents.toggles]\ndisable = [\"skill:solo@cursor\"]\n";
    fs::write(env.config_dir().join("muster.toml"), changed).unwrap();
    assert_eq!(sync(&env)["applied"], true);
    assert_hit(&env, "changed MCP server and toggles");

    fs::remove_file(env.config_dir().join("skills/solo/scripts/run.sh")).unwrap();
    env.run(&["skill", "pin", "solo", "--yes"])
        .assert()
        .success();
    assert_eq!(sync(&env)["applied"], true);
    assert_hit(&env, "removed skill file");
}

#[test]
fn agents_apply_saves_the_cache_too() {
    let env = fixture(MANIFEST);
    run(&env, &["agents", "apply", "--yes", "--format", "json"]);
    assert_hit(&env, "agents apply");
}

#[test]
fn one_time_reports_are_not_repeated_and_lasting_ones_are() {
    let env = fixture(MANIFEST);
    // A toggle that names nothing is reported on every run.
    let manifest = env.config_dir().join("muster.toml");
    fs::write(
        &manifest,
        MANIFEST.to_owned() + "[agents.toggles]\ndisable = [\"skill:typo\"]\n",
    )
    .unwrap();
    sync(&env);

    let rules = env.path().join(RULES);
    let dotfiles = env.path().join("elsewhere");
    fs::write(&dotfiles, fs::read(&rules).unwrap()).unwrap();
    fs::remove_file(&rules).unwrap();
    std::os::unix::fs::symlink(&dotfiles, &rules).unwrap();
    let installed = env.path().join(".claude/skills/solo/SKILL.md");
    fs::write(&installed, "edited\n").unwrap();
    edit_instructions(&env, "Rule two\n");

    let codes = |diagnostics: &Value| -> Vec<String> {
        diagnostics
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["code"].as_str().unwrap().to_owned())
            .collect()
    };
    let (_, first) = run(&env, &["sync", "--yes", "--format", "json"]);
    for code in ["drift", "symlink_replaced", "toggle_unknown_item"] {
        assert!(codes(&first).contains(&code.to_owned()), "{first}");
    }
    assert_hit(&env, "restored drift");
    let (_, second) = run(&env, &["sync", "--yes", "--format", "json"]);
    assert!(!codes(&second).contains(&"drift".to_owned()), "{second}");
    assert!(
        !codes(&second).contains(&"symlink_replaced".to_owned()),
        "{second}"
    );
    assert!(
        codes(&second).contains(&"toggle_unknown_item".to_owned()),
        "{second}"
    );
}

#[test]
fn nothing_is_saved_after_a_partial_apply_a_dry_run_or_a_project_sync() {
    let env = fixture(MANIFEST);
    sync(&env);
    edit_instructions(&env, "Rule two\n");
    let saved = inode(&cache(&env));
    run(&env, &["sync", "--dry-run", "--format", "json"]);
    let project = env.path().join("project");
    fs::create_dir_all(project.join(".muster")).unwrap();
    fs::write(project.join(".muster/muster.toml"), "version = 1\n").unwrap();
    let project = project.display().to_string();
    run(
        &env,
        &["sync", "--yes", "--project", &project, "--format", "json"],
    );
    assert_eq!(inode(&cache(&env)), saved);

    // A directory in the way fails one agent; the others are applied.
    let blocked = env.path().join(RULES);
    fs::remove_file(&blocked).unwrap();
    fs::create_dir(&blocked).unwrap();
    let _ = env.run(&["sync", "--yes"]).output().unwrap();
    assert_eq!(inode(&cache(&env)), saved);
    fs::remove_dir(&blocked).unwrap();
    assert_eq!(
        plan(&env).0["changes"],
        1,
        "the failed file is still pending"
    );
}

#[test]
fn what_disables_the_cache_still_does_after_an_apply() {
    for extra in [
        "[secrets.\"env://DOCS\"]\nallow = [\"claude\"]\n\
         [mcp.api]\ncommand = \"api\"\nenv = { KEY = \"env://DOCS\" }\n",
        "[secrets.\"env://DOCS\"]\nallow = [\"claude\"]\n[agents.providers]\n\
         claude = \"x\"\n[providers.x]\nkind = \"anthropic\"\nkey = \"env://DOCS\"\n",
    ] {
        let env = fixture(&(MANIFEST.to_owned() + extra));
        let out = env
            .run(&["sync", "--yes"])
            .env("DOCS", "from-env")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!cache(&env).exists(), "{extra}");
    }

    let env = fixture(MANIFEST);
    fs::write(
        env.config_dir().join("muster.lock"),
        "[agents.nothing]\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    let _ = env.run(&["sync", "--yes"]).output().unwrap();
    assert!(env.path().join(".claude/CLAUDE.md").exists());
    assert!(!cache(&env).exists(), "pinned agent");
}

#[test]
fn a_member_that_records_its_applied_profile_still_hits() {
    let env = MusterEnv::new();
    env.run(&["init", "--yes"]).assert().success();
    fs::write(env.config_dir().join("AGENTS.md"), "Rule one\n").unwrap();
    let recorded = || {
        let text = fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
        let manifest: toml::Table = text.parse().unwrap();
        let machines = manifest["machines"].as_table().unwrap();
        let own = machines.values().next().unwrap();
        own.get("applied_profile").map(|v| v.to_string())
    };
    sync(&env);
    let before = recorded();
    assert!(before.is_some());
    edit_instructions(&env, "Rule two\n");
    sync(&env);
    assert_ne!(recorded(), before, "the sync rewrote muster.toml");
    assert_hit(&env, "recorded profile");
}

#[test]
fn a_symlinked_file_is_watched_through_its_link() {
    let env = fixture(MANIFEST);
    let real = env.path().join("notes.md");
    fs::write(&real, "Rule one\n").unwrap();
    fs::remove_file(env.config_dir().join("AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(&real, env.config_dir().join("AGENTS.md")).unwrap();
    sync(&env);
    assert_hit(&env, "symlinked source");
    fs::write(&real, "Rule two\n").unwrap();
    assert_eq!(sync(&env)["applied"], true);
}

#[test]
fn what_a_plan_reads_from_path_is_checked_too() {
    let env = fixture(&(MANIFEST.to_owned() + "[mcp_server]\nregister = true\n"));
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    sync(&env);
    assert_hit(&env, "same executables");

    env.fake_exe("claude", "echo '3.0.0 (Claude Code)'");
    let saved = inode(&cache(&env));
    assert_eq!(plan(&env).0["changes"], 0);
    assert_ne!(inode(&cache(&env)), saved, "the agent was upgraded");

    // On `PATH`, the built-in MCP server is started by name.
    let bin = std::env::split_paths(&env.path_var()).next().unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_muster"), bin.join("muster")).unwrap();
    assert_ne!(plan(&env).0["changes"], 0);
}

#[test]
fn a_cache_from_the_future_is_ignored() {
    let env = fixture(MANIFEST);
    sync(&env);
    // The clock was moved back since: the time the cache was written (after
    // the format version and the generation) is ahead of it.
    let mut raw = fs::read(cache(&env)).unwrap();
    let written = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    raw[16..24].copy_from_slice(&(written + 3_600_000).to_le_bytes());
    fs::write(cache(&env), raw).unwrap();
    let saved = inode(&cache(&env));
    assert_eq!(plan(&env).0["changes"], 0);
    assert_ne!(inode(&cache(&env)), saved, "answered from the cache");
}

#[test]
fn sources_declared_elsewhere_are_watched() {
    let manifest = MANIFEST
        .replace("source = \"skills\"", "source = \"own/skills\"")
        .replace("files/tool", "own/tool")
        + "[agents.instructions]\nsource = \"own/rules.md\"\n";
    let env = fixture(MANIFEST);
    let dir = env.config_dir();
    fs::create_dir(dir.join("own")).unwrap();
    fs::rename(dir.join("skills"), dir.join("own/skills")).unwrap();
    fs::rename(dir.join("files/tool"), dir.join("own/tool")).unwrap();
    fs::rename(dir.join("AGENTS.md"), dir.join("own/rules.md")).unwrap();
    fs::write(dir.join("muster.toml"), manifest).unwrap();
    sync(&env);
    assert_hit(&env, "other folders");
    for (source, text) in [
        ("own/rules.md", "Rule two\n"),
        ("own/tool", "#!/bin/bash\n"),
        ("own/AGENTS.claude.md", "Only Claude\n"),
    ] {
        fs::write(dir.join(source), text).unwrap();
        assert_ne!(plan(&env).0["changes"], 0, "{source}");
        sync(&env);
        assert_eq!(plan(&env).0["changes"], 0, "{source}");
    }
}

/// Edits made while a sync runs, held at a point of it by the debug build.
#[cfg(debug_assertions)]
mod window {
    use super::*;

    /// Runs a sync that applies a change, with `edit` made at `point`.
    fn sync_with_edit(env: &MusterEnv, point: &str, edit: impl FnOnce()) {
        let marker = env.path().join("paused");
        let mut sync = env.run(&["sync", "--yes"]);
        sync.env(
            "MUSTER_TEST_SYNC_PAUSE",
            format!("{point}:{}", marker.display()),
        );
        std::thread::scope(|scope| {
            let sync = scope.spawn(move || sync.output().unwrap());
            while !marker.exists() {
                assert!(!sync.is_finished(), "the sync never reached {point}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            edit();
            fs::remove_file(&marker).unwrap();
            let out = sync.join().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        });
    }

    fn set_mtime(path: &Path, time: std::time::SystemTime) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    /// Same size and the same mtime: what an edit within one tick of a coarse
    /// clock, or after the clock moved back, leaves behind.
    fn edit_unnoticed(path: &Path, from: &str, to: &str) {
        assert_eq!(from.len(), to.len());
        let modified = fs::metadata(path).unwrap().modified().unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains(from), "{text}");
        fs::write(path, text.replace(from, to)).unwrap();
        set_mtime(path, modified);
    }

    const POINTS: [&str; 2] = ["before-commit", "before-converged-save"];

    #[test]
    fn an_edit_to_an_installed_file_during_the_sync_is_drift_on_the_next_run() {
        for point in POINTS {
            for (file, managed) in [
                (RULES, "Rule two"),
                (".claude/skills/solo/SKILL.md", "Body"),
            ] {
                // The first was written by this sync, the second left alone.
                let env = fixture(MANIFEST);
                sync(&env);
                edit_instructions(&env, "Rule two\n");
                let path = env.path().join(file);
                sync_with_edit(&env, point, || {
                    let text = fs::read_to_string(&path).unwrap();
                    assert!(text.contains(managed), "{text}");
                    fs::write(&path, text.replace(managed, "mine")).unwrap();
                });
                let (planned, diagnostics) = plan(&env);
                assert_eq!(planned["changes"], 1, "{point} {file}");
                assert!(diagnostics.to_string().contains("\"drift\""));
                assert_eq!(sync(&env)["applied"], true, "{point} {file}");
                assert!(!fs::read_to_string(&path).unwrap().contains("mine"));
            }
        }
    }

    #[test]
    fn an_edit_that_keeps_size_and_mtime_right_after_the_write_is_drift() {
        for point in POINTS {
            let env = fixture(MANIFEST);
            sync(&env);
            edit_instructions(&env, "Rule two\n");
            let path = env.path().join(RULES);
            sync_with_edit(&env, point, || edit_unnoticed(&path, "two", "TWO"));
            assert_eq!(plan(&env).0["changes"], 1, "{point}");
        }
    }

    #[test]
    fn a_source_edited_during_the_sync_is_applied_by_the_next_run() {
        for point in POINTS {
            let env = fixture(MANIFEST);
            sync(&env);
            edit_instructions(&env, "Rule two\n");
            sync_with_edit(&env, point, || edit_instructions(&env, "Rule 3\n"));
            assert_ne!(plan(&env).0["changes"], 0, "{point}: instructions");
            sync(&env);
            let text = fs::read_to_string(env.path().join(RULES)).unwrap();
            assert!(text.contains("Rule 3"), "{point}: {text}");

            edit_instructions(&env, "Rule four\n");
            let manifest = env.config_dir().join("muster.toml");
            sync_with_edit(&env, point, || {
                let text = fs::read_to_string(&manifest).unwrap();
                fs::write(&manifest, text.replace("\"docs\"", "\"docs-v2\"")).unwrap();
            });
            assert_ne!(plan(&env).0["changes"], 0, "{point}: manifest");
        }
    }

    #[test]
    fn a_dotfile_made_non_executable_during_the_sync_is_repaired() {
        use std::os::unix::fs::PermissionsExt;
        for point in POINTS {
            let env = fixture(MANIFEST);
            sync(&env);
            fs::write(env.config_dir().join("files/tool"), "#!/bin/bash\n").unwrap();
            let path = env.path().join("sample/tool");
            sync_with_edit(&env, point, || {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            });
            assert_eq!(plan(&env).0["changes"], 1, "{point}");
        }
    }

    #[test]
    fn a_crash_before_the_save_leaves_a_full_plan_to_the_next_run() {
        let env = fixture(MANIFEST);
        sync(&env);
        let saved = inode(&cache(&env));
        edit_instructions(&env, "Rule two\n");
        env.run(&["sync", "--yes"])
            .env("MUSTER_TEST_SYNC_CRASH", "before-converged-save")
            .assert()
            .code(86);
        assert_eq!(inode(&cache(&env)), saved, "still the previous cache");
        edit_unnoticed(&env.path().join(RULES), "two", "TWO");
        assert_eq!(plan(&env).0["changes"], 1);
    }

    /// Whole-second times (HFS+, FAT, some network filesystems), and times
    /// ahead of a clock that was moved back.
    #[test]
    fn coarse_and_future_times_do_not_hide_an_edit() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let future = Duration::from_secs(now.as_secs() + 3600) + Duration::from_nanos(7);
        for coarse in [true, false] {
            let env = fixture(MANIFEST);
            sync(&env);
            edit_instructions(&env, "Rule two\n");
            let path = env.path().join(RULES);
            sync_with_edit(&env, "before-commit", || {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                let time = if coarse {
                    Duration::from_secs(now.as_secs())
                } else {
                    future
                };
                set_mtime(&path, UNIX_EPOCH + time);
            });
            assert_hit(&env, "racy file");
            edit_unnoticed(&path, "two", "TWO");
            assert_eq!(plan(&env).0["changes"], 1, "coarse: {coarse}");
        }
    }
}
