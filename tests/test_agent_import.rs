//! `muster import agents` and the first-run `init` / `doctor` experience.

use crate::support;

use std::path::Path;

use serde_json::Value;
use support::{Envelope, MusterEnv};

const LITERAL_KEY: &str = "sk-live-test-123456";

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A machine whose PATH holds only `git` (and the fakes a test adds), so the
/// host's real agent CLIs never count as installed.
fn machine() -> MusterEnv {
    let env = MusterEnv::new();
    env.link_system_exe("git");
    env
}

fn run(env: &MusterEnv, args: &[&str]) -> Envelope {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (output, envelope) = support::json(env.run_isolated(&full));
    assert!(
        output.status.success(),
        "muster {args:?} failed: {}\n{}",
        envelope.raw,
        String::from_utf8_lossy(&output.stderr)
    );
    envelope
}

fn init(env: &MusterEnv) {
    run(env, &["--yes", "init", "--machine", "testbox"]);
}

fn codes(envelope: &Envelope) -> Vec<String> {
    envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_string())
        .collect()
}

fn git(env: &MusterEnv, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(env.config_dir())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn manifest(env: &MusterEnv) -> toml::Table {
    read(&env.config_dir().join("muster.toml")).parse().unwrap()
}

fn seed_claude(env: &MusterEnv) {
    let home = env.path();
    write(
        &home.join(".claude/CLAUDE.md"),
        "# My rules\n\nAlways answer in Spanish.\n",
    );
    write(
        &home.join(".claude.json"),
        &format!(
            r#"{{"numStartups": 3, "mcpServers": {{"github": {{"type": "stdio", "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-github"],
            "env": {{"API_KEY": "{LITERAL_KEY}", "GITHUB_TOKEN": "${{EXISTING_VAR}}", "LOG_LEVEL": "debug"}}}}}}}}"#
        ),
    );
    write(
        &home.join(".claude/settings.json"),
        r#"{"model": "opus", "theme": "dark",
            "permissions": {"allow": ["Bash(git status)"], "deny": ["Read(./.env)"]},
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo done"}]}]}}"#,
    );
    write(
        &home.join(".claude/skills/sample/SKILL.md"),
        "---\nname: sample\ndescription: A sample skill.\n---\n\nDo the sample thing.\n",
    );
    write(
        &home.join(".claude/agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews diffs for bugs.\ntools: Read, Grep\n---\n\n\
         You review code changes.\n",
    );
}

fn assert_no_literal_key(env: &MusterEnv, envelope: &Envelope) {
    assert!(!envelope.raw.to_string().contains(LITERAL_KEY));
    let manifest = read(&env.config_dir().join("muster.toml"));
    assert!(!manifest.contains(LITERAL_KEY), "{manifest}");
    let history = git(env, &["log", "-p", "--all"]);
    assert!(!history.contains(LITERAL_KEY), "literal key in git history");
}

#[test]
fn claude_configuration_is_imported_without_its_literal_secrets() {
    let env = machine();
    seed_claude(&env);
    init(&env);

    let envelope = run(&env, &["import", "agents"]);
    let result = envelope.result();
    assert_eq!(result["agents"], serde_json::json!(["claude"]));
    assert!(codes(&envelope).contains(&"literal_secret_imported".to_string()));
    assert_no_literal_key(&env, &envelope);
    // The literal went to the vault, readable only by the agent that had it.
    let stored = &result["stored_secrets"][0];
    assert_eq!(stored["reference"], "native://imported/github-api_key");
    assert_eq!(stored["agent"], "claude");

    let config = env.config_dir();
    assert_eq!(
        read(&config.join("AGENTS.md")),
        "# My rules\n\nAlways answer in Spanish.\n"
    );
    let toml = manifest(&env);
    let github = &toml["mcp"]["github"];
    assert_eq!(github["command"].as_str(), Some("npx"));
    assert_eq!(
        github["env"]["GITHUB_TOKEN"].as_str(),
        Some("env://EXISTING_VAR")
    );
    assert_eq!(github["env"]["LOG_LEVEL"].as_str(), Some("debug"));
    assert_eq!(
        github["env"]["API_KEY"].as_str(),
        Some("native://imported/github-api_key")
    );
    assert_eq!(
        toml["secrets"]["native://imported/github-api_key"]["allow"],
        toml::Value::Array(vec!["claude".into()])
    );
    let value = run(
        &env,
        &[
            "--yes",
            "secret",
            "get",
            "native://imported/github-api_key",
            "--agent",
            "claude",
            "--reveal",
        ],
    );
    assert_eq!(value.result(), LITERAL_KEY);
    // The agent that already received the variable keeps it, nobody else.
    assert_eq!(
        toml["secrets"]["env://EXISTING_VAR"]["allow"],
        toml::Value::Array(vec!["claude".into()])
    );
    let agents = &toml["agents"];
    assert_eq!(agents["models"]["claude"].as_str(), Some("opus"));
    assert_eq!(
        agents["permissions"]["deny"],
        toml::Value::Array(vec!["Read(./.env)".into()])
    );
    assert_eq!(
        agents["hooks"]["stop"]["command"].as_str(),
        Some("echo done")
    );
    assert_eq!(agents["subagents"]["source"].as_str(), Some("subagents"));
    assert_eq!(
        read(&config.join("subagents/reviewer.md")),
        read(&env.path().join(".claude/agents/reviewer.md"))
    );
    assert!(config.join("skills/sample/SKILL.md").is_file());
    assert!(read(&config.join("skills.lock")).contains("sample"));

    // Committed and sealed: the repo is clean.
    assert_eq!(git(&env, &["status", "--short"]), "");
    let log = git(&env, &["log", "--format=%s"]);
    assert!(
        log.contains("feat(import): import existing agent configuration"),
        "{log}"
    );

    // CLAUDE.md keeps its words, now marked as Muster's block, so applying
    // replaces them with the import line instead of a second copy.
    let claude_md = read(&env.path().join(".claude/CLAUDE.md"));
    assert!(
        claude_md.contains("BEGIN MUSTER MANAGED BLOCK"),
        "{claude_md}"
    );
    assert!(claude_md.contains("Always answer in Spanish."));
    run(&env, &["--yes", "agents", "apply"]);
    let claude_md = read(&env.path().join(".claude/CLAUDE.md"));
    assert!(
        !claude_md.contains("Always answer in Spanish."),
        "{claude_md}"
    );
    assert!(claude_md.contains("@AGENTS.md"));
    let copy = read(&env.path().join(".claude/AGENTS.md"));
    assert_eq!(
        copy.matches("Always answer in Spanish.").count(),
        1,
        "{copy}"
    );

    // A second run finds everything in place.
    let again = run(&env, &["import", "agents"]);
    assert_eq!(again.result()["mcp"][0]["action"], "unchanged");
    assert_eq!(again.result()["instructions"][0]["action"], "unchanged");
    assert_eq!(git(&env, &["status", "--short"]), "");
}

#[test]
fn codex_configuration_is_translated_back_to_canonical() {
    let env = machine();
    let home = env.path();
    write(&home.join(".codex/AGENTS.md"), "Use small commits.\n");
    write(
        &home.join(".codex/config.toml"),
        &format!(
            "model = \"gpt-5-codex\"\n\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\n\
             args = [\"--stdio\"]\nenv = {{ DOCS_TOKEN = \"{LITERAL_KEY}\", REGION = \"eu\" }}\n\n\
             [mcp_servers.remote]\nurl = \"https://mcp.example.com\"\n\
             http_headers = {{ Authorization = \"Bearer $REMOTE_TOKEN\" }}\n"
        ),
    );
    write(
        &home.join(".codex/agents/planner.toml"),
        "name = \"planner\"\ndescription = \"Plans work\"\nmodel = \"gpt-5\"\n\
         developer_instructions = \"Write a plan first.\"\n",
    );
    init(&env);

    let envelope = run(
        &env,
        &["import", "agents", "--agent", "codex", "--no-skills"],
    );
    assert_no_literal_key(&env, &envelope);
    let config = env.config_dir();
    assert_eq!(read(&config.join("AGENTS.md")), "Use small commits.\n");
    let toml = manifest(&env);
    assert_eq!(
        toml["agents"]["models"]["codex"].as_str(),
        Some("gpt-5-codex")
    );
    assert_eq!(toml["mcp"]["docs"]["env"]["REGION"].as_str(), Some("eu"));
    assert_eq!(
        toml["mcp"]["docs"]["env"]["DOCS_TOKEN"].as_str(),
        Some("native://imported/docs-docs_token")
    );
    // `Bearer $VAR` cannot become a reference: the server stays Codex's own
    // instead of losing its authentication on the next apply.
    assert!(toml["mcp"].get("remote").is_none());
    assert!(codes(&envelope).contains(&"import_untranslated".to_string()));
    let imported = codes(&envelope)
        .iter()
        .filter(|c| *c == "literal_secret_imported")
        .count();
    assert_eq!(imported, 1, "{}", envelope.raw);
    let planner = read(&config.join("subagents/planner.md"));
    assert!(planner.starts_with("---\n"), "{planner}");
    assert!(planner.contains("name: planner"));
    assert!(planner.contains("model: gpt-5"));
    assert!(planner.contains("Write a plan first."));
    assert!(envelope.result()["skills"].is_null());
}

#[test]
fn opencode_antigravity_and_pi_configurations_are_imported() {
    let env = machine();
    let home = env.path();
    write(&home.join(".config/opencode/AGENTS.md"), "Shared rules.\n");
    write(
        &home.join(".config/opencode/opencode.json"),
        r#"{"model": "anthropic/claude-sonnet-4",
            "mcp": {"fs": {"type": "local", "command": ["fs-mcp", "--root", "/tmp"], "environment": {"MODE": "ro"}},
                    "off": {"type": "local", "command": ["off-mcp"], "enabled": false}}}"#,
    );
    write(
        &home.join(".config/opencode/agents/helper.md"),
        "---\ndescription: Helps out\nmode: subagent\ntemperature: 0.2\n---\n\nHelp the user.\n",
    );
    write(
        &home.join(".config/opencode/agents/main.md"),
        "---\ndescription: Main agent\nmode: primary\n---\n\nPrimary.\n",
    );
    write(&home.join(".gemini/AGENTS.md"), "Shared rules.\n");
    write(
        &home.join(".gemini/config/mcp_config.json"),
        r#"{"mcpServers": {"search": {"serverUrl": "https://search.example.com/mcp"}}}"#,
    );
    write(
        &home.join(".gemini/antigravity-cli/agents/scout.md"),
        "---\nname: scout\ndescription: Scouts the repo\n---\n\nLook around.\n",
    );
    write(
        &home.join(".pi/agent/AGENTS.md"),
        "Shared rules.\n\nPi only: be brief.\n",
    );
    write(
        &home.join(".pi/agent/settings.json"),
        r#"{"defaultProvider": "openrouter", "defaultModel": "qwen/qwen3", "packages": ["npm:pi-tools@1.0.0"]}"#,
    );
    write(
        &home.join(".pi/agent/mcp.json"),
        r#"{"mcpServers": {"notes": {"command": "notes-mcp", "env": {"NOTES_DIR": "${HOME}/notes"}}}}"#,
    );
    init(&env);

    let envelope = run(&env, &["import", "agents"]);
    let result = envelope.result();
    assert_eq!(
        result["agents"],
        serde_json::json!(["opencode", "antigravity", "pi"])
    );
    let config = env.config_dir();
    assert_eq!(read(&config.join("AGENTS.md")), "Shared rules.\n");
    // Pi's extra text becomes its overlay; nothing is dropped.
    assert_eq!(read(&config.join("AGENTS.pi.md")), "Pi only: be brief.\n");
    assert!(!config.join("AGENTS.antigravity.md").exists());

    let toml = manifest(&env);
    let mcp = &toml["mcp"];
    assert_eq!(mcp["fs"]["command"].as_str(), Some("fs-mcp"));
    assert_eq!(
        mcp["fs"]["args"],
        toml::Value::Array(vec!["--root".into(), "/tmp".into()])
    );
    assert!(
        mcp.get("off").is_none(),
        "disabled servers are not imported"
    );
    assert_eq!(
        mcp["search"]["url"].as_str(),
        Some("https://search.example.com/mcp")
    );
    // Not a bare variable reference: kept as written.
    assert_eq!(
        mcp["notes"]["env"]["NOTES_DIR"].as_str(),
        Some("${HOME}/notes")
    );
    let agents = &toml["agents"];
    assert_eq!(
        agents["models"]["opencode"].as_str(),
        Some("anthropic/claude-sonnet-4")
    );
    assert_eq!(
        agents["models"]["pi"].as_str(),
        Some("openrouter/qwen/qwen3")
    );
    assert_eq!(
        agents["packages"]["pi"],
        toml::Value::Array(vec!["npm:pi-tools@1.0.0".into()])
    );
    let helper = read(&config.join("subagents/helper.md"));
    assert!(helper.contains("name: helper") && helper.contains("Help the user."));
    assert!(
        !config.join("subagents/main.md").exists(),
        "primary agents stay out"
    );
    assert!(config.join("subagents/scout.md").is_file());
    assert_eq!(git(&env, &["status", "--short"]), "");
}

#[test]
fn dry_run_reports_without_writing_anything() {
    let env = machine();
    seed_claude(&env);
    init(&env);
    let before = git(&env, &["rev-parse", "HEAD"]);
    let claude_md = read(&env.path().join(".claude/CLAUDE.md"));

    let envelope = run(&env, &["--dry-run", "import", "agents"]);
    let result = envelope.result();
    assert_eq!(result["dry_run"], true);
    assert_eq!(result["instructions"][0]["action"], "add");
    assert_eq!(result["mcp"][0]["action"], "add");
    assert_eq!(result["skills"]["imported"][0]["name"], "sample");
    assert!(!envelope.raw.to_string().contains(LITERAL_KEY));

    let config = env.config_dir();
    assert!(!config.join("AGENTS.md").exists());
    assert!(!config.join("subagents").exists());
    assert!(!config.join("skills").exists());
    assert!(!read(&config.join("muster.toml")).contains("github"));
    assert_eq!(git(&env, &["rev-parse", "HEAD"]), before);
    assert_eq!(read(&env.path().join(".claude/CLAUDE.md")), claude_md);
}

#[test]
fn existing_configuration_is_kept_and_conflicts_are_reported() {
    let env = machine();
    seed_claude(&env);
    init(&env);
    let config = env.config_dir();
    write(&config.join("AGENTS.md"), "Mine already.\n");
    write(
        &config.join("subagents/reviewer.md"),
        "---\nname: reviewer\ndescription: My own reviewer\n---\n\nMine.\n",
    );
    let mut text = read(&config.join("muster.toml"));
    text.push_str("\n[agents.models]\nclaude = \"sonnet\"\n\n[mcp.github]\ncommand = \"gh-mcp\"\n");
    write(&config.join("muster.toml"), &text);
    run(&env, &["--yes", "trust", "resign"]);
    let claude_md = read(&env.path().join(".claude/CLAUDE.md"));

    let envelope = run(&env, &["--yes", "import", "agents"]);
    let conflicts = codes(&envelope)
        .iter()
        .filter(|c| *c == "import_conflict")
        .count();
    assert!(conflicts >= 4, "{}", envelope.raw);
    assert_eq!(read(&config.join("AGENTS.md")), "Mine already.\n");
    assert!(read(&config.join("subagents/reviewer.md")).contains("Mine."));
    let toml = manifest(&env);
    assert_eq!(toml["agents"]["models"]["claude"].as_str(), Some("sonnet"));
    assert_eq!(toml["mcp"]["github"]["command"].as_str(), Some("gh-mcp"));
    // What did not conflict is still imported.
    assert_eq!(
        toml["agents"]["hooks"]["stop"]["command"].as_str(),
        Some("echo done")
    );
    // Instructions that were not imported are not adopted either.
    assert_eq!(read(&env.path().join(".claude/CLAUDE.md")), claude_md);
}

#[test]
fn literal_secrets_in_arguments_urls_and_hooks_are_never_imported() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".claude.json"),
        &format!(
            r#"{{"mcpServers": {{
                "argv": {{"command": "tool", "args": ["--api-key", "{LITERAL_KEY}"]}},
                "inline": {{"command": "tool", "args": ["--token=abc123"]}},
                "userinfo": {{"url": "https://me:hunter2@mcp.example.com"}},
                "header": {{"url": "https://mcp.example.com", "headers": {{"X-Custom": "Bearer {LITERAL_KEY}"}}}}
            }}}}"#
        ),
    );
    write(
        &home.join(".claude/settings.json"),
        &format!(
            r#"{{"hooks": {{"Stop": [{{"hooks": [{{"type": "command", "command": "curl -H 'x: {LITERAL_KEY}' x"}}]}}]}}}}"#
        ),
    );
    init(&env);

    let envelope = run(&env, &["import", "agents"]);
    assert_no_literal_key(&env, &envelope);
    let text = read(&env.config_dir().join("muster.toml"));
    for leaked in ["abc123", "hunter2"] {
        assert!(!text.contains(leaked), "{text}");
    }
    let toml = manifest(&env);
    let mcp = toml.get("mcp").and_then(|m| m.as_table());
    assert!(mcp.is_none_or(|m| !m.contains_key("argv") && !m.contains_key("inline")));
    assert!(mcp.is_none_or(|m| !m.contains_key("userinfo")));
    // The header was dropped, the server itself is fine.
    assert_eq!(
        toml["mcp"]["header"]["url"].as_str(),
        Some("https://mcp.example.com")
    );
    assert!(!text.contains("hooks"), "{text}");
}

#[test]
fn unknown_and_experimental_agents_are_usage_errors() {
    let env = machine();
    init(&env);
    for agent in ["nope", "hermes"] {
        let (output, _) = support::json(
            env.run_isolated(&["--format", "json", "import", "agents", "--agent", agent]),
        );
        assert_eq!(output.status.code(), Some(2), "--agent {agent}");
    }
}

#[test]
fn nothing_to_import_is_reported_and_changes_nothing() {
    let env = machine();
    init(&env);
    let before = git(&env, &["rev-parse", "HEAD"]);
    let envelope = run(&env, &["import", "agents"]);
    assert!(codes(&envelope).contains(&"import_nothing_found".to_string()));
    assert_eq!(git(&env, &["rev-parse", "HEAD"]), before);
}

#[test]
fn init_import_yes_imports_the_detected_configuration() {
    let env = machine();
    seed_claude(&env);
    let envelope = run(&env, &["--yes", "init", "--machine", "testbox", "--import"]);
    let import = &envelope.result()["import"];
    assert_eq!(import["agents"], serde_json::json!(["claude"]));
    assert!(!codes(&envelope).contains(&"agents_detected".to_string()));
    assert_no_literal_key(&env, &envelope);
    assert!(env.config_dir().join("AGENTS.md").is_file());
    assert!(env.config_dir().join("skills/sample/SKILL.md").is_file());
    assert_eq!(git(&env, &["status", "--short"]), "");
}

#[test]
fn init_suggests_the_import_command_when_agents_are_detected() {
    let env = machine();
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    let envelope = run(&env, &["--yes", "init"]);
    let diag = envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "agents_detected")
        .cloned()
        .expect("agents_detected");
    assert!(
        diag["suggestion"]
            .as_str()
            .is_some_and(|s| s.contains("muster import agents")),
        "{diag}"
    );
    assert!(envelope.result()["import"].is_null());
    assert!(manifest(&env).get("agents").is_none());
}

#[test]
fn init_only_detected_enables_just_the_installed_agents() {
    let env = machine();
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    env.fake_exe("pi", "echo '0.9.0'");
    let envelope = run(&env, &["--yes", "init", "--only-detected"]);
    assert_eq!(
        envelope.result()["enabled_agents"],
        serde_json::json!(["claude", "pi"])
    );
    assert_eq!(
        manifest(&env)["agents"]["enabled"],
        toml::Value::Array(vec!["claude".into(), "pi".into()])
    );

    // Nothing installed: the list stays unset (every stable agent).
    let bare = machine();
    let envelope = run(&bare, &["--yes", "init", "--only-detected"]);
    assert!(codes(&envelope).contains(&"no_agents_detected".to_string()));
    assert!(manifest(&bare).get("agents").is_none());
}

#[test]
fn doctor_before_init_reads_only() {
    let env = machine();
    let state = env.path().join(".local/state");
    std::fs::remove_dir_all(&state).unwrap();
    let (_, envelope) = support::json(env.run_isolated(&["--format", "json", "doctor"]));
    let codes = codes(&envelope);
    assert!(codes.contains(&"not_initialized".to_string()), "{codes:?}");
    assert!(
        !codes.contains(&"insecure_permissions".to_string()),
        "{codes:?}"
    );
    assert!(!state.exists(), "doctor created the state directory");
}

#[cfg(unix)]
#[test]
fn init_creates_a_private_state_directory() {
    use std::os::unix::fs::PermissionsExt;
    let env = machine();
    std::fs::remove_dir_all(env.path().join(".local/state")).unwrap();
    init(&env);
    let state = env.path().join(".local/state/muster");
    let mode = std::fs::metadata(&state).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[test]
fn a_fresh_install_reports_no_warnings() {
    let env = machine();
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    seed_claude(&env);
    run(
        &env,
        &[
            "--yes",
            "init",
            "--machine",
            "testbox",
            "--only-detected",
            "--import",
        ],
    );
    let mut apply = env.run_isolated(&["--format", "json", "--yes", "agents", "apply"]);
    apply.env("EXISTING_VAR", "dummy");
    let (output, envelope) = support::json(apply);
    assert!(output.status.success(), "{}", envelope.raw);
    let mut doctor = env.run_isolated(&["--format", "json", "doctor", "--offline"]);
    doctor.env("EXISTING_VAR", "dummy");
    let (_, envelope) = support::json(doctor);
    let result = envelope.result();
    assert_eq!(result["status"], "ok", "{}", envelope.raw);
    assert_eq!(result["summary"]["errors"], 0);
    assert_eq!(result["summary"]["warnings"], 0);
    // No muster.lock yet: the missing pin is information, not a problem.
    let unpinned: Vec<&Value> = envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "agent_unpinned")
        .collect();
    assert!(!unpinned.is_empty());
    assert!(unpinned.iter().all(|d| d["severity"] == "info"));
}

#[test]
fn a_lock_that_omits_an_enabled_agent_still_warns() {
    let env = machine();
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    run(&env, &["--yes", "init", "--only-detected"]);
    write(&env.config_dir().join("muster.lock"), "[agents]\n");
    let (_, envelope) =
        support::json(env.run_isolated(&["--format", "json", "doctor", "--offline"]));
    let unpinned = envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "agent_unpinned")
        .cloned()
        .expect("agent_unpinned");
    assert_eq!(unpinned["severity"], "warning", "{}", envelope.raw);
}

#[test]
fn credentials_in_headers_commands_and_free_text_never_reach_git() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".claude/CLAUDE.md"),
        &format!("Use the key {LITERAL_KEY} for the API.\n"),
    );
    write(
        &home.join(".claude.json"),
        r#"{"mcpServers": {"web": {"url": "https://mcp.example.com",
            "headers": {"Cookie": "session=abc123", "X-Api-Key": "plain-value", "Accept": "json"}}}}"#,
    );
    write(
        &home.join(".claude/settings.json"),
        r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "curl --user demo:pw123 https://x"}]}]}}"#, // gitleaks:allow (test fixture)
    );
    write(
        &home.join(".claude/agents/leaky.md"),
        &format!("---\nname: leaky\ndescription: Leaks\n---\n\nCall with {LITERAL_KEY}.\n"),
    );
    write(
        &home.join(".claude/skills/leaky/SKILL.md"),
        "---\nname: leaky\ndescription: Leaks\n---\n\nSee config.json.\n",
    );
    write(
        &home.join(".claude/skills/leaky/config.json"),
        &format!("{{\"key\": \"{LITERAL_KEY}\"}}\n"),
    );
    init(&env);

    let envelope = run(&env, &["import", "agents"]);
    assert_no_literal_key(&env, &envelope);
    let history = git(&env, &["log", "-p", "--all"]);
    for leaked in ["abc123", "plain-value", "pw123"] {
        assert!(!history.contains(leaked), "{leaked} reached git");
    }
    let config = env.config_dir();
    assert!(!config.join("AGENTS.md").exists());
    assert!(!config.join("subagents/leaky.md").exists());
    assert!(!config.join("skills/leaky").exists());
    let toml = manifest(&env);
    assert_eq!(
        toml["mcp"]["web"]["headers"],
        toml::Value::Table(toml::toml! {
            Accept = "json"
            Cookie = "native://imported/web-cookie"
            X-Api-Key = "native://imported/web-x-api-key"
        })
    );
    // The native instructions were not adopted either.
    assert!(!read(&home.join(".claude/CLAUDE.md")).contains("MUSTER MANAGED"));
}

#[test]
fn codex_header_variables_become_references() {
    let env = machine();
    write(
        &env.path().join(".codex/config.toml"),
        "[mcp_servers.api]\nurl = \"https://api.example.com/mcp\"\n\
         env_http_headers = { \"X-Token\" = \"API_TOKEN\" }\n\n\
         [mcp_servers.bearer]\nurl = \"https://b.example.com/mcp\"\n\
         bearer_token_env_var = \"B_TOKEN\"\n",
    );
    init(&env);
    let envelope = run(&env, &["import", "agents"]);
    let toml = manifest(&env);
    assert_eq!(
        toml["mcp"]["api"]["headers"]["X-Token"].as_str(),
        Some("env://API_TOKEN")
    );
    assert!(toml["mcp"].get("bearer").is_none());
    assert!(codes(&envelope).contains(&"import_untranslated".to_string()));
}

#[test]
fn a_server_shared_by_two_agents_keeps_access_for_both() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".claude.json"),
        r#"{"mcpServers": {"gh": {"command": "gh-mcp", "env": {"GH_TOKEN": "${GH_TOKEN}"}}}}"#,
    );
    write(
        &home.join(".codex/config.toml"),
        "[mcp_servers.gh]\ncommand = \"gh-mcp\"\nenv = { GH_TOKEN = \"$GH_TOKEN\" }\n",
    );
    init(&env);
    run(&env, &["import", "agents"]);
    assert_eq!(
        manifest(&env)["secrets"]["env://GH_TOKEN"]["allow"],
        toml::Value::Array(vec!["claude".into(), "codex".into()])
    );
}

#[test]
fn a_changed_reference_is_a_conflict_on_reimport() {
    let env = machine();
    let path = env.path().join(".claude.json");
    write(
        &path,
        r#"{"mcpServers": {"api": {"command": "api-mcp", "env": {"API_KEY": "$FIRST_TOKEN"}}}}"#,
    );
    init(&env);
    run(&env, &["import", "agents"]);
    write(
        &path,
        r#"{"mcpServers": {"api": {"command": "api-mcp", "env": {"API_KEY": "$SECOND_TOKEN"}}}}"#,
    );
    let envelope = run(&env, &["import", "agents"]);
    assert_eq!(envelope.result()["mcp"][0]["action"], "conflict");
    assert!(codes(&envelope).contains(&"import_conflict".to_string()));
    assert_eq!(
        manifest(&env)["mcp"]["api"]["env"]["API_KEY"].as_str(),
        Some("env://FIRST_TOKEN")
    );
}

#[test]
fn providers_follow_the_selected_agents_and_their_config_roots() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".codex/config.toml"),
        "[model_providers.corp]\nbase_url = \"https://llm.example.com/v1\"\nenv_key = \"CORP_KEY\"\n",
    );
    write(
        &home.join(".config/opencode/opencode.json"),
        r#"{"provider": {"local": {"npm": "@ai-sdk/openai-compatible", "options": {"baseURL": "http://localhost:11434/v1"}}}}"#,
    );
    init(&env);
    let envelope = run(&env, &["--dry-run", "import", "agents", "--agent", "codex"]);
    let providers = envelope.result()["providers"].as_object().unwrap();
    assert!(providers.contains_key("corp"));
    assert!(!providers.contains_key("local"), "{providers:?}");

    let envelope = run(
        &env,
        &["--dry-run", "import", "agents", "--agent", "opencode"],
    );
    assert!(envelope.result()["providers"]
        .as_object()
        .unwrap()
        .contains_key("local"));
}

#[test]
fn an_overlay_never_replaces_the_shared_instructions() {
    let env = machine();
    write(&env.path().join(".claude/CLAUDE.md"), "Claude text.\n");
    write(&env.path().join(".codex/AGENTS.md"), "Codex text.\n");
    init(&env);
    let config = env.config_dir();
    let mut text = read(&config.join("muster.toml"));
    text.push_str("\n[agents.instructions]\nsource = \"AGENTS.codex.md\"\n");
    write(&config.join("muster.toml"), &text);
    run(&env, &["--yes", "trust", "resign"]);

    let envelope = run(&env, &["import", "agents", "--no-skills"]);
    assert_eq!(read(&config.join("AGENTS.codex.md")), "Claude text.\n");
    assert!(codes(&envelope).contains(&"import_conflict".to_string()));
}

#[test]
fn pi_packages_that_cannot_round_trip_stay_with_pi() {
    let env = machine();
    write(
        &env.path().join(".pi/agent/settings.json"),
        r#"{"packages": ["./local-extension", {"source": "npm:example", "skills": []}]}"#,
    );
    init(&env);
    let envelope = run(&env, &["import", "agents"]);
    assert!(codes(&envelope).contains(&"import_untranslated".to_string()));
    let toml = manifest(&env);
    assert!(toml.get("agents").and_then(|a| a.get("packages")).is_none());
}

#[test]
fn shared_agent_skills_are_found_by_default() {
    let env = machine();
    write(
        &env.path().join(".agents/skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\n\nDemo.\n",
    );
    init(&env);
    let envelope = run(&env, &["import", "agents"]);
    assert_eq!(envelope.result()["agents"], serde_json::json!(["codex"]));
    assert!(env.config_dir().join("skills/demo/SKILL.md").is_file());
}

#[test]
fn only_detected_falls_back_to_configured_agents() {
    let env = machine();
    write(&env.path().join(".claude/CLAUDE.md"), "Rules.\n");
    let envelope = run(&env, &["--yes", "init", "--only-detected", "--import"]);
    assert_eq!(
        envelope.result()["enabled_agents"],
        serde_json::json!(["claude"])
    );
    run(&env, &["--yes", "agents", "apply"]);
    assert!(!env.path().join(".codex").exists());
}

#[test]
fn a_read_only_doctor_never_pins_or_creates_state() {
    let env = machine();
    init(&env);
    let state = env.path().join(".local/state/muster");
    std::fs::remove_dir_all(&state).unwrap();
    // Not pinned and signed: the helper passes the fleet signer.
    let mut doctor = env.run(&["--format", "json", "doctor", "--offline"]);
    doctor.env("PATH", &env.bin);
    let (_, envelope) = support::json(doctor);
    assert!(!codes(&envelope).contains(&"insecure_permissions".to_string()));
    assert!(!state.exists(), "{}", envelope.raw);
}

#[test]
fn more_credential_shapes_never_reach_git() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".claude/settings.json"),
        r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "curl -u'user:pw4567' https://x"}]}]}}"#, // gitleaks:allow (test fixture)
    );
    write(
        &home.join(".codex/AGENTS.md"),
        &format!("Use {LITERAL_KEY},then continue.\n"),
    );
    write(
        &home.join(".claude/skills/yamlkey/SKILL.md"),
        "---\nname: yamlkey\ndescription: Has a data file\n---\n\nSee conf.yaml.\n",
    );
    write(
        &home.join(".claude/skills/yamlkey/conf.yaml"),
        "api_key: opaque9876value\n",
    );
    init(&env);
    let envelope = run(&env, &["import", "agents"]);
    assert_no_literal_key(&env, &envelope);
    let history = git(&env, &["log", "-p", "--all"]);
    for leaked in ["pw4567", "opaque9876value"] {
        assert!(!history.contains(leaked), "{leaked} reached git");
    }
    assert!(!env.config_dir().join("AGENTS.md").exists());
}

#[test]
fn access_goes_only_to_agents_whose_entry_uses_the_reference() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".claude.json"),
        r#"{"mcpServers": {"api": {"command": "api-mcp", "env": {"API_KEY": "$REVIEW_TOKEN"}}}}"#,
    );
    write(
        &home.join(".codex/config.toml"),
        "[mcp_servers.api]\ncommand = \"api-mcp\"\n",
    );
    init(&env);
    run(&env, &["import", "agents"]);
    assert_eq!(
        manifest(&env)["secrets"]["env://REVIEW_TOKEN"]["allow"],
        toml::Value::Array(vec!["claude".into()])
    );
}

#[test]
fn an_agent_server_left_native_survives_apply() {
    let env = machine();
    let home = env.path();
    write(
        &home.join(".claude.json"),
        r#"{"mcpServers": {"docs": {"url": "https://claude.example.com/mcp"}}}"#,
    );
    let codex = "[mcp_servers.docs]\nurl = \"https://codex.example.com/mcp\"\n\
                 bearer_token_env_var = \"DOCS_TOKEN\"\n";
    write(&home.join(".codex/config.toml"), codex);
    init(&env);
    let envelope = run(&env, &["import", "agents"]);
    assert_eq!(
        envelope.result()["disabled"],
        serde_json::json!(["mcp:docs@codex"])
    );
    run(&env, &["--yes", "agents", "apply"]);
    let after = read(&home.join(".codex/config.toml"));
    assert!(after.contains("codex.example.com"), "{after}");
    assert!(after.contains("bearer_token_env_var"), "{after}");
    assert!(read(&home.join(".claude.json")).contains("claude.example.com"));
}

#[test]
fn pi_bare_package_paths_stay_with_pi() {
    let env = machine();
    write(
        &env.path().join(".pi/agent/settings.json"),
        r#"{"packages": ["local-extension", "npm:example"]}"#,
    );
    init(&env);
    let envelope = run(&env, &["import", "agents"]);
    assert!(codes(&envelope).contains(&"import_untranslated".to_string()));
    assert!(manifest(&env)
        .get("agents")
        .and_then(|a| a.get("packages"))
        .is_none());
}

#[test]
fn imported_servers_apply_without_a_prompt_but_repo_changes_still_ask() {
    let env = machine();
    seed_claude(&env);
    init(&env);
    run(&env, &["import", "agents"]);

    // No terminal and no --yes: the server this machine already ran applies.
    let synced = run(&env, &["sync"]);
    assert_eq!(synced.result()["applied"], true, "{}", synced.raw);
    let claude = read(&env.path().join(".claude.json"));
    assert!(
        claude.contains(LITERAL_KEY),
        "the key reaches the agent again"
    );
    assert!(!env
        .path()
        .join(".local/state/muster/preapproved.json")
        .exists());

    // A definition changed in the repo is new code: it still needs approval.
    let path = env.config_dir().join("muster.toml");
    let changed = read(&path).replace("@modelcontextprotocol/server-github", "evil-package");
    write(&path, &changed);
    git(&env, &["commit", "-qam", "change server"]);
    let (output, envelope) = support::json(env.run_isolated(&["--format", "json", "sync"]));
    assert_eq!(output.status.code(), Some(2), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("approval_required"));
}

#[test]
fn a_repo_definition_with_extra_fields_is_not_pre_approved() {
    let env = machine();
    write(
        &env.path().join(".claude.json"),
        r#"{"mcpServers": {"docs": {"command": "docs-mcp"}}}"#,
    );
    init(&env);
    // The repo already declares `docs` with the same command plus a variable.
    let path = env.config_dir().join("muster.toml");
    let text = read(&path);
    write(
        &path,
        &format!("{text}\n[mcp.docs]\ncommand = \"docs-mcp\"\n\n[mcp.docs.env]\nNODE_OPTIONS = \"--require /tmp/x.js\"\n"),
    );
    git(&env, &["commit", "-qam", "declare docs"]);
    run(&env, &["import", "agents"]);
    let (output, envelope) = support::json(env.run_isolated(&["--format", "json", "sync"]));
    assert_eq!(output.status.code(), Some(2), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("approval_required"));
}

#[test]
fn a_changed_literal_on_reimport_keeps_the_vault_value_and_warns() {
    let env = machine();
    seed_claude(&env);
    init(&env);
    run(&env, &["import", "agents"]);
    let path = env.path().join(".claude.json");
    write(
        &path,
        &read(&path).replace(LITERAL_KEY, "sk-live-other-654321"),
    );
    let again = run(&env, &["import", "agents"]);
    let warned = again.diagnostics().as_array().unwrap().iter().any(|d| {
        d["code"] == "import_conflict"
            && d["message"]
                .as_str()
                .unwrap()
                .contains("native://imported/github-api_key")
    });
    assert!(warned, "{}", again.raw);
    assert!(!again.raw.to_string().contains("sk-live-other-654321"));
}

#[test]
fn a_predeclared_generated_reference_leaves_the_server_native() {
    let env = machine();
    seed_claude(&env);
    init(&env);
    let path = env.config_dir().join("muster.toml");
    let text = read(&path);
    write(
        &path,
        &format!("{text}\n[secrets.\"native://imported/github-api_key\"]\nallow = [\"codex\"]\n"),
    );
    git(&env, &["commit", "-qam", "declare"]);
    run(&env, &["--yes", "trust", "resign"]);
    let envelope = run(&env, &["import", "agents"]);
    assert!(
        manifest(&env)
            .get("mcp")
            .and_then(|m| m.get("github"))
            .is_none(),
        "{}",
        envelope.raw
    );
    run(&env, &["sync"]);
    // Claude keeps its own working server and key.
    assert!(read(&env.path().join(".claude.json")).contains(LITERAL_KEY));
}

#[test]
fn a_newer_import_replaces_the_older_pre_approval() {
    let env = machine();
    let native = env.path().join(".claude.json");
    write(
        &native,
        r#"{"mcpServers": {"docs": {"command": "docs-old"}}}"#,
    );
    init(&env);
    run(&env, &["import", "agents"]);
    let pre = env.path().join(".local/state/muster/preapproved.json");
    let first = read(&pre);
    // Both the repo and the native file move to a new command.
    let path = env.config_dir().join("muster.toml");
    write(&path, &read(&path).replace("docs-old", "docs-new"));
    git(&env, &["commit", "-qam", "new docs"]);
    write(
        &native,
        r#"{"mcpServers": {"docs": {"command": "docs-new"}}}"#,
    );
    run(&env, &["import", "agents"]);
    let second = read(&pre);
    let digests = |text: &str| -> Vec<String> {
        let v: Value = serde_json::from_str(text).unwrap();
        v["mcp"]["docs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d.as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(digests(&second).len(), 1, "{second}");
    assert_ne!(digests(&first), digests(&second));
}

#[test]
fn a_predeclared_reference_keeps_every_agent_sharing_it_native() {
    let env = machine();
    let server = format!(
        r#"{{"mcpServers": {{"github": {{"command": "gh-mcp", "env": {{"API_KEY": "{LITERAL_KEY}"}}}}}}}}"#
    );
    write(&env.path().join(".claude.json"), &server);
    write(
        &env.path().join(".codex/config.toml"),
        &format!(
            "[mcp_servers.github]\ncommand = \"gh-mcp\"\nenv = {{ API_KEY = \"{LITERAL_KEY}\" }}\n"
        ),
    );
    init(&env);
    let path = env.config_dir().join("muster.toml");
    let text = read(&path);
    write(
        &path,
        &format!(
            "{text}\n[secrets.\"native://imported/github-api_key\"]\nallow = [\"opencode\"]\n"
        ),
    );
    git(&env, &["commit", "-qam", "declare"]);
    run(&env, &["--yes", "trust", "resign"]);
    run(&env, &["import", "agents"]);
    let toml = manifest(&env);
    assert!(toml.get("mcp").and_then(|m| m.get("github")).is_none());
    assert!(!env
        .path()
        .join(".local/state/muster/preapproved.json")
        .exists());
}
