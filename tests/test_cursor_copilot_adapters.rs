use crate::support;

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use support::{Envelope, MusterEnv};

const SKILL: &str = "---\nname: bar\ndescription: Review changes\n---\nReview the diff.\n";
const SUBAGENT: &str =
    "---\nname: reviewer\ndescription: Review code\nextra: keep this\n---\nCheck the outcome.\n";
const CURSOR_HEADER: &str = "---\nalwaysApply: true\n---\n";
const CUSTOM_CURSOR_HEADER: &str = "---\ndescription: Personal rule\nalwaysApply: true\n---\n";
const USER_PATHS: [(&str, &str, &str, &str); 2] = [
    (
        ".cursor/rules/muster.mdc",
        ".cursor/mcp.json",
        ".cursor/skills",
        ".cursor/agents/reviewer.md",
    ),
    (
        ".copilot/copilot-instructions.md",
        ".copilot/mcp-config.json",
        ".copilot/skills",
        ".copilot/agents/reviewer.agent.md",
    ),
];
const PROJECT_PATHS: [(&str, &str, &str, &str); 2] = [
    (
        "AGENTS.md",
        ".cursor/mcp.json",
        ".cursor/skills",
        ".cursor/agents/reviewer.md",
    ),
    (
        ".github/copilot-instructions.md",
        ".mcp.json",
        ".github/skills",
        ".github/agents/reviewer.agent.md",
    ),
];
const SERVERS: &str = r#"
[mcp.foo]
command = "mcp-example"
args = ["--stdio"]
env = { PLAIN = "example" }

[mcp.remote]
url = "https://example.com/mcp"
headers = { Accept = "application/json" }
"#;
const EXISTING_MCP: &str =
    r#"{"setting":{"preserve":true},"mcpServers":{"manual":{"command":"manual","extra":true}}}"#;

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn read(root: &Path, relative: &str) -> String {
    fs::read_to_string(root.join(relative)).unwrap_or_else(|error| panic!("{relative}: {error}"))
}

fn read_json(root: &Path, relative: &str) -> Value {
    serde_json::from_str(&read(root, relative)).unwrap()
}

fn run(env: &MusterEnv, args: &[&str]) -> Envelope {
    let (output, result) = env.run_json(args);
    assert!(output.status.success(), "{args:?}: {}", result.raw);
    assert!(result.ok(), "{}", result.raw);
    result
}

fn apply(env: &MusterEnv) -> Envelope {
    run(env, &["agents", "apply", "--yes", "--format", "json"])
}

fn sync(env: &MusterEnv, project: &Path) -> Envelope {
    run(
        env,
        &[
            "sync",
            "--project",
            project.to_str().unwrap(),
            "--yes",
            "--format",
            "json",
        ],
    )
}

fn seed(root: &Path, agents: &str, instructions: &str) {
    write(
        root,
        "muster.toml",
        &format!(
        "version = 1\n[agents]\nenabled = {agents}\n[agents.instructions]\nsource = 'AGENTS.md'\n\
         [agents.skills]\nsource = 'skills'\n[agents.subagents]\nsource = 'agents'\n{SERVERS}"
    ),
    );
    write(root, "AGENTS.md", instructions);
    write(root, "skills/bar/SKILL.md", SKILL);
    write(root, "skills/bar/refs/example.md", "Example reference.\n");
    write(root, "agents/reviewer.md", SUBAGENT);
}

fn assert_native_files(root: &Path, paths: &(&str, &str, &str, &str), rule: &str) {
    let (instructions, mcp, skills, subagent) = paths;
    let text = read(root, instructions);
    assert_eq!(text.matches("BEGIN MUSTER MANAGED BLOCK").count(), 1);
    assert!(text.contains(rule), "{text}");
    let servers = read_json(root, mcp);
    assert_eq!(servers["setting"], json!({ "preserve": true }));
    assert_eq!(
        servers["mcpServers"]["manual"],
        json!({"command":"manual", "extra":true})
    );
    assert_eq!(
        servers["mcpServers"]["foo"],
        json!({
            "command": "mcp-example", "args": ["--stdio"], "env": {"PLAIN":"example"}
        })
    );
    assert_eq!(
        servers["mcpServers"]["remote"]["url"],
        "https://example.com/mcp"
    );
    assert_eq!(
        servers["mcpServers"]["remote"]["headers"],
        json!({"Accept":"application/json"})
    );
    assert_eq!(read(root, &format!("{skills}/bar/SKILL.md")), SKILL);
    assert_eq!(
        read(root, &format!("{skills}/bar/refs/example.md")),
        "Example reference.\n"
    );
    assert_eq!(read(root, subagent), SUBAGENT);
}

#[test]
fn agents_list_stable_adapters_and_usage_reports_unsupported() {
    let env = MusterEnv::new();
    let listing = run(&env, &["agents", "--format", "json"]);
    for (i, id) in ["cursor", "copilot"].into_iter().enumerate() {
        let agent = listing.result()["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(agent["enabled"], true);
        assert_eq!(agent["experimental"], false);
        assert_eq!(
            agent["capabilities"],
            json!([
                "instructions",
                "mcp_stdio",
                "mcp_remote",
                "skills",
                "subagents"
            ])
        );
        let files = agent["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        for (user, project, format) in [
            (USER_PATHS[i].0, PROJECT_PATHS[i].0, "markdown"),
            (USER_PATHS[i].1, PROJECT_PATHS[i].1, "json"),
        ] {
            assert!(files.iter().any(|file| file["path"] == user
                && file["project"] == project
                && file["format"] == format
                && file["scope"] == "user"
                && file["base"] == "home"));
        }
        let usage = run(&env, &["usage", "--agent", id, "--format", "json"]);
        let sources = usage.result()["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["agent"], id);
        assert_eq!(sources[0]["status"], "unsupported");
    }
}

#[test]
fn user_apply_preserves_native_content_and_is_idempotent() {
    let env = MusterEnv::new();
    let home = env.path();
    seed(
        &env.config_dir(),
        "['cursor', 'copilot']",
        "Common working rule.\n",
    );
    run(&env, &["skill", "pin", "bar", "--yes", "--format", "json"]);
    for (_, mcp, _, _) in USER_PATHS {
        write(&home, mcp, EXISTING_MCP);
    }
    write(&home, USER_PATHS[1].0, "Personal Copilot rule.\n");

    apply(&env);
    let cursor_rules = read(&home, USER_PATHS[0].0);
    assert!(cursor_rules.starts_with(CURSOR_HEADER), "{cursor_rules}");
    let cursor_rules = cursor_rules.replacen(CURSOR_HEADER, CUSTOM_CURSOR_HEADER, 1);
    write(
        &home,
        USER_PATHS[0].0,
        &format!("{cursor_rules}\nPersonal Cursor rule.\n"),
    );
    write(&env.config_dir(), "AGENTS.md", "Updated working rule.\n");
    apply(&env);

    for paths in &USER_PATHS {
        assert_native_files(&home, paths, "Updated working rule.");
        assert!(!read(&home, paths.0).contains("Common working rule."));
    }
    let cursor_rules = read(&home, USER_PATHS[0].0);
    assert!(
        cursor_rules.starts_with(CUSTOM_CURSOR_HEADER),
        "{cursor_rules}"
    );
    assert!(
        cursor_rules.ends_with("\nPersonal Cursor rule.\n"),
        "{cursor_rules}"
    );
    assert!(read(&home, USER_PATHS[1].0).starts_with("Personal Copilot rule.\n"));
    assert_eq!(apply(&env).result()["changes"], 0);
}

#[test]
fn cursor_removes_only_its_generated_rule_when_instructions_are_disabled() {
    let enabled = "version = 1\n[agents]\nenabled = ['cursor']\n";
    for disabled in [
        format!("{enabled}skip_instructions = ['cursor']\n"),
        "version = 1\n[agents]\nenabled = []\n".to_owned(),
    ] {
        let env = MusterEnv::new();
        let config = env.config_dir();
        let home = env.path();
        let rule = USER_PATHS[0].0;
        write(&config, "muster.toml", enabled);
        write(&config, "AGENTS.md", "Shared instructions.\n");
        apply(&env);
        assert!(read(&home, rule).starts_with(CURSOR_HEADER));

        write(&config, "muster.toml", &disabled);
        apply(&env);
        assert!(!home.join(rule).exists(), "{disabled}");

        write(&config, "muster.toml", enabled);
        apply(&env);
        let edited = read(&home, rule).replacen(CURSOR_HEADER, CUSTOM_CURSOR_HEADER, 1);
        write(&home, rule, &edited);
        write(&config, "muster.toml", &disabled);
        apply(&env);
        assert_eq!(read(&home, rule), CUSTOM_CURSOR_HEADER);

        write(&home, rule, CURSOR_HEADER);
        write(&config, "muster.toml", enabled);
        apply(&env);
        write(&config, "muster.toml", &disabled);
        apply(&env);
        assert_eq!(read(&home, rule), CURSOR_HEADER);
    }
}

#[test]
fn project_sync_shares_files_and_applies_the_copilot_overlay() {
    let env = MusterEnv::new();
    let cfg = env.config_dir();
    seed(
        &cfg,
        "['claude', 'codex', 'opencode', 'antigravity', 'pi', 'cursor', 'copilot']",
        "Team rule.\n",
    );
    run(&env, &["skill", "pin", "bar", "--yes", "--format", "json"]);
    let project = env.path().join("proj");
    seed(
        &project.join(".muster"),
        "['claude', 'codex', 'opencode', 'antigravity', 'pi', 'cursor', 'copilot']",
        "Shared project rule.\n",
    );
    write(
        &project,
        ".muster/AGENTS.copilot.md",
        "Copilot-specific project rule.\n",
    );
    for (instructions, mcp, _, _) in PROJECT_PATHS {
        write(&project, instructions, "Unmanaged project rule.\n");
        write(&project, mcp, EXISTING_MCP);
    }

    sync(&env, &project);
    for paths in &PROJECT_PATHS {
        assert_native_files(&project, paths, "Shared project rule.");
        assert!(read(&project, paths.0).starts_with("Unmanaged project rule.\n"));
    }
    let shared = read(&project, "AGENTS.md");
    assert!(!shared.contains("alwaysApply:"));
    assert!(!shared.contains("Copilot-specific project rule."));
    let copilot = read(&project, PROJECT_PATHS[1].0);
    assert!(copilot.contains("## AGENTS.copilot.md\n\nCopilot-specific project rule."));
    assert_eq!(
        read_json(&project, ".mcp.json")["mcpServers"]["remote"]["type"],
        "http"
    );
    assert_eq!(sync(&env, &project).result()["changes"], 0);

    let effective = run(
        &env,
        &[
            "effective",
            "--project",
            project.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    let instructions = effective.result()["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["source"] == json!(project.join(".muster/AGENTS.md")))
        .unwrap();
    for id in ["cursor", "copilot"] {
        assert_eq!(instructions["adapters"][id]["state"], "in_sync");
    }

    run(
        &env,
        &[
            "disable",
            "mcp:foo@copilot",
            "--project",
            project.to_str().unwrap(),
            "--yes",
            "--format",
            "json",
        ],
    );
    sync(&env, &project);
    let shared = read_json(&project, ".mcp.json");
    assert!(shared["mcpServers"].get("foo").is_none());
    assert_eq!(shared["mcpServers"]["manual"]["command"], "manual");
    assert_eq!(
        read_json(&project, ".cursor/mcp.json")["mcpServers"]["foo"]["command"],
        "mcp-example"
    );
    assert_eq!(sync(&env, &project).result()["changes"], 0);
    let effective = run(
        &env,
        &[
            "effective",
            "--project",
            project.to_str().unwrap(),
            "--format",
            "json",
        ],
    );
    let foo = effective.result()["mcp"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "foo" && item["layer"] == "project")
        .unwrap();
    assert_eq!(foo["adapters"]["claude"]["state"], "disabled");
    assert_eq!(foo["adapters"]["copilot"]["state"], "disabled");
    assert_eq!(foo["adapters"]["cursor"]["state"], "in_sync");
}

#[test]
fn toggles_effective_why_and_rollback_use_native_files() {
    let env = MusterEnv::new();
    let home = env.path();
    seed(
        &env.config_dir(),
        "['cursor', 'copilot']",
        "Common working rule.\n",
    );
    run(&env, &["skill", "pin", "bar", "--yes", "--format", "json"]);
    let first = apply(&env);
    let generation = first.result()["generation"].as_u64().unwrap().to_string();
    let cursor_mcp = read(&home, USER_PATHS[0].1);
    let copilot_skill = home.join(".copilot/skills/bar/SKILL.md");
    assert!(copilot_skill.is_file());

    for item in ["mcp:foo@cursor", "skill:bar@copilot"] {
        run(&env, &["disable", item, "--yes", "--format", "json"]);
    }
    apply(&env);
    assert!(read_json(&home, USER_PATHS[0].1)["mcpServers"]
        .get("foo")
        .is_none());
    assert_eq!(
        read_json(&home, USER_PATHS[1].1)["mcpServers"]["foo"]["command"],
        "mcp-example"
    );
    assert!(!copilot_skill.exists());
    assert!(home.join(".cursor/skills/bar/SKILL.md").is_file());

    let effective = run(&env, &["effective", "--format", "json"]);
    let summary = effective.result();
    let mcp = summary["mcp"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "foo")
        .unwrap();
    assert_eq!(mcp["adapters"]["cursor"]["state"], "disabled");
    assert_eq!(mcp["adapters"]["copilot"]["state"], "in_sync");
    let skill = summary["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "bar")
        .unwrap();
    assert_eq!(skill["adapters"]["copilot"]["state"], "disabled");
    assert_eq!(skill["adapters"]["cursor"]["state"], "installed");

    let why = run(&env, &["why", "Check the outcome.", "--format", "json"]);
    for (id, paths) in ["cursor", "copilot"].into_iter().zip(USER_PATHS) {
        assert!(why.result()["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["kind"] == "subagent"
                    && item["agents"] == json!([id])
                    && item["file"] == json!(home.join(paths.3))
            }));
    }

    run(
        &env,
        &["rollback", &generation, "--yes", "--format", "json"],
    );
    assert_eq!(read(&home, USER_PATHS[0].1), cursor_mcp);
    assert_eq!(fs::read_to_string(copilot_skill).unwrap(), SKILL);
}

const SECRET_POLICY: &str = r#"
[secrets."env://CURSOR_USER_FIXTURE"]
allow = ["cursor"]
[secrets."env://COPILOT_USER_FIXTURE"]
allow = ["copilot"]
[secrets."env://CURSOR_PROJECT_FIXTURE"]
allow = ["cursor@proj"]
[secrets."env://COPILOT_PROJECT_FIXTURE"]
allow = ["copilot@proj"]
"#;

const SECRET_SERVERS: &str = r#"
[mcp.auth_stdio]
command = "mcp-example"
env = { CURSOR = "env://CURSOR_USER_FIXTURE", COPILOT = "env://COPILOT_USER_FIXTURE", PLAIN = "example" }
[mcp.auth_remote]
url = "https://example.com/mcp"
headers = { Cursor = "env://CURSOR_PROJECT_FIXTURE", Copilot = "env://COPILOT_PROJECT_FIXTURE" }
"#;

fn with_secret_fixtures(env: &MusterEnv, args: &[&str]) -> Envelope {
    let mut command = env.run(args);
    for name in [
        "CURSOR_USER_FIXTURE",
        "COPILOT_USER_FIXTURE",
        "CURSOR_PROJECT_FIXTURE",
        "COPILOT_PROJECT_FIXTURE",
    ] {
        command.env(name, format!("test-value-for-{name}"));
    }
    let (output, result) = support::json(command);
    assert!(output.status.success(), "{args:?}: {}", result.raw);
    assert!(result
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == "secret_not_allowed_for_agent"));
    assert!(!result.raw.to_string().contains("test-value-for-"));
    result
}

#[test]
fn secret_grants_match_agent_and_project_and_require_both_shared_readers() {
    let env = MusterEnv::new();
    let home = env.path();
    let project = home.join("proj");
    let team = format!(
        "version = 1\n[agents]\nenabled = ['cursor', 'copilot']\n{SECRET_POLICY}{SECRET_SERVERS}"
    );
    write(&env.config_dir(), "muster.toml", &team);
    with_secret_fixtures(&env, &["agents", "apply", "--yes", "--format", "json"]);
    for (i, (key, fixture)) in [
        ("CURSOR", "CURSOR_USER_FIXTURE"),
        ("COPILOT", "COPILOT_USER_FIXTURE"),
    ]
    .into_iter()
    .enumerate()
    {
        let file = read_json(&home, USER_PATHS[i].1);
        assert_eq!(
            file["mcpServers"]["auth_stdio"]["env"],
            json!({
                (key): format!("test-value-for-{fixture}"), "PLAIN": "example"
            })
        );
        let headers = &file["mcpServers"]["auth_remote"]["headers"];
        assert!(headers.is_null() || headers == &json!({}));
    }

    write(
        &project,
        ".muster/muster.toml",
        &format!("version = 1\n{SECRET_SERVERS}"),
    );
    let project_args = [
        "sync",
        "--project",
        project.to_str().unwrap(),
        "--yes",
        "--format",
        "json",
    ];
    with_secret_fixtures(&env, &project_args);
    for (i, (key, fixture)) in [
        ("Cursor", "CURSOR_PROJECT_FIXTURE"),
        ("Copilot", "COPILOT_PROJECT_FIXTURE"),
    ]
    .into_iter()
    .enumerate()
    {
        let file = read_json(&project, PROJECT_PATHS[i].1);
        assert_eq!(
            file["mcpServers"]["auth_remote"]["headers"],
            json!({
                (key): format!("test-value-for-{fixture}")
            })
        );
    }

    write(
        &project,
        ".muster/muster.toml",
        &format!(
            "version = 1\n[agents]\nenabled = ['claude', 'cursor', 'copilot']\n{SECRET_SERVERS}"
        ),
    );
    with_secret_fixtures(&env, &project_args);
    let shared = read_json(&project, ".mcp.json");
    assert_eq!(
        shared["mcpServers"]["auth_stdio"]["env"],
        json!({"PLAIN": "example"})
    );
    assert!(shared["mcpServers"]["auth_remote"]["headers"].is_null());
    assert_eq!(
        read_json(&project, ".cursor/mcp.json")["mcpServers"]["auth_remote"]["headers"]["Cursor"],
        "test-value-for-CURSOR_PROJECT_FIXTURE"
    );

    let team = team.replace(
        "allow = [\"copilot@proj\"]",
        "allow = [\"copilot@proj\", \"claude@proj\"]",
    );
    write(&env.config_dir(), "muster.toml", &team);
    with_secret_fixtures(&env, &project_args);
    let shared = read_json(&project, ".mcp.json");
    assert_eq!(
        shared["mcpServers"]["auth_remote"]["headers"],
        json!({
            "Copilot": "test-value-for-COPILOT_PROJECT_FIXTURE"
        })
    );
}
