//! The converged stat cache (`converged-cache.bin`) must notice every input a
//! plan reads.
#![cfg(unix)]

use crate::support::MusterEnv;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use serde_json::Value;

const MANIFEST: &str = "version = 1\n[agents]\nenabled = [\"claude\", \"codex\"]\n\
    [mcp_server]\nregister = true\n";

fn fixture(manifest: &str) -> MusterEnv {
    let env = MusterEnv::new();
    fs::create_dir_all(env.config_dir()).unwrap();
    fs::write(env.config_dir().join("AGENTS.md"), "Rule one\n").unwrap();
    fs::write(env.config_dir().join("muster.toml"), manifest).unwrap();
    env
}

fn run(env: &MusterEnv, args: &[&str]) -> Value {
    let (out, envelope) = env.run_json(args);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    envelope.result().clone()
}

fn changes(env: &MusterEnv) -> Value {
    run(env, &["plan", "--format", "json"])["changes"].clone()
}

/// Applies the configuration and has a later plan save the cache.
fn converge(env: &MusterEnv) {
    run(env, &["sync", "--yes", "--format", "json"]);
    // Files touched within 50 ms of the plan are never trusted.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let cache = env.path().join(".local/state/muster/converged-cache.bin");
    let _ = fs::remove_file(&cache);
    assert_eq!(changes(env), 0);
    assert!(cache.exists(), "a converged plan saves the cache");
}

#[test]
fn an_edit_to_a_source_declared_elsewhere_is_planned() {
    let env = fixture(
        &(MANIFEST.to_owned()
            + "[agents.instructions]\nsource = \"own/rules.md\"\n\
               [agents.skills]\nsource = \"own/skills\"\n\
               [agents.subagents]\nsource = \"own/agents\"\n\
               [files.\"sample/tool\"]\nsource = \"own/tool\"\n"),
    );
    let own = env.config_dir().join("own");
    fs::create_dir_all(own.join("skills/solo")).unwrap();
    fs::create_dir_all(own.join("agents")).unwrap();
    let skill = "---\nname: solo\ndescription: Solo\n---\nBody\n";
    let agent = "---\nname: helper\ndescription: Helps\n---\nBody\n";
    fs::write(own.join("rules.md"), "Rule one\n").unwrap();
    fs::write(own.join("skills/solo/SKILL.md"), skill).unwrap();
    fs::write(own.join("agents/helper.md"), agent).unwrap();
    fs::write(own.join("tool"), "one\n").unwrap();
    env.run(&["skill", "pin", "solo", "--yes"])
        .assert()
        .success();
    for (source, text) in [
        ("rules.md", "Rule two\n".to_owned()),
        ("AGENTS.claude.md", "Only Claude\n".to_owned()),
        ("tool", "two\n".to_owned()),
        ("agents/helper.md", agent.replace("Body", "Other")),
        ("agents/second.md", agent.replace("helper", "second")),
    ] {
        converge(&env);
        fs::write(own.join(source), text).unwrap();
        assert_ne!(changes(&env), 0, "{source}");
    }
    converge(&env);
    fs::write(
        own.join("skills/solo/SKILL.md"),
        skill.replace("Body", "New"),
    )
    .unwrap();
    let plan = run(&env, &["plan", "--format", "json"]);
    assert_eq!(
        plan["skipped_skills"][0], "solo",
        "its pin no longer matches"
    );
}

#[test]
fn an_edit_behind_a_symlink_is_planned() {
    // Both a source and an installed file kept in a dotfiles repo.
    let env = fixture(MANIFEST);
    let source = env.path().join("dotfiles-rules.md");
    let relay = env.path().join("relay.md");
    fs::write(&source, "Rule one\n").unwrap();
    symlink("dotfiles-rules.md", &relay).unwrap();
    fs::remove_file(env.config_dir().join("AGENTS.md")).unwrap();
    symlink(&relay, env.config_dir().join("AGENTS.md")).unwrap();
    converge(&env);
    fs::write(&source, "Rule two\n").unwrap();
    assert_ne!(changes(&env), 0, "source");

    converge(&env);
    let installed = env.path().join(".codex/AGENTS.md");
    let kept = env.path().join("dotfiles-codex.md");
    fs::rename(&installed, &kept).unwrap();
    symlink(&kept, &installed).unwrap();
    converge(&env);
    let text = fs::read_to_string(&kept).unwrap();
    fs::write(&kept, text.replace("Rule two", "Mine")).unwrap();
    assert_ne!(changes(&env), 0, "installed file");
}

/// Neither the link nor the folder it points to changes with such an edit.
#[test]
fn an_edit_in_a_symlinked_folder_of_a_source_is_planned() {
    let skill = "---\nname: solo\ndescription: Solo\n---\nBody\n";
    for depth in ["", "references"] {
        let env = fixture(&(MANIFEST.to_owned() + "[agents.skills]\nsource = \"skills\"\n"));
        let dir = env.config_dir();
        fs::create_dir_all(dir.join("skills/solo")).unwrap();
        fs::write(dir.join("skills/solo/SKILL.md"), skill).unwrap();
        env.run(&["skill", "pin", "solo", "--yes"])
            .assert()
            .success();
        let shared = env.path().join("shared");
        fs::create_dir_all(shared.join(depth)).unwrap();
        let append = shared.join("SKILL.append.md");
        fs::write(&append, "First\n").unwrap();
        fs::write(shared.join(depth).join("more.md"), "First\n").unwrap();
        fs::create_dir_all(dir.join("skill-overlays")).unwrap();
        symlink(&shared, dir.join("skill-overlays/solo")).unwrap();
        for file in [append, shared.join(depth).join("more.md")] {
            run(&env, &["sync", "--yes", "--format", "json"]);
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(changes(&env), 0);
            fs::write(&file, "Other\n").unwrap();
            assert_ne!(changes(&env), 0, "{}", file.display());
        }
    }
}

/// Every file in there is older than the plan: only the link is new.
#[cfg(debug_assertions)]
#[test]
fn a_folder_switched_while_a_plan_runs_is_planned_by_the_next_one() {
    fn versions(at: &Path, file: &str, texts: [&str; 2]) {
        for (version, text) in ["v1", "v2"].into_iter().zip(texts) {
            fs::create_dir_all(at.join(version)).unwrap();
            fs::write(at.join(version).join(file), text).unwrap();
        }
        symlink("v1", at.join("current")).unwrap();
    }
    fn switch(at: &Path) {
        symlink("v2", at.join("new")).unwrap();
        fs::rename(at.join("new"), at.join("current")).unwrap();
    }
    type Step = fn(&MusterEnv);
    let cases: [(&str, Step, Step); 5] = [
        (
            "declared source",
            |env| versions(&env.config_dir().join("own"), "tool", ["one\n", "two\n"]),
            |env| switch(&env.config_dir().join("own")),
        ),
        (
            "declared source, folders renamed",
            |env| versions(&env.config_dir().join("own"), "tool", ["one\n", "two\n"]),
            |env| {
                let own = env.config_dir().join("own");
                fs::rename(own.join("v1"), own.join("old")).unwrap();
                fs::rename(own.join("v2"), own.join("v1")).unwrap();
            },
        ),
        (
            "link to another link",
            |env| {
                let own = env.config_dir().join("own");
                versions(&own, "tool", ["one\n", "two\n"]);
                let far = env.path().join("far");
                fs::create_dir(&far).unwrap();
                fs::rename(own.join("current"), far.join("current")).unwrap();
                for version in ["v1", "v2"] {
                    fs::rename(own.join(version), far.join(version)).unwrap();
                }
                symlink(far.join("current"), own.join("current")).unwrap();
            },
            |env| switch(&env.path().join("far")),
        ),
        (
            "source that is a link through the folder",
            |env| {
                versions(&env.config_dir().join("own"), "tool", ["one\n", "one\n"]);
                let far = env.path().join("far");
                versions(&far, "rules.md", ["Rule one\n", "Rule two\n"]);
                fs::remove_file(env.config_dir().join("AGENTS.md")).unwrap();
                symlink(
                    far.join("current/rules.md"),
                    env.config_dir().join("AGENTS.md"),
                )
                .unwrap();
            },
            |env| switch(&env.path().join("far")),
        ),
        (
            "installed files",
            |env| {
                versions(&env.config_dir().join("own"), "tool", ["one\n", "one\n"]);
                run(env, &["sync", "--yes", "--format", "json"]);
                let (codex, far) = (env.path().join(".codex"), env.path().join("far"));
                fs::create_dir(&far).unwrap();
                fs::rename(&codex, far.join("v1")).unwrap();
                fs::create_dir(far.join("v2")).unwrap();
                for entry in fs::read_dir(far.join("v1")).unwrap() {
                    let entry = entry.unwrap();
                    if entry.path().is_file() {
                        fs::copy(entry.path(), far.join("v2").join(entry.file_name())).unwrap();
                    }
                }
                let rules = far.join("v2/AGENTS.md");
                let text = fs::read_to_string(&rules).unwrap();
                fs::write(rules, text.replace("Rule", "Mine")).unwrap();
                symlink("v1", far.join("current")).unwrap();
                symlink(far.join("current"), codex).unwrap();
            },
            |env| switch(&env.path().join("far")),
        ),
    ];
    let manifest = MANIFEST.to_owned() + "[files.\"sample/tool\"]\nsource = \"own/current/tool\"\n";
    for (name, prepare, switch) in cases {
        let env = fixture(&manifest);
        prepare(&env);
        converge(&env);
        fs::remove_file(env.path().join(".local/state/muster/converged-cache.bin")).unwrap();
        edit_while_planning(&env, "plan", || switch(&env));
        assert_ne!(changes(&env), 0, "{name}");
    }
}

#[test]
fn a_change_on_path_is_planned() {
    let env = fixture(MANIFEST);
    let bin = std::env::split_paths(&env.path_var()).next().unwrap();
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    converge(&env);
    // Its version decides which layout Claude Code reads: plan again.
    let cache = env.path().join(".local/state/muster/converged-cache.bin");
    let saved = fs::metadata(&cache).unwrap().modified().unwrap();
    env.fake_exe("claude", "echo '3.0.0 (Claude Code)'");
    assert_eq!(changes(&env), 0);
    assert_ne!(fs::metadata(&cache).unwrap().modified().unwrap(), saved);

    // `muster` on `PATH` may change how the built-in MCP server is started:
    // plan again, although here the command in the files is kept.
    converge(&env);
    let saved = fs::metadata(&cache).unwrap().modified().unwrap();
    symlink(env!("CARGO_BIN_EXE_muster"), bin.join("muster")).unwrap();
    assert_eq!(changes(&env), 0);
    assert_ne!(fs::metadata(&cache).unwrap().modified().unwrap(), saved);
}

/// Runs `edit` after `command` planned and before it saves the cache.
#[cfg(debug_assertions)]
fn edit_while_planning(env: &MusterEnv, command: &str, edit: impl FnOnce()) {
    let marker = env.path().join("paused");
    let mut held = env.run(&[command, "--yes"]);
    held.env(
        "MUSTER_TEST_SYNC_PAUSE",
        format!("after-plan:{}", marker.display()),
    );
    std::thread::scope(|scope| {
        let held = scope.spawn(move || held.output().unwrap());
        while !marker.exists() {
            assert!(!held.is_finished(), "{command} never planned");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        edit();
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::remove_file(&marker).unwrap();
        held.join().unwrap();
    });
}

#[cfg(debug_assertions)]
#[test]
fn an_edit_while_a_plan_runs_is_planned_by_the_next_one() {
    type Edit = fn(&MusterEnv);
    let edits: [(&str, Edit); 5] = [
        ("installed file", |env| {
            let path = env.path().join(".codex/AGENTS.md");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(path, text.replace("Rule", "Mine")).unwrap();
        }),
        ("installed file, replaced by an older one", |env| {
            let (path, old) = (env.path().join(".codex/AGENTS.md"), env.path().join("old"));
            fs::write(&old, "Mine\n").unwrap();
            let file = fs::File::options().write(true).open(&old).unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
            fs::rename(old, path).unwrap();
        }),
        ("installed file, deleted", |env| {
            fs::remove_file(env.path().join(".codex/AGENTS.md")).unwrap();
        }),
        ("source", |env| {
            fs::write(env.config_dir().join("AGENTS.md"), "Rule two\n").unwrap();
        }),
        ("source, deleted", |env| {
            fs::remove_file(env.config_dir().join("AGENTS.md")).unwrap();
        }),
    ];
    for command in ["plan", "status", "sync"] {
        for (name, edit) in edits {
            let env = fixture(MANIFEST);
            converge(&env);
            fs::remove_file(env.path().join(".local/state/muster/converged-cache.bin")).unwrap();
            edit_while_planning(&env, command, || edit(&env));
            assert_ne!(changes(&env), 0, "{command}: {name}");
        }
    }
}
