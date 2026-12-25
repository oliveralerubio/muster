//! The converged stat cache (`converged-cache.bin`): it notices every input a
//! plan reads, and a sync that only changed the text of files keeps it.
#![cfg(unix)]

use crate::support::MusterEnv;

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

fn cache(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster/converged-cache.bin")
}

/// The generation the cache answers for, and the latest one.
fn cached_generation(env: &MusterEnv) -> (Option<u64>, Option<u64>) {
    let cached = fs::read(cache(env))
        .ok()
        .map(|raw| u64::from_le_bytes(raw[8..16].try_into().unwrap()));
    let latest = fs::read_dir(env.path().join(".local/state/muster/generations"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.unwrap().file_name().to_str()?.parse().ok())
        .max();
    (cached, latest)
}

/// Whether the last sync kept the cached answer for the generation it wrote.
fn kept(env: &MusterEnv) -> bool {
    let (cached, latest) = cached_generation(env);
    latest.is_some() && cached == latest
}

/// Takes out of `full` the one thing the cache leaves for a later full plan on
/// purpose: that an agent saved its own file, with nothing to change in it.
fn without_agent_saves(cached: &Value, mut full: Value) -> Value {
    let files = |agent: usize| format!("/result/agents/{agent}/files");
    for agent in 0.. {
        let Some(count) = full.pointer(&files(agent)).and_then(Value::as_array) else {
            return full;
        };
        for file in 0..count.len() {
            let at = format!("{}/{file}", files(agent));
            let entry = full.pointer_mut(&at).unwrap();
            let path = entry["path"].clone();
            let own = path.as_str().is_some_and(|path| {
                path.ends_with("/.claude.json") || path.ends_with("/.codex/config.toml")
            });
            let silent = cached
                .pointer(&at)
                .is_some_and(|cached| cached["path"] == path && cached["drift"] == false);
            if own && silent && entry["drift"] == true && entry["changed"] == false {
                entry["drift"] = false.into();
                let diagnostics = full["diagnostics"].as_array_mut().unwrap();
                diagnostics.retain(|d| d["code"] != "drift" || d["path"] != path);
            }
        }
    }
    unreachable!()
}

/// `plan` says the same with the cache and without it: result, diagnostics
/// and exit code. The cache is left as the first of the two had it.
fn assert_same_answer(env: &MusterEnv, when: &str) {
    let answer = |env: &MusterEnv| {
        let (out, envelope) = env.run_json(&["plan", "--format", "json"]);
        (out.status.code(), envelope.raw)
    };
    let cached = answer(env);
    let aside = cache(env).with_extension("aside");
    let had_cache = fs::rename(cache(env), &aside).is_ok();
    let (code, full) = answer(env);
    let full = (code, without_agent_saves(&cached.1, full));
    assert_eq!(cached, full, "{when}: the cache changed the answer");
    if had_cache {
        fs::rename(&aside, cache(env)).unwrap();
    } else {
        let _ = fs::remove_file(cache(env));
    }
}

const SKILL: &str = "---\nname: solo\ndescription: Solo\n---\nBody\n";

/// Every kind of managed file: instructions, a skill, a subagent, an MCP
/// server and a dotfile.
fn rich() -> MusterEnv {
    let env = fixture(&format!("{MANIFEST}{RICH}"));
    let dir = env.config_dir();
    fs::create_dir_all(dir.join("skills/solo")).unwrap();
    fs::create_dir_all(dir.join("subagents")).unwrap();
    fs::create_dir_all(dir.join("files")).unwrap();
    fs::write(dir.join("skills/solo/SKILL.md"), SKILL).unwrap();
    fs::write(dir.join("skills/solo/run.sh"), "echo 1\n").unwrap();
    fs::write(
        dir.join("subagents/helper.md"),
        "---\nname: helper\ndescription: Helps\n---\nBody\n",
    )
    .unwrap();
    fs::write(dir.join("files/tool"), "one\n").unwrap();
    pin(&env);
    env
}

const RICH: &str = "[agents.skills]\nsource = \"skills\"\n\
    [agents.subagents]\nsource = \"subagents\"\n\
    [mcp.docs]\ncommand = \"docs\"\n[files.\"sample/tool\"]\nsource = \"files/tool\"\n";

fn pin(env: &MusterEnv) {
    env.run(&["skill", "pin", "solo", "--yes"])
        .assert()
        .success();
}

/// An installed file with the text of the instructions in it.
const RULES: &str = ".codex/AGENTS.md";

fn sync(env: &MusterEnv) -> Value {
    run(env, &["sync", "--yes", "--format", "json"])
}

#[test]
fn a_sync_that_only_changes_text_keeps_the_answer() {
    let env = rich();
    converge(&env);
    let sources: [(&str, &str); 4] = [
        ("AGENTS.md", "Rule two\n"),
        ("AGENTS.md", "Rule three\n"),
        (
            "skills/solo/SKILL.md",
            "---\nname: solo\ndescription: S\n---\n2\n",
        ),
        (
            "subagents/helper.md",
            "---\nname: helper\ndescription: H\n---\n2\n",
        ),
    ];
    for (source, text) in sources {
        // Right before the sync, as a pull does. What the previous sync wrote
        // must be older than that.
        std::thread::sleep(Duration::from_millis(60));
        fs::write(env.config_dir().join(source), text).unwrap();
        if source.starts_with("skills") {
            pin(&env);
        }
        assert_eq!(sync(&env)["applied"], true, "{source}");
        assert!(kept(&env), "{source}: the next run plans again");
        let saved = fs::metadata(cache(&env)).unwrap().ino();
        assert_eq!(sync(&env)["changes"], 0, "{source}");
        assert_eq!(fs::metadata(cache(&env)).unwrap().ino(), saved, "{source}");
        assert_same_answer(&env, source);
    }
}

#[test]
fn a_member_that_records_its_applied_profile_keeps_the_answer() {
    let env = MusterEnv::new();
    env.run(&["init", "--yes"]).assert().success();
    fs::write(env.config_dir().join("AGENTS.md"), "Rule one\n").unwrap();
    converge(&env);
    let manifest = || fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
    let before = manifest();
    fs::write(env.config_dir().join("AGENTS.md"), "Rule two\n").unwrap();
    assert_eq!(sync(&env)["applied"], true);
    assert_ne!(manifest(), before, "the sync recorded the applied profile");
    assert!(kept(&env));
    assert_same_answer(&env, "recorded profile");
}

#[test]
fn any_other_sync_leaves_the_next_run_to_plan() {
    type Step = fn(&MusterEnv);
    let steps: [(&str, Step); 9] = [
        ("changed MCP server", |env| {
            manifest(env, "\"docs\"", "\"d2\"")
        }),
        ("changed dotfile", |env| source(env, "files/tool", "two\n")),
        ("new skill file", |env| {
            source(env, "skills/solo/new.md", "New\n");
            pin(env);
        }),
        ("removed skill file", |env| {
            fs::remove_file(env.config_dir().join("skills/solo/run.sh")).unwrap();
            pin(env);
        }),
        ("new warning", |env| {
            let toggle = "[agents.toggles]\ndisable = [\"skill:typo\"]\n[mcp.docs]";
            manifest(env, "[mcp.docs]", toggle);
        }),
        ("drift", |env| {
            let path = env.path().join(RULES);
            let text = fs::read_to_string(&path).unwrap();
            fs::write(path, text.replace("Rule", "Mine")).unwrap();
        }),
        ("replaced symlink", |env| {
            let path = env.path().join(RULES);
            fs::rename(&path, env.path().join("kept.md")).unwrap();
            symlink(env.path().join("kept.md"), path).unwrap();
        }),
        ("block markers in the text", |env| {
            let text = fs::read_to_string(env.path().join(RULES)).unwrap();
            source(env, "AGENTS.md", &text);
        }),
        ("external secret", |env| {
            let secret = "[secrets.\"env://KEY\"]\nallow = [\"claude\"]\n\
                [mcp.docs]\nenv = { KEY = \"env://KEY\" }";
            manifest(env, "[mcp.docs]", secret);
        }),
    ];
    for (name, step) in steps {
        let env = rich();
        converge(&env);
        source(&env, "AGENTS.md", "Rule two\n");
        step(&env);
        let _ = env.run(&["sync", "--yes"]).output().unwrap();
        assert!(!kept(&env), "{name}");
        assert_same_answer(&env, name);
    }
}

fn source(env: &MusterEnv, name: &str, text: &str) {
    fs::write(env.config_dir().join(name), text).unwrap();
}

fn manifest(env: &MusterEnv, from: &str, to: &str) {
    let path = env.config_dir().join("muster.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(path, text.replacen(from, to, 1)).unwrap();
}

/// The sync records the applied profile in the manifest, so the copy it just
/// planned is old.
#[test]
fn a_copy_of_the_manifest_is_planned_again() {
    let env = MusterEnv::new();
    env.run(&["init", "--yes"]).assert().success();
    source(&env, "AGENTS.md", "Rule one\n");
    let path = env.config_dir().join("muster.toml");
    let text = fs::read_to_string(&path).unwrap();
    let copy = "\n[files.\"sample/copy\"]\nsource = \"muster.toml\"\n";
    fs::write(&path, text + copy).unwrap();
    env.run(&["trust", "resign", "--yes"]).assert().success();
    sync(&env);
    converge(&env);
    source(&env, "AGENTS.md", "Rule two\n");
    assert_eq!(sync(&env)["applied"], true);
    assert_ne!(changes(&env), 0, "the copy is out of date");
    assert_same_answer(&env, "copy of the manifest");
}

#[test]
fn a_link_to_a_file_the_sync_wrote_is_planned_again() {
    let env = rich();
    let (claude, codex) = (env.path().join(".claude/AGENTS.md"), env.path().join(RULES));
    sync(&env);
    fs::remove_file(&claude).unwrap();
    symlink(&codex, &claude).unwrap();
    converge(&env);
    source(&env, "AGENTS.codex.md", "Only Codex\n");
    assert_eq!(sync(&env)["applied"], true);
    assert_ne!(changes(&env), 0, "Claude reads the text for Codex");
    assert_same_answer(&env, "link to a written file");
}

#[cfg(debug_assertions)]
#[test]
fn a_generation_damaged_after_the_sync_wrote_it_is_reported() {
    let env = rich();
    converge(&env);
    source(&env, "AGENTS.md", "Rule two\n");
    let latest = |env: &MusterEnv| cached_generation(env).1.unwrap().to_string();
    assert!(sync_with_edit(&env, "before-cache-save", || {
        let generations = env.path().join(".local/state/muster/generations");
        let metadata = generations.join(latest(&env)).join("generation.json");
        fs::write(metadata, "not JSON").unwrap();
    }));
    assert!(!kept(&env));
    let out = env.run(&["plan"]).output().unwrap();
    assert!(!out.status.success(), "the cache hid a corrupt generation");
}

/// Reading a FIFO waits for a writer.
#[test]
fn a_recent_fifo_among_the_sources_does_not_block() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let env = rich();
    let fifo = env.config_dir().join("files/pipe");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Always recent, whenever the plan starts.
            while !done.load(Ordering::Relaxed) {
                let mode = fs::Permissions::from_mode(0o600);
                fs::set_permissions(&fifo, mode).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let out = env.run(&["plan"]).timeout(Duration::from_secs(60)).output();
        done.store(true, Ordering::Relaxed);
        assert!(out.unwrap().status.success(), "the plan never ended");
    });
}

/// Found by the random test below: the answer kept from before the sync still
/// reported the drift that the sync had just settled.
#[test]
fn an_answer_that_reported_drift_is_not_kept() {
    let env = rich();
    converge(&env);
    let path = env.path().join(RULES);
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("My own notes\n\n{text}")).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(changes(&env), 0, "only text outside the managed block");
    source(&env, "AGENTS.md", "Rule two\n");
    assert_eq!(sync(&env)["applied"], true);
    assert!(!kept(&env));
    assert_same_answer(&env, "settled drift");
}

#[test]
fn a_dry_run_a_project_sync_or_a_partial_apply_keep_nothing() {
    let env = rich();
    converge(&env);
    source(&env, "AGENTS.md", "Rule two\n");
    let saved = fs::read(cache(&env)).unwrap();
    run(&env, &["sync", "--dry-run", "--format", "json"]);
    let project = env.path().join("project");
    fs::create_dir_all(project.join(".muster")).unwrap();
    fs::write(project.join(".muster/muster.toml"), "version = 1\n").unwrap();
    let project = project.display().to_string();
    run(
        &env,
        &["sync", "--yes", "--project", &project, "--format", "json"],
    );
    let blocked = env.path().join(RULES);
    fs::remove_file(&blocked).unwrap();
    fs::create_dir(&blocked).unwrap();
    let _ = env.run(&["sync", "--yes"]).output().unwrap();
    assert_eq!(fs::read(cache(&env)).unwrap(), saved);
    fs::remove_dir(&blocked).unwrap();
    assert_ne!(changes(&env), 0, "the failed file is still pending");
}

/// Rewrites `path` keeping its size and mtime.
fn edit_unnoticed(path: &Path, from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{text}");
    fs::write(path, text.replace(from, to)).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
}

#[test]
fn an_edit_right_after_the_sync_is_planned_even_with_the_same_size_and_mtime() {
    let env = rich();
    converge(&env);
    source(&env, "AGENTS.md", "Rule two\n");
    sync(&env);
    assert!(kept(&env));
    edit_unnoticed(&env.path().join(RULES), "two", "TWO");
    assert_ne!(changes(&env), 0);
}

/// Whole-second times (FAT, some network filesystems), and times ahead of a
/// clock that was moved back.
#[test]
fn coarse_and_future_times_do_not_hide_an_edit() {
    let now = std::time::SystemTime::now();
    let second = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    for time in [
        std::time::UNIX_EPOCH + Duration::from_secs(second),
        now + Duration::from_secs(3600),
    ] {
        let env = rich();
        converge(&env);
        for name in ["AGENTS.md", "skills/solo/SKILL.md"] {
            let path = env.config_dir().join(name);
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        }
        source(
            &env,
            "subagents/helper.md",
            "---\nname: helper\ndescription: H\n---\n2\n",
        );
        sync(&env);
        assert!(kept(&env));
        assert_same_answer(&env, "racy sources");
        edit_unnoticed(&env.config_dir().join("AGENTS.md"), "one", "ONE");
        assert_ne!(changes(&env), 0);
    }
}

/// Runs a sync held at `point` (debug builds of Muster only) while `edit` runs.
fn sync_with_edit(env: &MusterEnv, point: &str, edit: impl FnOnce()) -> bool {
    let marker = env.path().join("paused");
    let mut sync = env.run(&["sync", "--yes"]);
    sync.env(
        "MUSTER_TEST_SYNC_PAUSE",
        format!("{point}:{}", marker.display()),
    );
    std::thread::scope(|scope| {
        let sync = scope.spawn(move || sync.output().unwrap());
        while !marker.exists() && !sync.is_finished() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let paused = marker.exists();
        edit();
        let _ = fs::remove_file(&marker);
        sync.join().unwrap();
        paused
    })
}

const POINTS: [&str; 2] = ["before-commit", "before-cache-save"];

#[cfg(debug_assertions)]
#[test]
fn an_edit_while_the_sync_runs_is_planned_by_the_next_run() {
    type Edit = fn(&MusterEnv);
    let edits: [(&str, Edit); 8] = [
        ("file the sync wrote", |env| {
            edit_unnoticed(&env.path().join(RULES), "two", "TWO")
        }),
        ("file it left alone", |env| {
            fs::write(env.path().join(".claude/skills/solo/SKILL.md"), "Mine\n").unwrap()
        }),
        ("file it left alone, deleted", |env| {
            fs::remove_file(env.path().join(".claude/skills/solo/SKILL.md")).unwrap()
        }),
        ("instructions", |env| source(env, "AGENTS.md", "Rule 3\n")),
        ("instructions, deleted", |env| {
            fs::remove_file(env.config_dir().join("AGENTS.md")).unwrap()
        }),
        ("new overlay", |env| {
            source(env, "AGENTS.codex.md", "More\n")
        }),
        ("manifest", |env| manifest(env, "\"docs\"", "\"d2\"")),
        ("dotfile mode", |env| {
            manifest(env, "\"files/tool\"", "\"files/tool\"\nexecutable = true")
        }),
    ];
    for point in POINTS {
        for (name, edit) in edits {
            let env = rich();
            converge(&env);
            source(&env, "AGENTS.md", "Rule two\n");
            assert!(sync_with_edit(&env, point, || edit(&env)));
            assert_ne!(changes(&env), 0, "{point}: {name}");
            assert_same_answer(&env, name);
        }
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_crash_before_the_cache_is_saved_leaves_a_full_plan() {
    let env = rich();
    converge(&env);
    source(&env, "AGENTS.md", "Rule two\n");
    env.run(&["sync", "--yes"])
        .env("MUSTER_TEST_SYNC_CRASH", "before-cache-save")
        .assert()
        .code(86);
    assert!(!kept(&env));
    assert_same_answer(&env, "crash");
}

/// A small deterministic generator (SplitMix64), so a seed names a sequence.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// One random change to the sources, the installed files or the machine.
/// Failing to make it (nothing there to edit) is fine.
fn disturb(env: &MusterEnv, rng: &mut Rng, step: usize) -> String {
    let (home, dir) = (env.path(), env.config_dir());
    let bin = std::env::split_paths(&env.path_var()).next().unwrap();
    let installed = rng.pick(&[
        RULES,
        ".claude/AGENTS.md",
        ".claude/CLAUDE.md",
        ".claude/skills/solo/SKILL.md",
        ".agents/skills/solo/run.sh",
        ".claude/agents/helper.md",
        ".claude.json",
        ".codex/config.toml",
        "sample/tool",
    ]);
    let path = home.join(installed);
    let text = fs::read_to_string(&path).unwrap_or_default();
    let word = ["alpha", "beta\n\ngamma", "Body"][rng.below(3)];
    // Text edits come up most: they are what a sync keeps the answer for.
    let kind = rng.below(36);
    match kind {
        0..=7 => {
            let _ = fs::write(dir.join("AGENTS.md"), format!("Rule {step} {word}\n"));
        }
        8..=11 => {
            let _ = fs::write(dir.join("skills/solo/SKILL.md"), format!("{SKILL}{step}\n"));
            if rng.below(4) > 0 {
                let _ = env.run(&["skill", "pin", "solo", "--yes"]).output();
            }
        }
        12 | 13 => {
            let text = format!("---\nname: helper\ndescription: Helps\n---\n{step}\n");
            let _ = fs::write(dir.join("subagents/helper.md"), text);
        }
        14 => {
            let name = rng.pick(&["AGENTS.claude.md", "AGENTS.codex.md", "AGENTS.nope.md"]);
            if fs::remove_file(dir.join(name)).is_err() {
                let _ = fs::write(dir.join(name), format!("Only {step}\n"));
            }
        }
        15 => {
            let extra = dir.join("skills/solo/extra.md");
            if fs::remove_file(&extra).is_err() {
                let _ = fs::write(&extra, "Extra\n");
            }
            let _ = env.run(&["skill", "pin", "solo", "--yes"]).output();
        }
        16 => {
            let _ = fs::write(&path, text.replacen(['e', 'o'], "0", 1));
        }
        17 => {
            let _ = fs::write(&path, format!("Mine {step}\n\n{text}"));
        }
        18 => {
            let _ = fs::write(&path, text.replacen('e', "E", 1));
        }
        19 => {
            let _ = fs::write(&path, &text);
        }
        20 => {
            let _ = fs::remove_file(&path);
        }
        21 => {
            let kept = home.join(format!("kept-{step}"));
            if !path.is_symlink() && fs::rename(&path, &kept).is_ok() {
                symlink(&kept, &path).unwrap();
            }
        }
        22 => {
            let mode = [0o600, 0o644, 0o755][rng.below(3)];
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
        }
        23 => {
            // In the way of the next write: that agent fails.
            if path.is_dir() {
                let _ = fs::remove_dir(&path);
            } else if fs::remove_file(&path).is_ok() {
                fs::create_dir(&path).unwrap();
            }
        }
        24 => {
            let off = "[agents.toggles]\ndisable = [\"skill:solo@claude\"]\n[mcp.docs]";
            let text = fs::read_to_string(dir.join("muster.toml")).unwrap();
            if text.contains(off) {
                manifest(env, off, "[mcp.docs]");
            } else {
                manifest(env, "[mcp.docs]", off);
            }
        }
        25 => {
            manifest(env, "command = \"d", "command = \"dd");
        }
        26 => {
            let text = fs::read_to_string(dir.join("muster.toml")).unwrap();
            if text.contains("executable") {
                manifest(env, "executable = true\n", "");
            } else {
                manifest(
                    env,
                    "\"files/tool\"\n",
                    "\"files/tool\"\nexecutable = true\n",
                );
            }
        }
        27 => {
            let _ = fs::write(dir.join("files/tool"), format!("tool {step}\n"));
        }
        28 => {
            let version = ["2.1.0", "3.0.0"][rng.below(2)];
            env.fake_exe("claude", &format!("echo '{version} (Claude Code)'"));
        }
        29 => {
            let link = bin.join("muster");
            if fs::remove_file(&link).is_err() {
                symlink(assert_cmd::cargo::cargo_bin("muster"), link).unwrap();
            }
        }
        30 => {
            let real = home.join("rules-elsewhere.md");
            let rules = dir.join("AGENTS.md");
            if !rules.is_symlink() && fs::rename(&rules, &real).is_ok() {
                symlink(&real, &rules).unwrap();
            }
        }
        31 => {
            let _ = env.run(&["agents", "apply", "--yes"]).output();
        }
        32 => {
            let _ = env.run(&["rollback", "1", "--yes"]).output();
        }
        33 => {
            // An overlay kept in a folder elsewhere.
            let (link, shared) = (dir.join("skill-overlays/solo"), home.join("shared"));
            if !link.is_symlink() || rng.below(2) == 0 {
                fs::create_dir_all(&shared).unwrap();
                let _ = fs::create_dir(dir.join("skill-overlays"));
                let _ = symlink(&shared, &link);
                fs::write(shared.join("SKILL.append.md"), format!("{step}\n")).unwrap();
            } else {
                fs::remove_file(&link).unwrap();
            }
        }
        34 => {
            // Codex's folder kept elsewhere, and moved again.
            let (codex, kept) = (home.join(".codex"), home.join(format!("codex-{step}")));
            let now = fs::read_link(&codex).unwrap_or_else(|_| codex.clone());
            if fs::rename(now, &kept).is_ok() {
                let _ = fs::remove_file(&codex);
                symlink(&kept, &codex).unwrap();
            }
        }
        _ => {
            let _ = env.run(&["status"]).output();
        }
    }
    format!("{kind} {installed}")
}

/// Random changes and syncs: after every step, `plan` gives the same answer
/// with the cache as without it, and enough answers come from a cache that a
/// sync kept. `MUSTER_STAT_CACHE_CASES` runs more sequences than CI does, and
/// `MUSTER_STAT_CACHE_SEED` starts at another one.
#[test]
fn random_changes_never_get_another_answer_from_the_cache() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let number = |name: &str, default: u64| -> u64 {
        std::env::var(name).map_or(default, |v| v.parse().unwrap())
    };
    let first = number("MUSTER_STAT_CACHE_SEED", 0);
    let last = first + number("MUSTER_STAT_CACHE_CASES", 8);
    let (next, keeps) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let sequence = |seed: u64| {
        let rng = &mut Rng(seed);
        let env = rich();
        converge(&env);
        let mut log = Vec::new();
        for step in 0..20 {
            for _ in 0..rng.below(3) {
                log.push(disturb(&env, rng, step));
            }
            // Mostly as in real use, where a sync finds only older files.
            if rng.below(4) > 0 {
                std::thread::sleep(Duration::from_millis(60));
            }
            match rng.below(5) {
                0 => {}
                1 => {
                    let point = rng.pick(&POINTS);
                    log.push(format!("sync, held {point}"));
                    let mut change = String::new();
                    sync_with_edit(&env, point, || change = disturb_files(&env, rng, step));
                    log.push(change);
                }
                _ => {
                    let before = cached_generation(&env).1;
                    let _ = env.run(&["sync", "--yes"]).output().unwrap();
                    let keep = kept(&env) && cached_generation(&env).1 != before;
                    keeps.fetch_add(usize::from(keep), Ordering::Relaxed);
                    log.push(format!("sync, kept {keep}"));
                }
            }
            assert_same_answer(&env, &format!("seed {seed}, after {log:#?}"));
            if rng.below(4) == 0 {
                // Settle, so that later steps start from a stored answer.
                let _ = env.run(&["sync", "--yes"]).output().unwrap();
                std::thread::sleep(Duration::from_millis(60));
                assert_same_answer(&env, &format!("seed {seed}, settled after {log:#?}"));
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| loop {
                let seed = first + next.fetch_add(1, Ordering::Relaxed) as u64;
                if seed >= last {
                    break;
                }
                sequence(seed);
            });
        }
    });
    let (keeps, cases) = (keeps.into_inner(), (last - first) as usize);
    println!("{cases} sequences, {keeps} syncs wrote something and kept the answer");
    assert!(keeps >= cases / 2, "only {keeps} kept answers in {cases}");
}

/// [`disturb`] without the changes that run Muster, which would wait for the
/// sync being held.
fn disturb_files(env: &MusterEnv, rng: &mut Rng, step: usize) -> String {
    match rng.below(5) {
        0 => source(env, "AGENTS.md", &format!("While {step}\n")),
        1 => source(env, "AGENTS.claude.md", &format!("While {step}\n")),
        2 => {
            let _ = fs::write(env.path().join(RULES), "Mine\n");
        }
        3 => {
            let _ = fs::remove_file(env.path().join(".claude/skills/solo/SKILL.md"));
        }
        _ => manifest(env, "command = \"d", "command = \"de"),
    }
    "while it ran".into()
}
