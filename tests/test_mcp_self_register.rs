use crate::support;

use serde_json::{json, Value};
use std::{fs, path::Path};
use support::MusterEnv;

const BUILTIN: [(&str, &str); 5] = [
    ("claude", ".claude.json"),
    ("codex", ".codex/config.toml"),
    ("opencode", ".config/opencode/opencode.json"),
    ("antigravity", ".gemini/config/mcp_config.json"),
    ("pi", ".pi/agent/mcp.json"),
];

fn run(env: &MusterEnv, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (out, envelope) = env.run_json_strict(&full);
    assert!(
        out.status.success() && envelope.ok(),
        "{args:?}: {}",
        envelope.raw
    );
    envelope.raw
}

fn read_server(home: &Path, agent: &str, file: &str) -> Value {
    let path = home.join(file);
    if !path.exists() {
        return Value::Null;
    }
    let contents = fs::read_to_string(path).unwrap();
    let config: Value = if agent == "codex" {
        toml::from_str(&contents).unwrap()
    } else {
        serde_json::from_str(&contents).unwrap()
    };
    match agent {
        "codex" => config["mcp_servers"]["muster"].clone(),
        "opencode" => config["mcp"]["muster"].clone(),
        _ => config["mcpServers"]["muster"].clone(),
    }
}

fn check_pinned(home: &Path, command: &str) {
    for (agent, file) in BUILTIN {
        let server = read_server(home, agent, file);
        if agent == "opencode" {
            assert_eq!(
                server["command"],
                json!([command, "mcp", "--agent", agent]),
                "{file}"
            );
        } else {
            assert_eq!(server["command"], command, "{file}");
            assert_eq!(server["args"], json!(["mcp", "--agent", agent]), "{file}");
        }
    }
}

fn builtin_diagnostic(env: &MusterEnv) -> bool {
    run(env, &["doctor", "--offline"])["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|diag| {
            if diag["code"] != "mcp_builtin_not_registered" {
                return false;
            }
            assert_eq!(diag["severity"], "info");
            assert_eq!(diag["suggestion"], "muster mcp-server builtin --on");
            true
        })
}

#[test]
fn fresh_sync_registers_each_adapter_without_approval_and_builtin_can_be_toggled() {
    let env = MusterEnv::new();
    env.fake_exe("muster", "exit 1");
    run(&env, &["init", "--yes"]);
    run(&env, &["sync"]);
    let exe = fs::canonicalize(env!("CARGO_BIN_EXE_muster")).unwrap();
    check_pinned(&env.path(), exe.to_str().unwrap());
    let effective = run(&env, &["effective"]);
    let entries = effective["result"]["mcp"].as_array().unwrap();
    let builtin = entries
        .iter()
        .find(|item| item["name"] == "muster")
        .unwrap();
    assert_eq!(builtin["layer"], "builtin");
    assert!(!builtin_diagnostic(&env));

    let manifest = env.config_dir().join("muster.toml");
    let before = fs::read_to_string(&manifest).unwrap();
    assert_eq!(
        run(&env, &["mcp-server", "builtin"])["result"]["register"],
        true
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), before);
    run(&env, &["mcp-server", "builtin", "--off", "--yes"]);
    run(&env, &["sync", "--yes"]);
    for (agent, file) in BUILTIN {
        assert!(read_server(&env.path(), agent, file).is_null(), "{file}");
    }
    assert!(builtin_diagnostic(&env));

    fs::remove_file(env.bin.join("muster")).unwrap();
    std::os::unix::fs::symlink(&exe, env.bin.join("muster")).unwrap();
    run(&env, &["mcp-server", "builtin", "--on", "--yes"]);
    run(&env, &["sync", "--yes"]);
    check_pinned(&env.path(), "muster");
    assert!(!builtin_diagnostic(&env));
}

#[test]
fn old_manifest_does_not_register_muster() {
    let env = MusterEnv::new();
    fs::create_dir_all(env.config_dir()).unwrap();
    fs::write(
        env.config_dir().join("muster.toml"),
        "version = 1\n[agents]\nenabled = [\"claude\"]\n",
    )
    .unwrap();
    assert_eq!(
        run(&env, &["mcp-server", "builtin"])["result"]["register"],
        false
    );
    assert!(!env.path().join(".local/state/muster").exists());
    run(&env, &["sync", "--yes"]);
    assert!(read_server(&env.path(), "claude", ".claude.json").is_null());
}

#[test]
fn declared_muster_overrides_builtin() {
    let env = MusterEnv::new();
    run(&env, &["init", "--yes"]);
    run(
        &env,
        &[
            "mcp-server",
            "add",
            "muster",
            "--command",
            "custom-muster",
            "--args",
            "serve",
            "--yes",
        ],
    );
    run(&env, &["sync", "--yes"]);
    let server = read_server(&env.path(), "claude", ".claude.json");
    assert_eq!(server["command"], "custom-muster");
    assert_eq!(server["args"], json!(["serve"]));
    let effective = run(&env, &["effective"]);
    let entries = effective["result"]["mcp"].as_array().unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|item| item["name"] == "muster")
            .count(),
        1
    );
    assert!(entries
        .iter()
        .any(|item| item["name"] == "muster" && item["layer"] != "builtin"));
}

#[test]
fn builtin_is_toggleable_by_agent_and_never_registered_in_project_scope() {
    let env = MusterEnv::new();
    run(&env, &["init", "--yes"]);
    run(&env, &["disable", "mcp:muster@codex", "--yes"]);
    let global = run(&env, &["sync"]);
    let codex = read_server(&env.path(), "codex", ".codex/config.toml");
    assert!(codex.is_null(), "{codex}");
    assert_eq!(
        read_server(&env.path(), "claude", ".claude.json")["args"],
        json!(["mcp", "--agent", "claude"])
    );
    let project_dir = tempfile::tempdir().unwrap();
    let project = project_dir.path().to_str().unwrap();
    fs::create_dir(project_dir.path().join(".muster")).unwrap();
    fs::write(
        project_dir.path().join(".muster/muster.toml"),
        "version = 1\n",
    )
    .unwrap();
    let planned = run(&env, &["sync", "--project", project, "--yes"]);
    for result in [global, planned.clone()] {
        assert!(
            !result["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "toggle_unknown_item"),
            "{result}"
        );
    }
    assert!(read_server(project_dir.path(), "claude", ".mcp.json").is_null());
    run(&env, &["mcp-server", "builtin", "--off", "--yes"]);
    let off = run(&env, &["sync"]);
    assert!(off["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| d["code"] != "toggle_unknown_item"));
}
