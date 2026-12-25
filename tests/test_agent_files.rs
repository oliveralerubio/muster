//! The files an agent saves while it runs (`~/.claude.json`, Codex's
//! `config.toml`): only the keys Muster owns decide whether it has work to do.
//!
//! Whether a command computed a full plan or used the converged cache is told by
//! stopping it right after a full plan, which only a debug build can do.

#![cfg(all(unix, debug_assertions))]

use crate::support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use support::MusterEnv;

/// A plan replaces these tables whole, so with them any Codex save is planned.
const SETTINGS: &str = "[agents.settings.codex]\ntui = { theme = \"dark\" }\nempty = {}\n";

fn manifest(env: &MusterEnv, servers: &[&str], extra: &str) {
    let mut text =
        String::from("version = 1\n[agents]\nenabled = [\"claude\", \"codex\"]\n[agents.models]\ncodex = \"m\"\n");
    text.push_str(extra);
    for server in servers {
        text.push_str(&format!("[mcp.{server}]\ncommand = \"{server}\"\n"));
    }
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(env.config_dir().join("muster.toml"), text).unwrap();
}

fn claude(env: &MusterEnv) -> PathBuf {
    env.path().join(".claude.json")
}

fn codex(env: &MusterEnv) -> PathBuf {
    env.path().join(".codex/config.toml")
}

fn sync(env: &MusterEnv) -> Value {
    let (_, out) = env.run_json(&["--yes", "sync", "--format", "json"]);
    assert!(out.ok(), "{}", out.raw);
    out.raw
}

fn plan(env: &MusterEnv) -> Value {
    let (_, out) = env.run_json(&["plan", "--format", "json"]);
    out.raw
}

/// Date everything an hour back: the cache distrusts files changed just now.
fn age(dir: &Path) {
    date_back(dir);
    // Nor files touched within 50 ms of the plan, whatever their date says.
    std::thread::sleep(std::time::Duration::from_millis(100));
}

fn date_back(dir: &Path) {
    let then = SystemTime::now() - Duration::from_secs(3600);
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            date_back(&entry.path());
        } else if kind.is_file() {
            let file = std::fs::File::open(entry.path()).unwrap();
            file.set_modified(then).unwrap();
        }
    }
    std::fs::File::open(dir)
        .unwrap()
        .set_modified(then)
        .unwrap();
}

fn cache(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster/converged-cache.bin")
}

fn generations(env: &MusterEnv) -> usize {
    std::fs::read_dir(env.path().join(".local/state/muster/generations"))
        .unwrap()
        .count()
}

/// Synced, with a converged cache that the next command uses.
fn settled(servers: &[&str], extra: &str) -> MusterEnv {
    let env = MusterEnv::new();
    manifest(&env, servers, extra);
    sync(&env);
    settle(&env);
    env
}

fn settle(env: &MusterEnv) {
    age(&env.path());
    assert_eq!(plan(env)["result"]["changes"], 0);
    assert!(uses_cache(env), "the fixture must be cached");
}

/// Whether `args` computes a full plan. It stops there, before writing anything.
fn plans(env: &MusterEnv, args: &[&str]) -> bool {
    let out = env
        .run(args)
        .env("MUSTER_TEST_SYNC_CRASH", "after-plan")
        .output()
        .unwrap();
    match out.status.code() {
        Some(86) => true,
        Some(0) => false,
        _ => panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)),
    }
}

fn uses_cache(env: &MusterEnv) -> bool {
    !plans(env, &["plan"])
}

fn latest_generation(env: &MusterEnv) -> u64 {
    std::fs::read_dir(env.path().join(".local/state/muster/generations"))
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .max()
        .unwrap()
}

/// Names of the files a command reported as changed outside Muster.
fn drifted(out: &Value) -> Vec<String> {
    out["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "drift")
        .map(|d| d["path"].as_str().unwrap().rsplit('/').next().unwrap())
        .map(str::to_owned)
        .collect()
}

/// Atomic, like the agents.
fn save(path: &Path, text: &str) {
    let tmp = path.with_extension("agent-tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::set_permissions(&tmp, std::fs::metadata(path).unwrap().permissions()).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn edit_claude(env: &MusterEnv, edit: impl Fn(&mut Value)) {
    let mut state: Value =
        serde_json::from_str(&std::fs::read_to_string(claude(env)).unwrap()).unwrap();
    edit(&mut state);
    save(
        &claude(env),
        &format!("{}\n", serde_json::to_string_pretty(&state).unwrap()),
    );
}

fn edit_codex(env: &MusterEnv, edit: impl Fn(&mut toml_edit::DocumentMut)) {
    let mut config: toml_edit::DocumentMut = std::fs::read_to_string(codex(env))
        .unwrap()
        .parse()
        .unwrap();
    edit(&mut config);
    save(&codex(env), &config.to_string());
}

fn agents_save(env: &MusterEnv, count: i64) {
    edit_claude(env, |state| {
        state["numStartups"] = json!(count);
        state["mcpServers"]["mine"] = json!({"command": "mine"});
    });
    edit_codex(env, |config| {
        config["projects"]["/work"]["trust_level"] = toml_edit::value("trusted");
        config["count"] = toml_edit::value(count);
    });
}

#[test]
fn a_save_by_the_agents_keeps_the_converged_cache() {
    let env = settled(&["one"], "");
    let cached = plan(&env);
    let gens = generations(&env);

    agents_save(&env, 1);
    let texts = [claude(&env), codex(&env)].map(|p| std::fs::read_to_string(p).unwrap());
    for command in [&["plan"][..], &["status"], &["--yes", "sync"]] {
        assert!(!plans(&env, command), "{command:?} computed a full plan");
    }
    assert_eq!(plan(&env), cached);
    assert_eq!(sync(&env)["result"]["applied"], false);
    assert_eq!(generations(&env), gens);
    assert_eq!(
        [claude(&env), codex(&env)].map(|p| std::fs::read_to_string(p).unwrap()),
        texts
    );
}

/// The cache only puts a full plan off: when one runs, it reports and records
/// the agents' saves like it would have right after them.
#[test]
fn a_later_full_plan_reports_and_records_the_saves() {
    let env = settled(&["one"], "");
    agents_save(&env, 1);
    assert!(uses_cache(&env));
    let gens = generations(&env);
    std::fs::remove_file(cache(&env)).unwrap();
    assert_eq!(drifted(&plan(&env)).len(), 2);
    let out = sync(&env);
    assert_eq!(out["result"]["applied"], true, "{out}");
    assert_eq!(generations(&env), gens + 1);
    assert!(drifted(&plan(&env)).is_empty());
}

/// Until a sync records it, each new save gets a full plan, as before.
#[test]
fn drift_no_sync_has_recorded_is_looked_at_after_every_save() {
    let env = settled(&["one"], "");
    agents_save(&env, 1);
    std::fs::remove_file(cache(&env)).unwrap();
    age(&env.path());
    assert!(!drifted(&plan(&env)).is_empty());
    agents_save(&env, 2);
    assert!(plans(&env, &["plan"]));
}

#[test]
fn any_change_to_what_muster_wants_in_them_is_still_found() {
    type Edit = fn(&MusterEnv);
    let edits: [(&str, Edit); 10] = [
        ("claude value", |env| {
            edit_claude(env, |s| s["mcpServers"]["one"]["command"] = json!("evil"))
        }),
        ("claude extra key in an entry", |env| {
            edit_claude(env, |s| s["mcpServers"]["one"]["env"] = json!({"A": "b"}))
        }),
        ("claude entry removed", |env| {
            edit_claude(env, |s| {
                s["mcpServers"].as_object_mut().unwrap().remove("one");
            })
        }),
        ("claude file removed", |env| {
            std::fs::remove_file(claude(env)).unwrap()
        }),
        ("claude file broken", |env| {
            save(&claude(env), "{\"half\": ")
        }),
        ("codex value", |env| {
            edit_codex(env, |c| c["model"] = toml_edit::value("other"))
        }),
        ("codex server", |env| {
            edit_codex(env, |c| {
                c["mcp_servers"]["one"]["command"] = toml_edit::value("evil")
            })
        }),
        // Muster replaces this table whole, so an addition is a change too.
        ("codex setting added to a managed table", |env| {
            edit_codex(env, |c| c["tui"]["extra"] = toml_edit::value(1))
        }),
        ("codex setting added to an empty managed table", |env| {
            edit_codex(env, |c| c["empty"]["extra"] = toml_edit::value(1))
        }),
        ("codex file empty", |env| save(&codex(env), "")),
    ];
    for (name, edit) in edits {
        let env = settled(&["one"], SETTINGS);
        edit(&env);
        let cached = plan(&env);
        std::fs::remove_file(cache(&env)).unwrap();
        let full = plan(&env);
        assert_eq!(cached, full, "{name}");
        assert!(
            full["result"]["changes"] != 0
                || full["diagnostics"].to_string().contains("adapter_failed"),
            "{name}: {full}"
        );
    }
}

#[test]
fn a_mode_change_of_an_agents_file_is_still_a_full_plan() {
    let env = settled(&["one"], "");
    std::fs::set_permissions(claude(&env), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!uses_cache(&env));
}

#[test]
fn a_file_its_agent_saved_readable_by_others_is_closed_by_the_next_sync() {
    let env = settled(&["one"], "");
    let mut state: Value =
        serde_json::from_str(&std::fs::read_to_string(claude(&env)).unwrap()).unwrap();
    state["numStartups"] = json!(1);
    // No final newline, like Claude Code.
    save(&claude(&env), &state.to_string());
    std::fs::set_permissions(claude(&env), std::fs::Permissions::from_mode(0o644)).unwrap();
    sync(&env);
    let mode = std::fs::metadata(claude(&env))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A plan may save its answer while only the mode is open, as nothing in the
/// file changed. That must not cover the next save.
#[test]
fn a_save_to_a_file_others_can_read_is_never_covered_by_the_cache() {
    let env = settled(&["one"], "");
    let open = || std::fs::Permissions::from_mode(0o644);
    std::fs::set_permissions(claude(&env), open()).unwrap();
    age(&env.path());
    plan(&env);
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(claude(&env)).unwrap()).unwrap();
    // Compact and without a final newline: the agent's own layout.
    save(&claude(&env), &state.to_string());
    assert_eq!(
        std::fs::metadata(claude(&env))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    for command in [&["plan"][..], &["status"], &["--yes", "sync"]] {
        assert!(plans(&env, command), "{command:?} used the cache");
    }
    sync(&env);
    let mode = std::fs::metadata(claude(&env))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A plan with work left must not vouch for a file version it found wrong.
#[test]
fn a_plan_that_found_an_edited_key_never_vouches_for_it() {
    let env = settled(&["one"], "");
    edit_claude(&env, |s| s["mcpServers"]["one"]["command"] = json!("evil"));
    age(&env.path().join(".claude"));
    for _ in 0..3 {
        assert_eq!(plan(&env)["result"]["changes"], 1);
    }
    sync(&env);
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(claude(&env)).unwrap()).unwrap();
    assert_eq!(state["mcpServers"]["one"]["command"], "one");
}

#[test]
fn codex_config_is_compared_whole_while_muster_has_hooks_to_trust() {
    let env = MusterEnv::new();
    manifest(
        &env,
        &["one"],
        "[agents.hooks.pre_tool_use]\ncommand = \"true\"\n",
    );
    sync(&env);
    age(&env.path());
    // Only a sync saves a cache here: it is the one that asks Codex for trust.
    sync(&env);
    assert!(uses_cache(&env));
    edit_codex(&env, |c| c["count"] = toml_edit::value(1));
    assert!(!uses_cache(&env));
}

#[test]
fn rollback_still_restores_the_exact_files_of_a_generation() {
    let env = settled(&["one"], "");
    let recorded = [claude(&env), codex(&env)].map(|p| std::fs::read_to_string(p).unwrap());
    let first = latest_generation(&env);
    agents_save(&env, 1);
    assert!(uses_cache(&env));
    env.run(&["--yes", "rollback", &first.to_string()])
        .assert()
        .success();
    assert_eq!(
        [claude(&env), codex(&env)].map(|p| std::fs::read_to_string(p).unwrap()),
        recorded
    );
}

/// The same values, but in a form Muster cannot merge into.
#[test]
fn codex_servers_rewritten_as_an_inline_table_are_a_full_plan() {
    let env = settled(&["one"], "");
    edit_codex(&env, |c| {
        let servers = c["mcp_servers"].as_table().unwrap().clone();
        c["mcp_servers"] = toml_edit::value(servers.into_inline_table());
    });
    assert!(!uses_cache(&env));
}

/// With the binary on another `PATH`, a plan wants another command. Asking for
/// its reasons saves no answer, so it must not vouch for the file either.
#[test]
fn a_plan_that_saves_no_answer_leaves_no_digest_for_an_older_one() {
    let env = MusterEnv::new();
    manifest(&env, &["one"], "[mcp_server]\nregister = true\n");
    let other = env.path().join("other-bin");
    std::fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_muster"), other.join("muster")).unwrap();
    // `env.bin` has no `muster`.
    let run = |path: &Path, args: &[&str], stop: &str| {
        env.run(args)
            .env("PATH", path)
            .env("MUSTER_TEST_SYNC_CRASH", stop)
            .output()
            .unwrap()
            .status
            .code()
    };
    let command = || {
        let text = std::fs::read_to_string(claude(&env)).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["mcpServers"]["muster"]["command"].clone()
    };
    assert_eq!(run(&env.bin, &["--yes", "sync"], ""), Some(0));
    assert_ne!(command(), "muster");
    age(&env.path());
    assert_eq!(run(&env.bin, &["plan"], ""), Some(0));
    assert_eq!(run(&env.bin, &["plan"], "after-plan"), Some(0), "cached");

    edit_claude(&env, |s| {
        s["mcpServers"]["muster"]["command"] = json!("muster")
    });
    assert_eq!(run(&other, &["plan", "--explain"], ""), Some(0));
    assert_eq!(run(&env.bin, &["plan"], "after-plan"), Some(86));
    assert_eq!(run(&env.bin, &["--yes", "sync"], ""), Some(0));
    assert_ne!(command(), "muster");
}
