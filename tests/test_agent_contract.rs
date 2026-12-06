use crate::support;

use std::fs;

use serde_json::Value;
use support::{Envelope, MusterEnv};

fn run(env: &MusterEnv, args: &[&str]) -> (std::process::Output, Envelope) {
    let mut full = args.to_vec();
    full.extend(["--format", "json"]);
    env.run_json(&full)
}

fn ok(env: &MusterEnv, args: &[&str]) -> Value {
    let (out, envelope) = run(env, args);
    assert!(
        out.status.success() && envelope.ok(),
        "{args:?}: {}",
        envelope.raw
    );
    envelope.raw
}

fn failure(out: std::process::Output, envelope: &Envelope, exit: i32, code: &str) -> Value {
    assert_eq!(out.status.code(), Some(exit), "{}", envelope.raw);
    assert!(!envelope.ok(), "{}", envelope.raw);
    let errors: Vec<_> = envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == "error")
        .collect();
    assert_eq!(errors.len(), 1, "{}", envelope.raw);
    assert_eq!(errors[0]["code"], code, "{}", envelope.raw);
    errors[0].clone()
}

fn suggestion(diag: &Value) -> &str {
    diag["suggestion"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| panic!("missing suggestion: {diag}"))
}

fn init(env: &MusterEnv) {
    let out = env
        .run(&["init", "--yes", "--machine", "alpha"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn manifest(env: &MusterEnv) -> String {
    fs::read_to_string(env.config_dir().join("muster.toml")).unwrap()
}

fn propose(env: &MusterEnv, mcp: &str) -> String {
    let contents = format!("{}\n{mcp}", manifest(env));
    ok(
        env,
        &[
            "proposal",
            "create",
            "--path",
            "muster.toml",
            "--contents",
            &contents,
        ],
    )["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn secret(env: &MusterEnv, leased: bool) {
    env.run(&[
        "secret",
        "add",
        "ci/token",
        "--allow",
        "claude",
        "--value-stdin",
    ])
    .write_stdin("dummy-agent-contract-value")
    .assert()
    .success();
    if leased {
        let contents = manifest(env).replace("approval = \"none\"", "approval = \"each\"");
        fs::write(env.config_dir().join("muster.toml"), contents).unwrap();
        ok(env, &["trust", "resign", "--yes"]);
    }
}

macro_rules! contract {
    ($($code:ident: $exit:literal, |$env:ident| $run:block, |$diag:ident| $check:block;)*) => {
        $(
            #[test]
            fn $code() {
                let $env = MusterEnv::new();
                let (out, envelope) = $run;
                let $diag = failure(out, &envelope, $exit, stringify!($code));
                $check
            }
        )*
    };
}

contract! {
    not_initialized: 1, |env| {
        run(&env, &["status"])
    }, |diag| {
        assert!(suggestion(&diag).contains("muster init"));
        assert!(diag["message"].as_str().unwrap().contains("muster sync --remote"));
    };

    confirmation_required: 2, |env| {
        init(&env);
        let id = propose(&env, "");
        run(&env, &["proposal", "accept", &id])
    }, |diag| {
        let hint = suggestion(&diag);
        assert!(hint.contains("muster proposal accept"), "{hint}");
        assert!(hint.contains("--yes"), "{hint}");
    };

    approval_required: 2, |env| {
        init(&env);
        let id = propose(&env, "[mcp.demo]\ncommand = 'demo-mcp-server'\n[mcp.second]\ncommand = 'second-mcp-server'\n");
        ok(&env, &["proposal", "accept", &id, "--yes"]);
        run(&env, &["sync"])
    }, |diag| {
        let hint = suggestion(&diag);
        assert!(hint.contains("muster sync") && hint.contains("muster ui"), "{hint}");
        assert!(!hint.contains("--yes"), "{hint}");
        let message = diag["message"].as_str().unwrap();
        assert!(message.contains("demo") && message.contains("second"), "{message}");
        assert!(!message.contains("--yes"), "{message}");
    };

    secret_not_found: 1, |env| {
        init(&env);
        run(&env, &["secret", "get", "native://ci/missing"])
    }, |diag| {
        assert!(suggestion(&diag).contains("muster secret list"));
    };

    secret_policy_requires_agent: 5, |env| {
        init(&env);
        secret(&env, false);
        run(&env, &["secret", "get", "native://ci/token", "--reveal", "--yes"])
    }, |diag| {
        assert!(suggestion(&diag).contains("muster secret get native://ci/token --agent <id> --reveal --yes"), "{diag}");
    };

    secret_not_allowed_for_agent: 5, |env| {
        init(&env);
        secret(&env, false);
        run(&env, &["secret", "get", "native://ci/token", "--agent", "codex", "--reveal", "--yes"])
    }, |diag| {
        let hint = suggestion(&diag);
        assert!(hint.contains("muster secret allow native://ci/token --entry codex"), "{diag}");
        assert!(hint.contains("--entry claude"), "{diag}");
    };

    secret_approval_required: 5, |env| {
        init(&env);
        secret(&env, true);
        run(&env, &["secret", "get", "native://ci/token", "--agent", "claude", "--reveal", "--yes"])
    }, |diag| {
        assert!(suggestion(&diag).contains("muster secret approve "), "{diag}");
    };

    unknown_agent_id: 2, |env| {
        init(&env);
        run(&env, &["secret", "get", "native://ci/token", "--agent", "unknown"])
    }, |diag| {
        assert!(suggestion(&diag).contains("claude, codex, opencode, antigravity, pi, cursor, copilot, hermes"), "{diag}");
    };

    governance_mismatch: 5, |env| {
        init(&env);
        let contents = format!("{}\n[secrets.\"native://ci/token\"]\nallow = [\"claude\"]\n", manifest(&env));
        fs::write(env.config_dir().join("muster.toml"), contents).unwrap();
        run(&env, &["sync"])
    }, |diag| {
        assert!(suggestion(&diag).contains("muster trust resign"), "{diag}");
    };

    proposal_governance_field: 5, |env| {
        init(&env);
        let contents = format!("{}\n[secrets.\"native://ci/token\"]\nallow = [\"claude\"]\n", manifest(&env));
        run(&env, &["proposal", "create", "--path", "muster.toml", "--contents", &contents])
    }, |_diag| {};

    proposal_not_found: 1, |env| {
        init(&env);
        run(&env, &["proposal", "accept", "missing", "--yes"])
    }, |diag| {
        assert!(suggestion(&diag).contains("muster proposal list"));
    };

    locked: 1, |env| {
        init(&env);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(env.path().join(".local/state/muster/mutation.lock"))
            .unwrap();
        file.try_lock().unwrap();
        let mut cmd = env.run(&["proposal", "accept", "missing", "--format", "json"]);
        cmd.env("MUSTER_LOCK_WAIT_MS", "0");
        support::json(cmd)
    }, |diag| {
        assert!(suggestion(&diag).contains("retry"), "{diag}");
    };
}

#[test]
fn clap_subcommand_typo() {
    let env = MusterEnv::new();
    let (out, envelope) = run(&env, &["secret", "alow", "x"]);
    let diag = failure(out, &envelope, 2, "usage");
    assert_eq!(envelope.command(), "secret");
    assert_eq!(diag["message"], "unrecognized subcommand 'alow'");
    let hint = suggestion(&diag);
    for fragment in ["allow", "Usage: muster secret", "muster secret --help"] {
        assert!(hint.contains(fragment), "{hint}");
    }
}

#[test]
fn clap_extra_positional() {
    let env = MusterEnv::new();
    let (out, envelope) = run(&env, &["secret", "allow", "native://ci/token", "codex"]);
    let diag = failure(out, &envelope, 2, "usage");
    assert_eq!(envelope.command(), "secret.allow");
    assert_eq!(diag["message"], "unexpected argument 'codex' found");
    let hint = suggestion(&diag);
    for fragment in [
        "--entry",
        "Usage: muster secret allow",
        "muster secret allow --help",
    ] {
        assert!(hint.contains(fragment), "{hint}");
    }
}

#[test]
fn clap_does_not_read_output_format_from_positional_arguments() {
    let env = MusterEnv::new();
    let out = env
        .run(&["secret", "allow", "--", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Usage: muster secret allow"));
}

#[test]
fn init_requires_confirmation_before_generating_a_recovery_key() {
    let env = MusterEnv::new();
    let (out, envelope) = run(&env, &["init"]);
    let diag = failure(out, &envelope, 2, "confirmation_required");
    let hint = suggestion(&diag);
    assert!(
        hint.contains("muster init") && hint.contains("--yes"),
        "{hint}"
    );
    assert!(hint.contains("recovery key"), "{hint}");
    assert!(!env.config_dir().exists());
}

#[test]
fn why_names_valid_agent_ids() {
    let env = MusterEnv::new();
    init(&env);
    let (out, envelope) = run(&env, &["why", "--agent", "nope", "muster"]);
    let diag = failure(out, &envelope, 2, "unknown_agent_id");
    assert!(suggestion(&diag)
        .contains("claude, codex, opencode, antigravity, pi, cursor, copilot, hermes"));
}

#[test]
fn secret_run_suggestion_keeps_bindings_without_echoing_child_arguments() {
    let env = MusterEnv::new();
    init(&env);
    secret(&env, false);
    let (out, envelope) = env.run_json(&[
        "secret",
        "run",
        "--env",
        "T=native://ci/token",
        "--stdin",
        "native://ci/token",
        "--yes",
        "--format",
        "json",
        "--",
        "echo",
        "dummy-private-child-argument",
    ]);
    let diag = failure(out, &envelope, 5, "secret_policy_requires_agent");
    let hint = suggestion(&diag);
    assert!(
        hint.contains("muster secret run --agent <id> --env T=native://ci/token --stdin native://ci/token --format json --yes --"),
        "{hint}"
    );
    assert!(hint.contains("original command and arguments"), "{hint}");
    assert!(!envelope
        .raw
        .to_string()
        .contains("dummy-private-child-argument"));
}

#[test]
fn small_schema() {
    let env = MusterEnv::new();
    let (out, envelope) = run(&env, &["schema", "--command", "secret.get"]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert!(out.stdout.len() < 3000, "{} bytes", out.stdout.len());
    let result = envelope.result();
    assert!(result.get("manifest_schema").is_none(), "{result}");
    let commands = result["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1, "{result}");
    assert_eq!(commands[0]["name"], "secret.get");
    assert!(commands[0]["params"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "reveal"));

    let (out, envelope) = run(&env, &["schema", "--command", "secret.ge"]);
    assert!(suggestion(&failure(out, &envelope, 2, "usage")).contains("secret.get"));
}

#[test]
fn documented_commands_match_clap() {
    let inline = regex::Regex::new(r"`(muster [^`\n]+)`").unwrap();
    let placeholders = regex::Regex::new(r"<[^>]+>|\.{3}").unwrap();
    let tokens = regex::Regex::new(r#""[^"]*"|'[^']*'|\S+"#).unwrap();
    let mut root = muster::cli::command();
    root.build();
    let mut problems = Vec::new();

    for doc in [
        include_str!("../assets/skills/muster/SKILL.md"),
        include_str!("../docs/agents/muster-for-agents.md"),
    ] {
        let commands = inline
            .captures_iter(doc)
            .map(|c| c.get(1).unwrap().as_str())
            .chain(doc.lines().filter(|line| line.starts_with("muster ")));
        for example in commands {
            let example_args = example
                .replace("<command>", "status")
                .replace(['[', ']'], "");
            let expanded = placeholders.replace_all(&example_args, "sample");
            let mut args = tokens.find_iter(&expanded).skip(1);
            let mut cmd = &root;
            let mut arguments_started = false;
            while let Some(token) = args.next() {
                let word = token.as_str();
                if word == "--" {
                    break;
                }
                if let Some(option) = word.strip_prefix("--") {
                    let (flag, inline_value) = option
                        .split_once('=')
                        .map_or((option, false), |(f, _)| (f, true));
                    if let Some(arg) = cmd.get_arguments().find(|arg| arg.get_long() == Some(flag))
                    {
                        if arg.get_action().takes_values() && !inline_value {
                            args.next();
                        }
                    } else {
                        problems.push(format!("{example}: unknown flag --{flag}"));
                    }
                } else if !arguments_started {
                    if let Some(sub) = cmd.find_subcommand(word) {
                        cmd = sub;
                    } else if cmd.get_positionals().next().is_some() {
                        arguments_started = true;
                    } else {
                        problems.push(format!("{example}: unresolved command at {word}"));
                        break;
                    }
                }
            }
            if cmd.is_subcommand_required_set() && cmd.get_name() != "muster" {
                problems.push(format!("{example}: incomplete command path"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
