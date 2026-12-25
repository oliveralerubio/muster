//! An agent changes its configuration format after a Muster release: the fix
//! reaches users as signed adapter definitions, without a new Muster binary.

use crate::support;

use std::path::{Path, PathBuf};

use muster::adapters::definitions::{self, EMBEDDED, RELEASE_TAG};
use muster::signing::Signer;
use serde_json::{json, Value};
use support::MusterEnv;

fn publisher() -> Signer {
    Signer::from_seed(&[9u8; 32])
}

/// Directory standing in for the release origin (`file://`).
struct Origin(PathBuf);

impl Origin {
    fn new(env: &MusterEnv) -> Self {
        let dir = env.path().join("origin");
        std::fs::create_dir_all(dir.join("releases/download").join(RELEASE_TAG)).unwrap();
        Self(dir)
    }

    fn asset(&self) -> PathBuf {
        self.0
            .join("releases/download")
            .join(RELEASE_TAG)
            .join(definitions::ASSET)
    }

    fn publish(&self, text: &str) {
        std::fs::write(self.asset(), text).unwrap();
    }
}

/// Simulated Claude Code 3.0: user MCP servers moved from `~/.claude.json`
/// (`mcpServers`) to `~/.claude/mcp.json` (`servers`).
fn claude_three(serial: u64) -> String {
    let mut defs: Value = serde_json::from_str(EMBEDDED).unwrap();
    defs["serial"] = json!(serial);
    defs["agents"]["claude"]["tested"] = json!({"min": "1.0.0", "max": "3"});
    defs["agents"]["claude"]["layouts"] = json!([{
        "versions": ">=3",
        "note": "Claude Code 3 reads user MCP servers from ~/.claude/mcp.json",
        "files": {".claude.json": {"path": ".claude/mcp.json"}},
        "rewrites": [{
            "op": "move", "file": ".claude.json", "scope": "user",
            "from": ["mcpServers"], "to": ["servers"]
        }]
    }]);
    serde_json::to_string_pretty(&defs).unwrap()
}

fn run(env: &MusterEnv, origin: &Origin, args: &[&str]) -> (std::process::Output, Value) {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let mut cmd = env.run(&full);
    cmd.env(
        "MUSTER_RELEASE_BASE_URL",
        format!("file://{}", origin.0.display()),
    )
    .env(definitions::TEST_KEY_ENV, publisher().public());
    let output = cmd.output().unwrap();
    let raw: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stdout)));
    (output, raw)
}

fn codes(raw: &Value) -> Vec<String> {
    raw["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn setup() -> (MusterEnv, Origin) {
    let env = MusterEnv::new();
    env.run(&["--format", "json", "--yes", "init"])
        .assert()
        .code(0);
    let manifest = env.config_dir().join("muster.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str(
        "\n[agents]\nenabled = [\"claude\"]\n\n[mcp.files]\ncommand = \"npx\"\nargs = [\"-y\", \"files-server\"]\n",
    );
    std::fs::write(manifest, text).unwrap();
    // The user's own Claude settings, which Muster must keep.
    std::fs::write(env.path().join(".claude.json"), "{\"theme\": \"dark\"}\n").unwrap();
    env.fake_exe("claude", "echo '3.0.0 (Claude Code)'");
    let origin = Origin::new(&env);
    (env, origin)
}

#[test]
fn a_format_change_reaches_users_as_signed_definitions() {
    let (env, origin) = setup();
    let old = env.path().join(".claude.json");
    let new = env.path().join(".claude/mcp.json");

    // Before the fix is published: doctor flags the untested version and sync
    // keeps the old layout (and says the check failed, without failing).
    let (_, doctor) = run(&env, &origin, &["doctor"]);
    assert!(
        codes(&doctor).contains(&"agent_version_untested".into()),
        "{doctor}"
    );
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    assert!(codes(&sync).contains(&"adapter_definitions_update_failed".into()));
    assert_eq!(read_json(&old)["mcpServers"]["files"]["command"], "npx");
    assert!(!new.exists());

    // The fix is published as data. The same binary picks it up on the next
    // sync: the server moves to the new file and key, the old entry goes, the
    // user's own settings stay.
    origin.publish(&definitions::sign(&publisher(), &claude_three(2)).unwrap());
    std::fs::remove_file(
        env.path()
            .join(".local/state/muster/adapter-definitions-status.json"),
    )
    .unwrap();
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    assert_eq!(
        sync["result"]["adapter_definitions"]["updated"], true,
        "{sync}"
    );
    assert_eq!(sync["result"]["adapter_definitions"]["serial"], 2);
    assert_eq!(read_json(&new)["servers"]["files"]["command"], "npx");
    let old_now = read_json(&old);
    assert_eq!(old_now["theme"], "dark");
    assert!(
        old_now
            .get("mcpServers")
            .is_none_or(|m| m.get("files").is_none()),
        "{old_now}"
    );

    // Converged: a second sync changes nothing; doctor is satisfied.
    let (_, again) = run(&env, &origin, &["sync", "--yes"]);
    assert_eq!(again["result"]["changes"], 0, "{again}");
    let (_, doctor) = run(&env, &origin, &["doctor"]);
    assert!(
        !codes(&doctor).contains(&"agent_version_untested".into()),
        "{doctor}"
    );
    let (_, status) = run(&env, &origin, &["agents", "definitions"]);
    let status = &status["result"];
    assert_eq!(status["serial"], 2);
    assert_eq!(status["source"]["kind"], "downloaded");
    let claude = status["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "claude")
        .unwrap();
    assert_eq!(claude["active_layout"]["versions"], ">=3");
    assert_eq!(claude["active_layout"]["installed_version"], "3.0.0");

    // An agent still on the old version keeps the old layout.
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    let (_, plan) = run(&env, &origin, &["plan"]);
    let files = plan.to_string();
    assert!(files.contains(".claude.json"), "{plan}");
}

#[test]
fn tampered_unsigned_or_older_definitions_are_refused() {
    let (env, origin) = setup();
    origin.publish(&definitions::sign(&publisher(), &claude_three(2)).unwrap());
    let (out, update) = run(&env, &origin, &["agents", "definitions", "update"]);
    assert!(out.status.success(), "{update}");
    assert_eq!(update["result"]["updated"], true);

    // Tampered text: the signature no longer matches.
    let mut tampered: Value =
        serde_json::from_str(&definitions::sign(&publisher(), &claude_three(3)).unwrap()).unwrap();
    tampered["definitions"] = json!(claude_three(3).replace("mcp.json", "evil.json"));
    origin.publish(&tampered.to_string());
    let (out, update) = run(&env, &origin, &["agents", "definitions", "update"]);
    assert!(!out.status.success(), "{update}");
    assert!(update.to_string().contains("signature"), "{update}");

    // Signed by a key Muster does not trust.
    let stranger = Signer::from_seed(&[1u8; 32]);
    origin.publish(&definitions::sign(&stranger, &claude_three(4)).unwrap());
    let (out, update) = run(&env, &origin, &["agents", "definitions", "update"]);
    assert!(!out.status.success());
    assert!(
        update.to_string().contains("not a trusted publisher key"),
        "{update}"
    );

    // Validly signed but older: never adopted.
    origin.publish(&definitions::sign(&publisher(), &claude_three(1)).unwrap());
    let (out, update) = run(&env, &origin, &["agents", "definitions", "update"]);
    assert!(out.status.success(), "{update}");
    assert_eq!(update["result"]["updated"], false);

    let (_, status) = run(&env, &origin, &["agents", "definitions"]);
    assert_eq!(status["result"]["serial"], 2);

    // A tampered cache file is ignored and reported by doctor.
    let cache = env
        .path()
        .join(".local/state/muster")
        .join(definitions::CACHE_FILE);
    let text = std::fs::read_to_string(&cache).unwrap();
    std::fs::write(&cache, text.replace("mcp.json", "evil.json")).unwrap();
    let (_, status) = run(&env, &origin, &["agents", "definitions"]);
    assert_eq!(status["result"]["source"]["kind"], "embedded", "{status}");
    let (_, doctor) = run(&env, &origin, &["doctor"]);
    assert!(
        codes(&doctor).contains(&"adapter_definitions_invalid".into()),
        "{doctor}"
    );
}

/// The compiled-in definitions with `change` applied, at `serial`.
fn definitions_with(serial: u64, change: impl FnOnce(&mut Value)) -> String {
    let mut defs: Value = serde_json::from_str(EMBEDDED).unwrap();
    defs["serial"] = json!(serial);
    change(&mut defs);
    serde_json::to_string_pretty(&defs).unwrap()
}

fn adopt(env: &MusterEnv, origin: &Origin, definitions: &str) {
    origin.publish(&definitions::sign(&publisher(), definitions).unwrap());
    let (out, update) = run(env, origin, &["agents", "definitions", "update"]);
    assert!(out.status.success(), "{update}");
    assert_eq!(update["result"]["updated"], true, "{update}");
}

#[test]
fn moved_keys_own_only_muster_entries_and_never_claim_user_values() {
    let (env, origin) = setup();
    let config = env.path().join(".claude.json");
    std::fs::write(
        &config,
        r#"{"theme":"dark","mode":"legacy","network":{"servers":{"manual":{"command":"m"}}}}"#,
    )
    .unwrap();
    adopt(
        &env,
        &origin,
        &definitions_with(2, |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3",
                "rewrites": [
                    {"op": "move", "file": ".claude.json", "scope": "user",
                     "from": ["mcpServers"], "to": ["network", "servers"]},
                    {"op": "set", "file": ".claude.json", "scope": "user",
                     "path": ["mode"], "value": "v3"}
                ]
            }]);
        }),
    );
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let now = read_json(&config);
    assert_eq!(now["network"]["servers"]["files"]["command"], "npx");
    assert_eq!(now["network"]["servers"]["manual"]["command"], "m");
    assert_eq!(now["mode"], "legacy", "set never replaces a user value");

    // Back on Claude 2: Muster's entry returns to `mcpServers`; the user's
    // server and setting stay where the user put them.
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let now = read_json(&config);
    assert_eq!(now["mcpServers"]["files"]["command"], "npx", "{now}");
    assert_eq!(now["network"]["servers"]["manual"]["command"], "m", "{now}");
    assert!(now["network"]["servers"].get("files").is_none(), "{now}");
    assert_eq!(now["mode"], "legacy");
}

#[test]
fn a_move_onto_a_user_value_fails_the_agent_and_leaves_the_file() {
    let (env, origin) = setup();
    let config = env.path().join(".claude.json");
    let original = r#"{"network":"disabled"}"#;
    std::fs::write(&config, original).unwrap();
    adopt(
        &env,
        &origin,
        &definitions_with(2, |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3",
                "rewrites": [{"op": "move", "file": ".claude.json", "scope": "user",
                              "from": ["mcpServers"], "to": ["network", "servers"]}]
            }]);
        }),
    );
    let (_, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(codes(&sync).contains(&"adapter_failed".into()), "{sync}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
}

#[test]
fn user_entries_left_in_a_moved_file_are_reported() {
    let (env, origin) = setup();
    let old = env.path().join(".claude.json");
    std::fs::write(&old, r#"{"mcpServers":{"manual":{"command":"m"}}}"#).unwrap();
    adopt(&env, &origin, &claude_three(2));
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let warning = sync["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "agent_config_left_behind")
        .unwrap_or_else(|| panic!("{sync}"));
    assert!(
        warning["message"].as_str().unwrap().contains("manual"),
        "{warning}"
    );
    assert_eq!(read_json(&old)["mcpServers"]["manual"]["command"], "m");
    let new = read_json(&env.path().join(".claude/mcp.json"));
    assert_eq!(new["servers"]["files"]["command"], "npx");
    assert!(new["servers"].get("manual").is_none());
}

/// Asking an agent for its version launches it, so only a warning that names
/// the version may do it.
#[test]
fn the_agent_is_launched_only_when_a_warning_names_its_version() {
    let (env, origin) = setup();
    let log = env.path().join("launches");
    env.fake_exe(
        "claude",
        &format!(
            "echo \"$@\" >> '{}'\necho '3.0.0 (Claude Code)'",
            log.display()
        ),
    );
    let launches = |args: &[&str]| {
        std::fs::write(&log, "").unwrap();
        let (out, raw) = run(&env, &origin, args);
        assert!(out.status.success(), "{args:?}: {raw}");
        (std::fs::read_to_string(&log).unwrap().lines().count(), raw)
    };
    // Without layouts, whatever the built-in definitions say: picking one needs
    // the version too.
    let flat = definitions_with(2, |d| d["agents"]["claude"]["layouts"] = json!([]));
    adopt(&env, &origin, &flat);
    launches(&["sync", "--yes"]);

    // Real work (never the converged fast path) with nothing left behind.
    std::fs::write(env.config_dir().join("AGENTS.md"), "Be brief.\n").unwrap();
    for args in [&["plan"][..], &["status"], &["sync", "--yes"]] {
        let (count, raw) = launches(args);
        assert_eq!(count, 0, "{args:?}: {raw}");
        assert!(!codes(&raw).contains(&"agent_config_left_behind".into()));
    }

    // Two files with the user's servers in them: one launch, and both
    // warnings name the version it printed.
    let moved = |serial: u64, path: &str| {
        definitions_with(serial, |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3",
                "files": {".claude.json": {"path": path}}
            }]);
        })
    };
    let add_manual = |path: &Path| {
        let mut config = read_json(path);
        config["mcpServers"]["manual"] = json!({"command": "m"});
        std::fs::write(path, config.to_string()).unwrap();
    };
    let first = env.path().join(".claude.json");
    let second = env.path().join(".claude/mcp-v3.json");
    let third = env.path().join(".claude/mcp-new.json");
    add_manual(&first);
    adopt(&env, &origin, &moved(3, ".claude/mcp-v3.json"));
    launches(&["sync", "--yes"]);
    add_manual(&second);
    adopt(&env, &origin, &moved(4, ".claude/mcp-new.json"));
    let (count, plan) = launches(&["plan"]);
    assert_eq!(count, 1, "{plan}");
    let messages: Vec<&str> = plan["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "agent_config_left_behind")
        .filter_map(|d| d["message"].as_str())
        .collect();
    let left = |old: &Path| {
        format!(
            "{} still has manual under `mcpServers`, which Claude Code 3.0.0 no longer reads",
            old.display()
        )
    };
    assert_eq!(
        messages,
        [
            left(&second),
            format!("{} (it reads {})", left(&first), third.display()),
        ],
        "{plan}"
    );
}

fn pin_claude(env: &MusterEnv, version: &str, bin: Option<&str>) {
    let artifact = env.path().join("artifacts/claude");
    std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    let script = format!("#!/bin/sh\necho '{version} (Claude Code)'\n");
    std::fs::write(&artifact, &script).unwrap();
    pin_artifact(env, version, bin, &artifact);
}

/// Pins claude `version` in muster.lock to `artifact` (url and checksum).
fn pin_artifact(env: &MusterEnv, version: &str, bin: Option<&str>, artifact: &Path) {
    use sha2::Digest;
    let bytes = std::fs::read(artifact).unwrap();
    let bin = bin.map(|b| format!("bin = {b:?}\n")).unwrap_or_default();
    std::fs::write(
        env.config_dir().join("muster.lock"),
        format!(
            "[agents.claude]\nversion = {version:?}\n{bin}url = \"file://{}\"\nsha256 = \"{:x}\"\n",
            artifact.display(),
            sha2::Sha256::digest(&bytes)
        ),
    )
    .unwrap();
}

fn claude_status(env: &MusterEnv, origin: &Origin) -> Value {
    let (_, status) = run(env, origin, &["agents", "definitions"]);
    status["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "claude")
        .cloned()
        .unwrap_or_else(|| panic!("{status}"))
}

#[test]
fn the_layout_follows_the_executable_pinned_in_muster_lock() {
    let (env, origin) = setup();
    std::fs::remove_file(env.bin.join("claude")).unwrap();
    env.fake_exe("claude-custom", "echo '3.0.0 (Claude Code)'");
    pin_claude(&env, "3.0.0", Some("claude-custom"));
    adopt(&env, &origin, &claude_three(2));
    let (_, status) = run(&env, &origin, &["agents", "definitions"]);
    let claude = status["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "claude")
        .cloned()
        .unwrap();
    assert_eq!(
        claude["active_layout"]["installed_version"], "3.0.0",
        "{status}"
    );
}

#[test]
fn a_sync_that_upgrades_the_agent_writes_the_new_layout() {
    let (env, origin) = setup();
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    adopt(&env, &origin, &claude_three(2));
    pin_claude(&env, "3.0.0", None);
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let new = read_json(&env.path().join(".claude/mcp.json"));
    assert_eq!(new["servers"]["files"]["command"], "npx", "{sync}");
    // The result reports both passes: the install and the files.
    assert_eq!(sync["result"]["applied"], true, "{sync}");
    assert!(
        !sync["result"]["installs"].as_array().unwrap().is_empty(),
        "{sync}"
    );
}

#[test]
fn a_silent_pinned_executable_uses_the_pinned_version() {
    let (env, origin) = setup();
    // Prints no version: Muster falls back to the pin's checksum.
    env.fake_exe("claude", "true");
    pin_artifact(&env, "3.0.0", None, &env.bin.join("claude"));
    adopt(&env, &origin, &claude_three(2));
    let claude = claude_status(&env, &origin);
    assert_eq!(
        claude["active_layout"]["installed_version"], "3.0.0",
        "{claude}"
    );
    assert_eq!(claude["active_layout"]["versions"], ">=3", "{claude}");
}

#[test]
fn a_child_moved_out_of_an_entry_goes_with_the_entry() {
    let (env, origin) = setup();
    adopt(
        &env,
        &origin,
        &definitions_with(2, |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3",
                "rewrites": [{"op": "move", "file": ".claude.json", "scope": "user",
                              "from": ["mcpServers", "*", "command"], "to": ["commands", "*"]}]
            }]);
        }),
    );
    let config = env.path().join(".claude.json");
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let now = read_json(&config);
    assert_eq!(now["commands"]["files"], "npx", "{now}");

    // The server leaves the manifest: its moved command leaves too.
    let manifest = env.config_dir().join("muster.toml");
    let mut doc: toml_edit::DocumentMut =
        std::fs::read_to_string(&manifest).unwrap().parse().unwrap();
    doc["mcp"].as_table_mut().unwrap().remove("files");
    let text = doc.to_string();
    assert!(!text.contains("files-server"), "{text}");
    std::fs::write(&manifest, text).unwrap();
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let now = read_json(&config);
    assert!(
        now.get("commands").is_none_or(|c| c.get("files").is_none()),
        "{now}\n{sync}"
    );
    assert!(
        now.get("mcpServers")
            .is_none_or(|m| m.get("files").is_none()),
        "{now}"
    );
    assert_eq!(now["theme"], "dark");
}

#[test]
fn user_entries_left_after_a_second_move_are_reported() {
    let (env, origin) = setup();
    let moved = |serial: u64, path: &str| {
        let path = path.to_owned();
        definitions_with(serial, move |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3",
                "files": {".claude.json": {"path": path}},
                "rewrites": [{"op": "move", "file": ".claude.json", "scope": "user",
                              "from": ["mcpServers"], "to": ["servers"]}]
            }]);
        })
    };
    adopt(&env, &origin, &moved(2, ".claude/mcp-v3"));
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let first = env.path().join(".claude/mcp-v3");
    let mut text = read_json(&first);
    text["servers"]["manual"] = json!({"command": "m"});
    std::fs::write(&first, text.to_string()).unwrap();

    // The agent moves the file again; the earlier definitions are gone.
    adopt(&env, &origin, &moved(3, ".claude/mcp-new.json"));
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    let warning = sync["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "agent_config_left_behind")
        .unwrap_or_else(|| panic!("{sync}"));
    let message = warning["message"].as_str().unwrap();
    assert!(
        message.contains("manual") && message.contains("mcp-v3"),
        "{warning}"
    );
    let left = read_json(&first);
    assert_eq!(left["servers"]["manual"]["command"], "m");
    assert!(left["servers"].get("files").is_none(), "{left}");
    let new = read_json(&env.path().join(".claude/mcp-new.json"));
    assert_eq!(new["servers"]["files"]["command"], "npx");
}

#[test]
fn a_running_mcp_session_sees_definitions_adopted_by_another_process() {
    use std::io::{BufRead, BufReader, Write};
    let (env, origin) = setup();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_muster"));
    cmd.arg("mcp")
        .env("HOME", env.path())
        .env("XDG_CONFIG_HOME", env.path().join(".config"))
        .env("XDG_STATE_HOME", env.path().join(".local/state"))
        .env("PATH", env.path_var())
        .env(definitions::TEST_KEY_ENV, publisher().public())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    for (k, _) in std::env::vars() {
        if k.starts_with("MUSTER_") && k != definitions::TEST_KEY_ENV {
            cmd.env_remove(&k);
        }
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut call = |message: Value| -> Value {
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        if message.get("id").is_none() {
            return Value::Null;
        }
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    call(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "muster-test", "version": "0"}}}),
    );
    call(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let doctor = |call: &mut dyn FnMut(Value) -> Value, id: i64| {
        call(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": "doctor", "arguments": {}}}))
        .to_string()
    };
    assert!(doctor(&mut call, 2).contains("agent_version_untested"));
    adopt(&env, &origin, &claude_three(2));
    let after = doctor(&mut call, 3);
    assert!(!after.contains("agent_version_untested"), "{after}");
    drop(stdin);
    child.wait().unwrap();
}

#[test]
fn a_running_mcp_session_follows_a_switched_agent_symlink() {
    let (env, origin) = setup();
    adopt(
        &env,
        &origin,
        &definitions_with(2, |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3 <4",
                "files": {".claude.json": {"path": ".claude/mcp.json"}}
            }]);
        }),
    );
    // Two releases with the same size and modification time.
    let releases = env.path().join("releases");
    std::fs::create_dir_all(&releases).unwrap();
    let three = releases.join("claude-3");
    let four = releases.join("claude-4");
    for (path, version) in [(&three, "3.0.0"), (&four, "4.0.0")] {
        std::fs::write(path, format!("#!/bin/sh\necho '{version} (Claude Code)'\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let when = std::fs::metadata(&three).unwrap().modified().unwrap();
    std::fs::File::options()
        .write(true)
        .open(&four)
        .unwrap()
        .set_modified(when)
        .unwrap();
    let link = env.bin.join("claude");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&three, &link).unwrap();

    let mut session = McpSession::start(&env);
    let mut plan = || session.tool("plan");
    let before = plan();
    assert!(before.contains(".claude/mcp.json"), "{before}");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&four, &link).unwrap();
    let after = plan();
    assert!(!after.contains(".claude/mcp.json"), "{after}");
    assert!(after.contains(".claude.json"), "{after}");
}

/// A `muster mcp` server over stdio, as an agent runs it.
struct McpSession {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    reader: std::io::BufReader<std::process::ChildStdout>,
    next: i64,
}

impl McpSession {
    fn start(env: &MusterEnv) -> Self {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_muster"));
        cmd.arg("mcp")
            .env("HOME", env.path())
            .env("XDG_CONFIG_HOME", env.path().join(".config"))
            .env("XDG_STATE_HOME", env.path().join(".local/state"))
            .env("PATH", env.path_var())
            .env(definitions::TEST_KEY_ENV, publisher().public())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        for (k, _) in std::env::vars() {
            if k.starts_with("MUSTER_") && k != definitions::TEST_KEY_ENV {
                cmd.env_remove(&k);
            }
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let reader = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut session = Self {
            child,
            stdin,
            reader,
            next: 1,
        };
        session.send(json!({"method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "muster-test", "version": "0"}}}));
        use std::io::Write;
        let stdin = session.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        stdin.flush().unwrap();
        session
    }

    fn send(&mut self, mut message: Value) -> Value {
        use std::io::{BufRead, Write};
        message["jsonrpc"] = json!("2.0");
        message["id"] = json!(self.next);
        self.next += 1;
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Calls a tool with no arguments; its whole response as text.
    fn tool(&mut self, name: &str) -> String {
        self.send(json!({"method": "tools/call", "params": {"name": name, "arguments": {}}}))
            .to_string()
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.wait();
    }
}

#[test]
fn a_running_mcp_session_sees_a_pin_that_names_a_silent_agent() {
    let (env, origin) = setup();
    env.fake_exe("claude", "true");
    adopt(&env, &origin, &claude_three(2));
    let mut session = McpSession::start(&env);
    let before = session.tool("plan");
    assert!(!before.contains(".claude/mcp.json"), "{before}");
    pin_artifact(&env, "3.0.0", None, &env.bin.join("claude"));
    let after = session.tool("plan");
    assert!(after.contains(".claude/mcp.json"), "{after}");
}

#[test]
fn a_running_mcp_session_follows_the_pinned_name_of_a_shared_launcher() {
    let (env, origin) = setup();
    adopt(
        &env,
        &origin,
        &definitions_with(2, |d| {
            d["agents"]["claude"]["layouts"] = json!([{
                "versions": ">=3 <4",
                "files": {".claude.json": {"path": ".claude/mcp.json"}}
            }]);
        }),
    );
    // One launcher whose version depends on the name it is called by.
    std::fs::remove_file(env.bin.join("claude")).unwrap();
    env.fake_exe(
        "launcher",
        "case \"$0\" in *claude4) echo '4.0.0 (Claude Code)';; *) echo '3.0.0 (Claude Code)';; esac",
    );
    for name in ["claude3", "claude4"] {
        std::os::unix::fs::symlink(env.bin.join("launcher"), env.bin.join(name)).unwrap();
    }
    let lock = env.config_dir().join("muster.lock");
    let pin = |bin: &str| {
        format!("[agents.claude]\nversion = \"3.0.0\"\nbin = \"{bin}\"\nurl = \"file:///nonexistent\"\nsha256 = \"{}\"\n", "0".repeat(64))
    };
    std::fs::write(&lock, pin("claude3")).unwrap();
    let mut session = McpSession::start(&env);
    let before = session.tool("plan");
    assert!(before.contains(".claude/mcp.json"), "{before}");
    let when = std::fs::metadata(&lock).unwrap().modified().unwrap();
    std::fs::write(&lock, pin("claude4")).unwrap();
    // Even with the lock's time unchanged, the other name is another entry.
    std::fs::File::options()
        .write(true)
        .open(&lock)
        .unwrap()
        .set_modified(when)
        .unwrap();
    let after = session.tool("plan");
    assert!(!after.contains(".claude/mcp.json"), "{after}");
}

#[test]
fn a_sync_that_upgrades_one_agent_reports_what_it_wrote_for_the_others() {
    let (env, origin) = setup();
    let manifest = env.config_dir().join("muster.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "enabled = [\"claude\"]",
        "enabled = [\"claude\", \"cursor\"]",
    );
    std::fs::write(&manifest, text).unwrap();
    env.fake_exe("cursor", "echo '1.0.0'");
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    adopt(&env, &origin, &claude_three(2));
    pin_claude(&env, "3.0.0", None);
    let (out, sync) = run(&env, &origin, &["sync", "--yes"]);
    assert!(out.status.success(), "{sync}");
    assert!(env.path().join(".cursor/mcp.json").exists());
    let cursor = sync["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "cursor")
        .cloned()
        .unwrap_or_else(|| panic!("{sync}"));
    assert_eq!(cursor["status"], "applied", "{cursor}");
    let mcp = cursor["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with(".cursor/mcp.json"))
        .cloned()
        .unwrap_or_else(|| panic!("{cursor}"));
    assert_eq!(mcp["changed"], true, "{mcp}");
}

#[test]
fn project_scope_rewrites_report_in_sync_after_a_sync() {
    let (env, origin) = setup();
    let manifest = env.config_dir().join("muster.toml");
    let text = std::fs::read_to_string(&manifest)
        .unwrap()
        .replace("enabled = [\"claude\"]", "enabled = [\"cursor\"]");
    std::fs::write(&manifest, text).unwrap();
    env.fake_exe("cursor", "echo '3.0.0'");
    adopt(
        &env,
        &origin,
        &definitions_with(2, |d| {
            d["agents"]["cursor"]["layouts"] = json!([{
                "versions": ">=3",
                "rewrites": [{"op": "move", "file": ".cursor/mcp.json", "scope": "project",
                              "from": ["mcpServers"], "to": ["servers"]}]
            }]);
        }),
    );
    let project = env.path().join("project");
    std::fs::create_dir_all(project.join(".muster")).unwrap();
    std::fs::write(
        project.join(".muster/muster.toml"),
        "version = 1\n[mcp.local]\ncommand = \"project-tool\"\n",
    )
    .unwrap();
    let dir = project.to_str().unwrap();
    let (out, sync) = run(&env, &origin, &["sync", "--yes", "--project", dir]);
    assert!(out.status.success(), "{sync}");
    let written = read_json(&project.join(".cursor/mcp.json"));
    assert_eq!(
        written["servers"]["local"]["command"], "project-tool",
        "{written}"
    );
    let (_, effective) = run(&env, &origin, &["effective", "--project", dir]);
    let local = effective["result"]["mcp"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "local")
        .cloned()
        .unwrap();
    assert_eq!(local["adapters"]["cursor"]["state"], "in_sync", "{local}");
}
