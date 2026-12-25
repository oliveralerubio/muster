#![cfg(debug_assertions)]

use crate::support;

use std::collections::BTreeMap;
use std::fs;

use serde_json::Value;
use support::MusterEnv;

const FIXTURE: &str = "public fixture\n";
const PREEXISTING: &str = "already here\n";
const EDITED: &str = "edited after interruption\n";

fn manifest(env: &MusterEnv, files: &[&str]) {
    let mut text = String::from("version = 1\n[agents]\nenabled = []\n");
    for file in files {
        text.push_str(&format!(
            "[files.\"sample/{file}\"]\nsource = 'source.txt'\n"
        ));
    }
    fs::write(env.config_dir().join("muster.toml"), text).unwrap();
}

fn fixture() -> MusterEnv {
    let env = MusterEnv::new();
    fs::create_dir_all(env.config_dir()).unwrap();
    fs::create_dir(env.path().join("sample")).unwrap();
    fs::write(env.config_dir().join("source.txt"), FIXTURE).unwrap();
    fs::write(env.path().join("sample/adopted"), PREEXISTING).unwrap();
    env
}

fn generations(env: &MusterEnv) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(env.path().join(".local/state/muster/generations"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn ownership(env: &MusterEnv, generation: &str) -> BTreeMap<String, bool> {
    let path = env
        .path()
        .join(".local/state/muster/generations")
        .join(generation)
        .join("generation.json");
    let data: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    data["files"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, record)| {
            let name = path.rsplit('/').next().unwrap().to_string();
            (name, record["created"].as_bool().unwrap())
        })
        .collect()
}

fn files(env: &MusterEnv) -> BTreeMap<String, String> {
    fs::read_dir(env.path().join("sample"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn sync(env: &MusterEnv) {
    env.run_isolated(&["--yes", "sync"]).assert().success();
}

fn interrupt(env: &MusterEnv, point: &str) {
    env.run_isolated(&["--yes", "sync"])
        .env("MUSTER_TEST_SYNC_CRASH", point)
        .assert()
        .code(86);
}

#[test]
fn interrupted_sync_preserves_ownership_and_converges_like_a_normal_sync() {
    let control = fixture();
    let recovered = fixture();
    for env in [&control, &recovered] {
        manifest(env, &["adopted", "created"]);
    }
    sync(&control);
    interrupt(&recovered, "before-commit");
    assert_eq!(files(&recovered), files(&control));
    assert!(!generations(&recovered).contains(&"1".to_string()));

    sync(&recovered);
    assert_eq!(ownership(&control, "1").get("adopted"), Some(&false));
    assert_eq!(ownership(&control, "1").get("created"), Some(&true));
    assert_eq!(ownership(&recovered, "1"), ownership(&control, "1"));

    for env in [&control, &recovered] {
        manifest(env, &[]);
        sync(env);
        assert_eq!(generations(env), ["1", "2"]);
        assert_eq!(
            files(env),
            BTreeMap::from([("adopted".into(), FIXTURE.into())])
        );
        assert!(ownership(env, "2").is_empty());
        sync(env);
        assert_eq!(generations(env), ["1", "2"]);
    }
    assert_eq!(files(&recovered), files(&control));
}

#[test]
fn withdrawal_after_interruption_keeps_user_edits_and_old_generation_can_roll_back() {
    for interrupted in [false, true] {
        let env = fixture();
        manifest(&env, &["original"]);
        sync(&env);
        fs::write(env.config_dir().join("source.txt"), "changed\n").unwrap();
        manifest(&env, &["original", "adopted", "created", "edited"]);
        if interrupted {
            interrupt(&env, "before-commit");
            assert!(!generations(&env).contains(&"2".to_string()));
        } else {
            sync(&env);
        }
        assert_eq!(files(&env).len(), 4);
        fs::write(env.path().join("sample/edited"), EDITED).unwrap();
        manifest(&env, &[]);
        sync(&env);
        let expected = BTreeMap::from([
            ("adopted".into(), "changed\n".into()),
            ("edited".into(), EDITED.into()),
        ]);
        assert_eq!(files(&env), expected);
        assert_eq!(generations(&env), ["1", "2", "3"]);
        assert!(ownership(&env, "3").is_empty());
        sync(&env);
        assert_eq!(files(&env), expected);
        assert_eq!(generations(&env), ["1", "2", "3"]);

        env.run_isolated(&["--yes", "rollback", "1"])
            .assert()
            .success();
        let mut restored = expected;
        restored.insert("original".into(), FIXTURE.into());
        assert_eq!(files(&env), restored);
        assert_eq!(ownership(&env, "4"), ownership(&env, "1"));
    }
}

#[test]
fn retry_distinguishes_a_prepared_file_from_a_published_one() {
    for (point, published) in [("before-file-rename", false), ("after-file-rename", true)] {
        let env = fixture();
        manifest(&env, &["created"]);
        interrupt(&env, point);
        let target = env.path().join("sample/created");
        assert_eq!(target.exists(), published);
        if !published {
            // The operator put the very same bytes there after the crash.
            fs::write(&target, FIXTURE).unwrap();
        }
        manifest(&env, &[]);
        sync(&env);
        let mut expected = BTreeMap::from([("adopted".into(), PREEXISTING.into())]);
        if !published {
            expected.insert("created".into(), FIXTURE.into());
        }
        assert_eq!(files(&env), expected);
        assert_eq!(
            generations(&env),
            if published { vec!["1", "2"] } else { vec!["1"] }
        );
        sync(&env);
        assert_eq!(files(&env), expected);
        assert_eq!(
            generations(&env),
            if published { vec!["1", "2"] } else { vec!["1"] }
        );
    }
}

#[cfg(unix)]
#[test]
fn interrupted_private_file_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn assert_private_tree(path: &Path) {
        let permissions = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        if path.is_dir() {
            assert_eq!(permissions, 0o700, "{}", path.display());
            for child in fs::read_dir(path).unwrap() {
                assert_private_tree(&child.unwrap().path());
            }
        } else {
            assert_eq!(permissions, 0o600, "{}", path.display());
        }
    }

    let env = fixture();
    manifest(&env, &["created"]);
    let manifest = env.config_dir().join("muster.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("private = true\n");
    fs::write(manifest, text).unwrap();

    interrupt(&env, "before-file-rename");
    let (temporary, contents) = files(&env)
        .into_iter()
        .find(|(name, _)| name != "adopted")
        .unwrap();
    assert_eq!(contents, FIXTURE);
    assert_private_tree(&env.path().join("sample").join(temporary));
    assert_private_tree(&env.path().join(".local/state/muster/generations"));

    sync(&env);
    assert_eq!(generations(&env), ["1"]);
    assert_eq!(
        files(&env).get("created").map(String::as_str),
        Some(FIXTURE)
    );
    assert_private_tree(&env.path().join("sample/created"));
    assert_private_tree(&env.path().join(".local/state/muster/generations"));
}

#[test]
fn interrupted_withdrawal_forgets_removed_file_and_rollback_restores_it() {
    let env = fixture();
    let target = env.path().join("sample/created");
    let recreated = env.path().join("sample/recreated");
    manifest(&env, &["created", "recreated"]);
    sync(&env);
    assert_eq!(fs::read_to_string(&target).unwrap(), FIXTURE);

    manifest(&env, &[]);
    interrupt(&env, "before-commit");
    assert!(!target.exists());
    assert!(!recreated.exists());
    assert!(!generations(&env).contains(&"2".to_string()));

    fs::write(&recreated, FIXTURE).unwrap();
    sync(&env);
    assert_eq!(generations(&env), ["1", "2"]);
    assert!(ownership(&env, "2").is_empty());
    assert!(!target.exists());
    assert_eq!(fs::read_to_string(recreated).unwrap(), FIXTURE);

    env.run_isolated(&["--yes", "rollback", "1"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&target).unwrap(), FIXTURE);
}

#[test]
fn other_local_apply_commands_recover_ownership_before_sync() {
    for (args, status) in [
        (&["--yes", "agents", "apply"][..], 0),
        // Doctor reports the missing identity on this public fixture.
        (&["--yes", "doctor", "--fix", "--offline"][..], 1),
    ] {
        let env = fixture();
        manifest(&env, &["created"]);
        interrupt(&env, "before-commit");

        env.run_isolated(args).assert().code(status);
        assert_eq!(generations(&env), ["1"]);
        assert_eq!(ownership(&env, "1").get("created"), Some(&true));

        manifest(&env, &[]);
        sync(&env);
        assert!(!env.path().join("sample/created").exists());
        assert_eq!(generations(&env), ["1", "2"]);
    }
}

#[test]
fn project_sync_discards_its_interrupted_write_and_retries() {
    let env = fixture();
    manifest(&env, &[]);
    let project = env.path().join("project");
    let layer = project.join(".muster");
    fs::create_dir_all(&layer).unwrap();
    fs::write(
        layer.join("muster.toml"),
        "version = 1\n[agents]\nenabled = ['claude']\n[mcp.example]\ncommand = 'example'\n",
    )
    .unwrap();
    let args = ["--yes", "sync", "--project", project.to_str().unwrap()];
    env.run_isolated(&args)
        .env("MUSTER_TEST_SYNC_CRASH", "before-file-rename")
        .assert()
        .code(86);
    let destination = project.join(".mcp.json");
    assert!(!destination.exists());
    let staged: Vec<_> = fs::read_dir(project.join(".claude"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(staged.len(), 1);

    env.run_isolated(&args).assert().success();
    assert!(!staged[0].exists());
    assert_eq!(generations(&env), ["1"]);
    let config: Value = serde_json::from_slice(&fs::read(destination).unwrap()).unwrap();
    assert_eq!(config["mcpServers"]["example"]["command"], "example");
}

/// A benchmark or a restore can copy an entire state tree, including the
/// absolute destinations of the machine it was taken from.
fn copy_generations(from: &MusterEnv, to: &MusterEnv) {
    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let dest = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &dest);
            } else {
                fs::copy(entry.path(), dest).unwrap();
            }
        }
    }
    let generations = ".local/state/muster/generations";
    copy_dir(&from.path().join(generations), &to.path().join(generations));
}

fn remove_roots(env: &MusterEnv, relative: &str) {
    let path = env
        .path()
        .join(".local/state/muster/generations")
        .join(relative);
    let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    data.as_object_mut().unwrap().remove("roots");
    fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
}

#[test]
fn copied_state_cannot_prune_or_roll_back_the_original_home() {
    let original = fixture();
    manifest(&original, &["created"]);
    sync(&original);
    remove_roots(&original, "1/generation.json");
    sync(&original); // Older generations are still usable in their own home.
    for command in [&["--yes", "sync"][..], &["--yes", "rollback", "1"]] {
        let sandbox = fixture();
        manifest(&sandbox, &["created"]);
        copy_generations(&original, &sandbox);
        if command.contains(&"rollback") {
            fs::write(original.path().join("sample/created"), EDITED).unwrap();
        }
        let before = files(&original);
        let result = sandbox.run_isolated(command).assert();
        assert_eq!(files(&original), before);
        result.failure().stderr(predicates::str::contains("HOME"));
        assert_eq!(generations(&sandbox), ["1"]);
    }
}

#[test]
fn copied_state_cannot_cancel_a_prepared_file_in_the_original_home() {
    let original = fixture();
    manifest(&original, &["created"]);
    interrupt(&original, "before-file-rename");
    remove_roots(&original, "1.applying/approvals.json");
    let before = files(&original);
    let sandbox = fixture();
    manifest(&sandbox, &[]);
    copy_generations(&original, &sandbox);
    let result = sandbox.run_isolated(&["--yes", "sync"]).assert();
    assert_eq!(files(&original), before);
    result.failure().stderr(predicates::str::contains("HOME"));
    assert_eq!(generations(&sandbox), ["1.applying"]);
    sync(&original);
    assert_eq!(generations(&original), ["1"]);
}

#[test]
fn copied_state_protects_projects_outside_both_homes() {
    let original = fixture();
    manifest(&original, &[]);
    let project = tempfile::tempdir().unwrap();
    let layer = project.path().join(".muster");
    fs::create_dir(&layer).unwrap();
    fs::write(
        layer.join("muster.toml"),
        "version = 1\n[agents]\nenabled = ['claude']\n[mcp.example]\ncommand = 'example'\n",
    )
    .unwrap();
    let args = [
        "--yes",
        "sync",
        "--project",
        project.path().to_str().unwrap(),
    ];
    original.run_isolated(&args).assert().success();
    original.run_isolated(&args).assert().success();
    let sandbox = fixture();
    manifest(&sandbox, &[]);
    copy_generations(&original, &sandbox);
    let path = project.path().join(".mcp.json");
    fs::write(&path, EDITED).unwrap();
    sandbox
        .run_isolated(&["--yes", "rollback", "1"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("HOME"));
    assert_eq!(fs::read_to_string(path).unwrap(), EDITED);
}

#[test]
fn external_xdg_config_remains_valid_but_cannot_be_pruned_from_another_home() {
    let original = fixture();
    let xdg = tempfile::tempdir().unwrap();
    let config = original.config_dir();
    fs::write(config.join("muster.toml"), "version = 1\n[agents]\nenabled = ['opencode']\n[agents.instructions]\nsource = 'source.txt'\n").unwrap();
    let run = || {
        original
            .run_isolated(&["--config", config.to_str().unwrap(), "--yes", "sync"])
            .env("XDG_CONFIG_HOME", xdg.path())
            .assert()
            .success();
    };
    run();
    remove_roots(&original, "1/generation.json");
    run();
    let path = xdg.path().join("opencode/AGENTS.md");
    let before = fs::read_to_string(&path).unwrap();
    let sandbox = fixture();
    manifest(&sandbox, &[]);
    copy_generations(&original, &sandbox);
    sandbox
        .run_isolated(&["--yes", "sync"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("HOME"));
    assert_eq!(fs::read_to_string(path).unwrap(), before);
}

/// Enough files for two flush batches (`src/engine/batch.rs`).
const MANY: usize = 150;
const BATCH: usize = 128;

fn many() -> Vec<String> {
    (0..MANY).map(|i| format!("f{i:03}")).collect()
}

fn manifest_many(env: &MusterEnv) {
    let names = many();
    manifest(env, &names.iter().map(String::as_str).collect::<Vec<_>>());
}

/// `(event, file name)` for every flush and rename of a successful sync.
fn trace(env: &MusterEnv) -> Vec<(String, String)> {
    let log = env.path().join("trace.log");
    env.run_isolated(&["--yes", "sync"])
        .env("MUSTER_TEST_SYNC_TRACE", &log)
        .assert()
        .success();
    fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| {
            let (event, path) = line.split_once(' ').unwrap();
            let name = path.rsplit('/').next().unwrap();
            (event.to_string(), name.to_string())
        })
        .collect()
}

#[test]
fn many_files_are_flushed_together_and_each_before_its_own_rename() {
    let env = fixture();
    manifest_many(&env);
    let events = trace(&env);

    let mut flushed = std::collections::BTreeSet::new();
    let mut renamed = Vec::new();
    for (event, name) in &events {
        if event == "flush" {
            assert!(flushed.insert(name.clone()), "{name} flushed twice");
        } else {
            assert!(flushed.contains(name), "{name} renamed before its flush");
            renamed.push(name.clone());
        }
    }
    assert_eq!(renamed, many(), "renames keep the plan order");
    assert_eq!(flushed.len(), MANY);

    // Whole batches reach the disk between renames, not one file at a time.
    let batches: Vec<usize> = events
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|run| run[0].0 == "flush")
        .map(<[_]>::len)
        .collect();
    assert_eq!(batches, [BATCH, MANY - BATCH]);
    assert_eq!(files(&env).len(), MANY + 1);
    assert_eq!(ownership(&env, "1").len(), MANY);
}

#[test]
fn a_few_files_are_still_written_one_at_a_time() {
    let env = fixture();
    manifest(&env, &["a", "b", "c"]);
    let expected: Vec<(String, String)> = ["a", "b", "c"]
        .iter()
        .flat_map(|name| ["flush", "rename"].map(|event| (event.into(), name.to_string())))
        .collect();
    assert_eq!(trace(&env), expected);
}

#[test]
fn a_crash_inside_a_batch_keeps_only_the_published_files() {
    let control = fixture();
    manifest_many(&control);
    sync(&control);
    for (point, published) in [
        ("before-batch-flush", 0),
        ("after-batch-flush", 0),
        ("before-file-rename#20", 19),
        ("after-file-rename#20", 20),
        ("before-batch-flush#2", BATCH),
        ("after-file-rename#140", 140),
    ] {
        let visible = |env: &MusterEnv| -> Vec<String> {
            files(env)
                .into_keys()
                .filter(|name| name != "adopted" && !name.starts_with(".muster-tmp-"))
                .collect()
        };
        // Retrying ends like a sync that was never interrupted.
        let retried = fixture();
        manifest_many(&retried);
        interrupt(&retried, point);
        assert_eq!(visible(&retried), many()[..published], "{point}");
        sync(&retried);
        assert_eq!(files(&retried), files(&control), "{point}");
        let last = generations(&retried).pop().unwrap();
        assert_eq!(ownership(&retried, &last), ownership(&control, "1"));

        // Withdrawing removes what was published and nothing else.
        let withdrawn = fixture();
        manifest_many(&withdrawn);
        interrupt(&withdrawn, point);
        let foreign = withdrawn.path().join("sample").join(&many()[MANY - 1]);
        fs::write(&foreign, FIXTURE).unwrap();
        manifest(&withdrawn, &[]);
        sync(&withdrawn);
        assert_eq!(
            files(&withdrawn),
            BTreeMap::from([
                ("adopted".into(), PREEXISTING.into()),
                (many()[MANY - 1].clone(), FIXTURE.into()),
            ]),
            "{point}"
        );
    }
}

#[test]
fn a_failed_flush_inside_a_batch_affects_only_its_agent() {
    let env = fixture();
    let subagents = env.config_dir().join("subagents");
    fs::create_dir(&subagents).unwrap();
    let names: Vec<String> = (0..40).map(|i| format!("s{i:02}")).collect();
    for name in &names {
        fs::write(
            subagents.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: Example {name}\n---\nBody.\n"),
        )
        .unwrap();
    }
    fs::write(
        env.config_dir().join("muster.toml"),
        "version = 1\n[agents]\nenabled = ['claude', 'codex']\n[agents.subagents]\nsource = 'subagents'\n",
    )
    .unwrap();
    // Backed up when they are replaced: one before the failure, one after.
    let claude = env.path().join(".claude/agents");
    fs::create_dir_all(&claude).unwrap();
    for name in ["s03", "s20"] {
        fs::write(claude.join(format!("{name}.md")), PREEXISTING).unwrap();
    }

    let output = env
        .run_isolated(&["--yes", "sync", "--format", "json"])
        .env("MUSTER_TEST_SYNC_FLUSH_FAIL", ".claude/agents/s05.md")
        .output()
        .unwrap();
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    let failures: Vec<&Value> = envelope["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "adapter_failed")
        .collect();
    assert_eq!(failures.len(), 1, "{envelope}");
    assert_eq!(failures[0]["path"], "claude");
    let message = failures[0]["message"].as_str().unwrap();
    assert!(message.contains("injected flush failure"), "{message}");

    let listed = |dir: &str| -> Vec<String> {
        let mut found: Vec<_> = fs::read_dir(env.path().join(dir))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        found.sort();
        found
    };
    // Claude stops at the failed file, with no temporaries left; Codex is done.
    assert_eq!(
        listed(".claude/agents"),
        ["s00.md", "s01.md", "s02.md", "s03.md", "s04.md", "s20.md"]
    );
    assert_eq!(
        fs::read_to_string(claude.join("s20.md")).unwrap(),
        PREEXISTING
    );
    assert_eq!(listed(".codex/agents").len(), names.len());
    let generation: Value = serde_json::from_slice(
        &fs::read(
            env.path()
                .join(".local/state/muster/generations/1/generation.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let backups = generation["backups"].as_array().unwrap();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert!(backups[0]["path"].as_str().unwrap().ends_with("s03.md"));

    sync(&env);
    assert_eq!(listed(".claude/agents").len(), names.len());
}

#[test]
fn recovering_a_batch_leaves_no_empty_directories() {
    let env = fixture();
    let names: Vec<String> = (0..40).map(|i| format!("new{}/d{i:02}/f", i % 4)).collect();
    manifest(&env, &names.iter().map(String::as_str).collect::<Vec<_>>());
    interrupt(&env, "after-file-rename#5");
    let entries = || fs::read_dir(env.path().join("sample")).unwrap().count();
    assert_eq!(
        entries(),
        5,
        "every directory exists while the batch is open"
    );

    manifest(
        &env,
        &names[..1].iter().map(String::as_str).collect::<Vec<_>>(),
    );
    sync(&env);
    assert_eq!(entries(), 2, "only `adopted` and `new0` are left");
    let kept: Vec<_> = fs::read_dir(env.path().join("sample/new0"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(kept, ["d00"]);
}
