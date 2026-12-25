//! Files Muster shares with an agent (`~/.claude.json`, Codex's `config.toml`):
//! Muster owns a few keys, and the agent saves the file whenever it likes.

#![cfg(unix)]

use crate::support;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use support::MusterEnv;

fn manifest(env: &MusterEnv, agents: &str, servers: &[&str]) {
    let mut text = format!("version = 1\n[agents]\nenabled = [{agents}]\n");
    for server in servers {
        text.push_str(&format!("[mcp.{server}]\ncommand = \"{server}\"\n"));
    }
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(env.config_dir().join("muster.toml"), text).unwrap();
}

fn sync(env: &MusterEnv) {
    env.run_isolated(&["--yes", "sync"]).assert().success();
}

/// Atomic, like the agents: a new private file renamed over the old one.
fn save(path: &Path, text: &str) {
    save_with_mode(path, text, 0o600);
}

fn save_with_mode(path: &Path, text: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension("agent-tmp");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&tmp, text).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

/// Claude Code's own way of writing its state: no final newline.
fn claude_saves(env: &MusterEnv, key: &str, value: Value) -> (PathBuf, String) {
    let path = env.path().join(".claude.json");
    let mut state = read_json(&path);
    state[key] = value;
    let text = serde_json::to_string_pretty(&state).unwrap();
    save(&path, &text);
    (path, text)
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .map(|text| serde_json::from_str(&text).unwrap())
        .unwrap_or_else(|_| json!({}))
}

fn inode(path: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap())
}

#[test]
fn a_sync_with_nothing_to_change_never_rewrites_an_agents_file() {
    let env = MusterEnv::new();
    manifest(
        &env,
        r#""claude", "codex", "opencode", "pi", "antigravity", "cursor", "copilot", "hermes""#,
        &["one", "two"],
    );
    sync(&env);
    let home = env.path();
    let shared: Vec<PathBuf> = [
        ".claude.json",
        ".claude/settings.json",
        ".codex/config.toml",
        ".config/opencode/opencode.json",
        ".cursor/mcp.json",
        ".copilot/mcp-config.json",
        ".pi/agent/mcp.json",
        ".hermes/config.yaml",
    ]
    .iter()
    .map(|path| home.join(path))
    .collect();
    let mut saved = Vec::new();
    for path in &shared {
        let text = std::fs::read_to_string(path).unwrap();
        // The agent's own layout: no final newline, and compact JSON or CRLF.
        let text = match path.extension().unwrap().to_str().unwrap() {
            "json" => {
                let mut value: Value = serde_json::from_str(&text).unwrap();
                value["agentState"] = json!({"count": 1.0, "name": "é"});
                value.to_string()
            }
            "toml" => format!("# mine\r\nagent_state = 1\r\n{}", text.trim_end()),
            _ => format!("agent_state: 1\n{}", text.trim_end()),
        };
        save(path, &text);
        saved.push((path, inode(path), text));
    }

    sync(&env);
    for (path, inode_before, text) in saved {
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            text,
            "{}",
            path.display()
        );
        assert_eq!(inode(path), inode_before, "{} replaced", path.display());
    }
}

/// These files can hold credentials. A save that opens one to other users is
/// undone every time, also when it brings back the very same text.
#[test]
fn a_file_saved_readable_by_others_is_closed_by_every_sync() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let env = MusterEnv::new();
    manifest(&env, r#""claude", "codex""#, &["one"]);
    sync(&env);
    let claude = env.path().join(".claude.json");
    let codex = env.path().join(".codex/config.toml");
    let compact = read_json(&claude).to_string();
    let commented = format!("# mine\r\n{}", std::fs::read_to_string(&codex).unwrap());
    for round in 0..3 {
        save_with_mode(&claude, &compact, 0o644);
        save_with_mode(&codex, &commented, 0o640);
        // A plan in between must not vouch for the open file.
        env.run_isolated(&["plan"]).assert().success();
        sync(&env);
        assert_eq!(mode(&claude), 0o600, "round {round}");
        assert_eq!(mode(&codex), 0o600, "round {round}");
        assert_eq!(read_json(&claude)["mcpServers"]["one"]["command"], "one");
    }
}

/// A symlink is replaced by a file of its own, as it always was.
#[test]
fn a_symlinked_file_is_not_left_in_place() {
    let env = MusterEnv::new();
    manifest(&env, r#""claude""#, &["one"]);
    sync(&env);
    let path = env.path().join(".claude.json");
    let dotfile = env.path().join("dotfile.json");
    let compact = read_json(&path).to_string();
    save(&dotfile, &compact);
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&dotfile, &path).unwrap();
    sync(&env);
    assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
    assert_eq!(std::fs::read_to_string(&dotfile).unwrap(), compact);
}

/// The cache of converged runs distrusts files changed just now.
fn age(dir: &Path) {
    date_back(dir);
    // Nor files touched within 50 ms of the plan, whatever their date says.
    std::thread::sleep(std::time::Duration::from_millis(100));
}

fn date_back(dir: &Path) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            date_back(&entry.path());
        } else if kind.is_file() {
            let file = std::fs::File::open(entry.path()).unwrap();
            file.set_modified(then).unwrap();
        }
    }
    let dir = std::fs::File::open(dir).unwrap();
    dir.set_modified(then).unwrap();
}

#[test]
fn a_plan_never_leaves_its_drift_warning_behind_for_later_runs() {
    let env = MusterEnv::new();
    manifest(&env, r#""cursor""#, &["one"]);
    sync(&env);
    let path = env.path().join(".cursor/mcp.json");
    let mut state = read_json(&path);
    state["mine"] = json!(1);
    save(&path, &state.to_string());
    age(&env.path());
    let drift = |args: &[&str]| {
        let (_, out) = env.run_json(args);
        out.diagnostics().to_string().contains("\"drift\"")
    };
    assert!(drift(&["plan", "--format", "json"]));
    assert!(drift(&["--yes", "sync", "--format", "json"]));
    assert!(
        !drift(&["plan", "--format", "json"]),
        "the sync recorded it"
    );
}

#[test]
fn disabling_codex_keeps_the_bytes_of_a_config_without_muster_keys() {
    let env = MusterEnv::new();
    manifest(&env, r#""codex""#, &["one"]);
    let config = env.path().join(".codex/config.toml");
    save(&config, "model = \"m\"\n");
    sync(&env);
    let text = "model = \"m\"\r\n# mine";
    save(&config, text);
    manifest(&env, r#""claude""#, &["one"]);
    sync(&env);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
}

/// A sync whose plan is ready when the agent saves `text`.
#[cfg(debug_assertions)]
fn sync_while_agent_saves(env: &MusterEnv, path: &Path, text: &str) {
    let next = path.with_extension("agent-next");
    std::fs::write(&next, text).unwrap();
    env.run_isolated(&["--yes", "sync"])
        .env(
            "MUSTER_TEST_SYNC_SAVE",
            format!("after-plan:{}:{}", next.display(), path.display()),
        )
        .assert()
        .success();
    assert!(!next.exists(), "the agent saved during the sync");
}

#[cfg(debug_assertions)]
#[test]
fn a_save_made_while_a_sync_writes_claude_state_is_kept() {
    let env = MusterEnv::new();
    manifest(&env, r#""claude""#, &["one"]);
    sync(&env);
    let (path, text) = claude_saves(&env, "numStartups", json!(1));
    let mut later: Value = serde_json::from_str(&text).unwrap();
    later["numStartups"] = json!(2);
    later["projects"] = json!({"/work": {"history": ["hello"]}});
    // Not only its own settings: what Muster declares still comes from the plan.
    later["mcpServers"]["one"]["command"] = json!("agent");
    later["mcpServers"]["two"] = json!({"command": "agent", "env": {"A": "b"}});
    later["mcpServers"]["mine"] = json!({"command": "mine"});
    manifest(&env, r#""claude""#, &["one", "two"]);
    sync_while_agent_saves(&env, &path, &later.to_string());

    let mut state = read_json(&path);
    assert_eq!(
        state["mcpServers"].take(),
        json!({
            "one": {"command": "one"},
            "two": {"command": "two"},
            "mine": {"command": "mine"},
        })
    );
    assert_eq!(state["numStartups"], 2);
    assert_eq!(state["projects"], later["projects"]);

    // The record holds what was written: the next sync has nothing to do.
    let (_, next) = env.run_json(&["--yes", "sync", "--format", "json"]);
    assert_eq!(next.result()["changes"], 0, "{}", next.raw);
    assert_eq!(next.result()["applied"], false, "{}", next.raw);
    assert!(
        !next.diagnostics().to_string().contains("drift"),
        "{}",
        next.raw
    );
}

#[cfg(debug_assertions)]
#[test]
fn removing_the_last_server_keeps_one_the_agent_added_meanwhile() {
    let env = MusterEnv::new();
    manifest(&env, r#""claude""#, &["one"]);
    sync(&env);
    let path = env.path().join(".claude.json");
    let mut later = read_json(&path);
    later["mcpServers"]["mine"] = json!({"command": "mine"});
    manifest(&env, r#""claude""#, &[]);
    sync_while_agent_saves(&env, &path, &later.to_string());
    assert_eq!(
        read_json(&path)["mcpServers"],
        json!({"mine": {"command": "mine"}})
    );

    // Codex's file loses the whole table when nothing is left in it.
    let env = MusterEnv::new();
    manifest(&env, r#""codex""#, &["one"]);
    let path = env.path().join(".codex/config.toml");
    save(&path, "model = \"m\"\n");
    sync(&env);
    let later =
        std::fs::read_to_string(&path).unwrap() + "\n[mcp_servers.mine]\ncommand = \"mine\"\n";
    manifest(&env, r#""codex""#, &[]);
    sync_while_agent_saves(&env, &path, &later);
    let config: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    let servers = config["mcp_servers"].as_table().unwrap();
    assert_eq!(servers.keys().collect::<Vec<_>>(), ["mine"]);
}

#[cfg(debug_assertions)]
#[test]
fn a_save_made_while_a_sync_writes_codex_config_is_kept() {
    let env = MusterEnv::new();
    manifest(&env, r#""codex""#, &["one"]);
    sync(&env);
    let path = env.path().join(".codex/config.toml");
    let saved = format!(
        "# mine\n{}\n[projects.\"/work\"]\ntrust_level = \"trusted\"\n",
        std::fs::read_to_string(&path).unwrap()
    );
    manifest(&env, r#""codex""#, &["one", "two"]);
    sync_while_agent_saves(&env, &path, &saved);
    let config = std::fs::read_to_string(&path).unwrap();
    assert!(config.starts_with("# mine\n"), "{config}");
    let config: toml::Table = config.parse().unwrap();
    assert_eq!(
        config["projects"]["/work"]["trust_level"].as_str(),
        Some("trusted")
    );
    assert_eq!(
        config["mcp_servers"]["one"]["command"].as_str(),
        Some("one")
    );
    assert_eq!(
        config["mcp_servers"]["two"]["command"].as_str(),
        Some("two")
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_file_muster_would_delete_stays_when_the_agent_starts_using_it() {
    let env = MusterEnv::new();
    manifest(&env, r#""claude", "codex""#, &["one"]);
    sync(&env);
    let path = env.path().join(".claude.json");
    let mut later = read_json(&path);
    later["numStartups"] = json!(1);
    manifest(&env, r#""codex""#, &["one"]);
    sync_while_agent_saves(&env, &path, &later.to_string());
    assert_eq!(read_json(&path), json!({"numStartups": 1}));
}

#[cfg(debug_assertions)]
#[test]
fn a_half_written_save_is_left_alone() {
    let env = MusterEnv::new();
    manifest(&env, r#""claude""#, &["one"]);
    sync(&env);
    let path = env.path().join(".claude.json");
    let next = env.path().join("next");
    std::fs::write(&next, "{\"numStartups\": ").unwrap();
    manifest(&env, r#""claude""#, &["one", "two"]);
    let out = env
        .run_isolated(&["--yes", "sync"])
        .env(
            "MUSTER_TEST_SYNC_SAVE",
            format!("after-plan:{}:{}", next.display(), path.display()),
        )
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("adapter_failed"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"numStartups\": "
    );
}

/// Stopped on either side of the rename, the next sync keeps the agent's save.
#[cfg(debug_assertions)]
#[test]
fn a_crash_while_merging_a_save_recovers_with_both_changes() {
    for point in ["before-file-rename", "after-file-rename"] {
        let env = MusterEnv::new();
        manifest(&env, r#""claude""#, &["one"]);
        sync(&env);
        let path = env.path().join(".claude.json");
        let mut later = read_json(&path);
        later["numStartups"] = json!(1);
        manifest(&env, r#""claude""#, &["one", "two"]);
        let next = env.path().join("next");
        std::fs::write(&next, later.to_string()).unwrap();
        env.run_isolated(&["--yes", "sync"])
            .env(
                "MUSTER_TEST_SYNC_SAVE",
                format!("after-plan:{}:{}", next.display(), path.display()),
            )
            .env("MUSTER_TEST_SYNC_CRASH", point)
            .assert()
            .code(86);
        sync(&env);
        let state = read_json(&path);
        assert_eq!(state["numStartups"], 1, "{point}");
        assert_eq!(state["mcpServers"]["two"]["command"], "two", "{point}");
        let names: Vec<_> = std::fs::read_dir(env.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains("muster-tmp"))
            .collect();
        assert!(names.is_empty(), "{point}: {names:?}");
    }
}

#[cfg(debug_assertions)]
fn codex_settings(env: &MusterEnv, settings: &str) {
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(
        env.config_dir().join("muster.toml"),
        format!("version = 1\n[agents]\nenabled = [\"codex\"]\n{settings}"),
    )
    .unwrap();
}

/// The agent makes the very change that is planned, in a file others can read:
/// there is no new text to write, but the file still has to be closed.
#[cfg(debug_assertions)]
#[test]
fn a_planned_change_closes_the_file_also_when_the_agent_made_it() {
    use std::os::unix::fs::PermissionsExt;
    let env = MusterEnv::new();
    codex_settings(&env, "[agents.models]\ncodex = \"old\"\n");
    sync(&env);
    let path = env.path().join(".codex/config.toml");
    let saved = std::fs::read_to_string(&path)
        .unwrap()
        .replace("old", "new");
    codex_settings(&env, "[agents.models]\ncodex = \"new\"\n");
    let next = path.with_extension("agent-next");
    save_with_mode(&next, &saved, 0o644);
    env.run_isolated(&["--yes", "sync"])
        .env(
            "MUSTER_TEST_SYNC_SAVE",
            format!("after-plan:{}:{}", next.display(), path.display()),
        )
        .assert()
        .success();
    assert!(!next.exists(), "the agent saved during the sync");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(debug_assertions)]
#[test]
fn an_empty_setting_is_installed_also_when_the_agent_saves_meanwhile() {
    let model = "[agents.models]\ncodex = \"m\"\n";
    let env = MusterEnv::new();
    codex_settings(&env, model);
    sync(&env);
    let path = env.path().join(".codex/config.toml");
    let later = format!("count = 2\n{}", std::fs::read_to_string(&path).unwrap());
    codex_settings(
        &env,
        &format!("{model}[agents.settings.codex]\ntui = {{}}\n"),
    );
    sync_while_agent_saves(&env, &path, &later);
    let config: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert!(config["tui"].as_table().unwrap().is_empty(), "{config}");
    assert_eq!(config["model"].as_str(), Some("m"));
}
