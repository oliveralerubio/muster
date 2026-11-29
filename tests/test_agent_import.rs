//! `muster import agents` and the first-run `init` / `doctor` experience.

mod support;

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
    assert!(codes(&envelope).contains(&"literal_secret_dropped".to_string()));
    assert_no_literal_key(&env, &envelope);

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
    assert!(github["env"].get("API_KEY").is_none());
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
    assert!(toml["mcp"]["docs"]["env"].get("DOCS_TOKEN").is_none());
    // `Bearer $VAR` is not a bare variable, so it cannot become a reference:
    // the header is dropped with a warning, the server is kept.
    assert_eq!(
        toml["mcp"]["remote"]["url"].as_str(),
        Some("https://mcp.example.com")
    );
    assert!(toml["mcp"]["remote"].get("headers").is_none());
    let dropped = codes(&envelope)
        .iter()
        .filter(|c| *c == "literal_secret_dropped")
        .count();
    assert_eq!(dropped, 2, "{}", envelope.raw);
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
