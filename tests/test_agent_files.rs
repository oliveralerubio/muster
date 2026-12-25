//! The files an agent saves while it runs (`~/.claude.json`, Codex's
//! `config.toml`): only the keys Muster owns decide whether it has work to do.
//!
//! Whether a command used the converged cache is read from the cache file: a
//! full plan that finds nothing to do always replaces it.

#![cfg(unix)]

use crate::support;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use support::MusterEnv;

const SETTINGS: &str = "[agents.settings.codex]\ntui = { theme = \"dark\" }\n";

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
    let then = SystemTime::now() - Duration::from_secs(3600);
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            age(&entry.path());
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

fn cache_version(env: &MusterEnv) -> Option<u64> {
    std::fs::metadata(cache(env)).ok().map(|meta| meta.ino())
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

fn uses_cache(env: &MusterEnv) -> bool {
    let before = cache_version(env);
    assert!(before.is_some());
    let out = plan(env);
    out["result"]["changes"] == 0 && cache_version(env) == before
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
    let env = settled(&["one"], SETTINGS);
    let cached = plan(&env);
    let (before, gens) = (cache_version(&env), generations(&env));

    agents_save(&env, 1);
    let texts = [claude(&env), codex(&env)].map(|p| std::fs::read_to_string(p).unwrap());
    assert_eq!(plan(&env), cached);
    assert!(sync(&env)["result"]["applied"] == false);
    env.run(&["status"]).assert().success();
    assert_eq!(cache_version(&env), before, "a full plan ran");
    assert_eq!(generations(&env), gens);
    assert_eq!(
        [claude(&env), codex(&env)].map(|p| std::fs::read_to_string(p).unwrap()),
        texts
    );

    // The cached answer is the one a full plan gives, without a drift warning.
    std::fs::remove_file(cache(&env)).unwrap();
    assert_eq!(plan(&env), cached);
}

#[test]
fn a_full_sync_after_a_save_by_the_agents_records_nothing_new() {
    let env = settled(&["one"], "");
    let gens = generations(&env);
    agents_save(&env, 1);
    std::fs::remove_file(cache(&env)).unwrap();
    let out = sync(&env);
    assert_eq!(out["result"]["applied"], false, "{out}");
    assert!(!out["diagnostics"].to_string().contains("drift"), "{out}");
    assert_eq!(generations(&env), gens);
}

#[test]
fn any_change_to_what_muster_wants_in_them_is_still_found() {
    type Edit = fn(&MusterEnv);
    let edits: [(&str, Edit); 9] = [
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
    let before = cache_version(&env);
    edit_codex(&env, |c| c["count"] = toml_edit::value(1));
    sync(&env);
    assert_ne!(cache_version(&env), before);
}

#[test]
fn rollback_restores_musters_keys_and_never_an_old_copy_of_the_rest() {
    let env = settled(&["one"], SETTINGS);
    let first = std::fs::read_dir(env.path().join(".local/state/muster/generations"))
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u64>().ok())
        .max()
        .unwrap();
    agents_save(&env, 1);
    sync(&env);
    manifest(&env, &["one", "two"], "");
    edit_claude(&env, |s| s["projects"] = json!({"/work": 1}));
    sync(&env);
    agents_save(&env, 2);

    env.run(&["--yes", "rollback", &first.to_string()])
        .assert()
        .success();
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(claude(&env)).unwrap()).unwrap();
    assert_eq!(state["numStartups"], 2);
    assert_eq!(state["projects"], json!({"/work": 1}));
    assert_eq!(state["mcpServers"]["mine"]["command"], "mine");
    assert_eq!(state["mcpServers"]["one"]["command"], "one");
    assert!(state["mcpServers"].get("two").is_none(), "{state}");
    let config: toml::Table = std::fs::read_to_string(codex(&env))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(config["count"].as_integer(), Some(2));
    assert_eq!(
        config["projects"]["/work"]["trust_level"].as_str(),
        Some("trusted")
    );
    assert!(config["mcp_servers"].get("two").is_none(), "{config}");

    // The new generation records what is on disk now.
    manifest(&env, &["one"], SETTINGS);
    let out = plan(&env);
    assert_eq!(out["result"]["changes"], 0, "{out}");
    assert!(!out["diagnostics"].to_string().contains("drift"), "{out}");
}
