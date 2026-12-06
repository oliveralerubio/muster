use crate::support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

use clap::Command as ClapCommand;
use regex::Regex;
use serde_json::Value;
use support::MusterEnv;

struct UiProc {
    child: Child,
}

impl Drop for UiProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn leaf_name(matches: &clap::ArgMatches) -> String {
    let mut parts = Vec::new();
    let mut cur = matches;
    while let Some((name, sub)) = cur.subcommand() {
        parts.push(name);
        cur = sub;
    }
    parts.join(".")
}

#[test]
fn coherent_naming_and_aliases() {
    let parser = muster::cli::command();

    let parse_leaf = |args: &[&str]| -> String {
        let mut full = vec!["muster"];
        full.extend_from_slice(args);
        let m = parser
            .clone()
            .try_get_matches_from(full)
            .unwrap_or_else(|e| panic!("failed to parse {args:?}: {e}"));
        leaf_name(&m)
    };

    // Group list uniformity + singular/plural + `ls`
    assert_eq!(parse_leaf(&["agents"]), "agents");
    assert_eq!(parse_leaf(&["agents", "list"]), "agents.list");
    assert_eq!(parse_leaf(&["agent", "list"]), "agents.list");
    assert_eq!(parse_leaf(&["agent", "ls"]), "agents.list");

    assert_eq!(parse_leaf(&["secrets", "ls"]), "secret.list");
    assert_eq!(parse_leaf(&["secret", "ls"]), "secret.list");
    assert_eq!(parse_leaf(&["skills", "ls"]), "skill.list");
    assert_eq!(parse_leaf(&["machines", "ls"]), "machine.list");
    assert_eq!(parse_leaf(&["members", "ls"]), "member.list");
    assert_eq!(parse_leaf(&["groups", "ls"]), "group.list");
    assert_eq!(parse_leaf(&["profiles", "ls"]), "profile.list");
    assert_eq!(parse_leaf(&["providers", "ls"]), "provider.list");
    assert_eq!(parse_leaf(&["connections", "ls"]), "connection.list");
    assert_eq!(parse_leaf(&["proposals", "ls"]), "proposal.list");
    assert_eq!(parse_leaf(&["mcp-servers", "ls"]), "mcp-server.list");
    assert_eq!(parse_leaf(&["remote-agents", "ls"]), "remote-agent.list");

    assert_eq!(
        parse_leaf(&["skill", "file", "list", "demo"]),
        "skill.file.list"
    );
    assert_eq!(
        parse_leaf(&["skill", "file", "ls", "demo"]),
        "skill.file.list"
    );

    assert_eq!(parse_leaf(&["cloud", "proposal"]), "cloud.proposals");
    assert_eq!(
        parse_leaf(&["cloud", "proposals", "list"]),
        "cloud.proposals.list"
    );
    assert_eq!(
        parse_leaf(&["cloud", "proposal", "list"]),
        "cloud.proposals.list"
    );

    // Consistent verb aliases across groups
    assert_eq!(parse_leaf(&["secret", "remove", "a/b"]), "secret.rm");
    assert_eq!(parse_leaf(&["secret", "delete", "a/b"]), "secret.rm");
    assert_eq!(parse_leaf(&["secret", "del", "a/b"]), "secret.rm");
    assert_eq!(parse_leaf(&["group", "add", "infra"]), "group.create");
    assert_eq!(parse_leaf(&["group", "new", "infra"]), "group.create");
    assert_eq!(
        parse_leaf(&[
            "proposal",
            "add",
            "--path",
            "muster.toml",
            "--contents",
            "x"
        ]),
        "proposal.create"
    );
    assert_eq!(
        parse_leaf(&["remote-agent", "rm", "bot"]),
        "remote-agent.revoke"
    );
    assert_eq!(
        parse_leaf(&["remote-agent", "delete", "bot"]),
        "remote-agent.revoke"
    );
    assert_eq!(parse_leaf(&["self", "upgrade"]), "self.update");
    assert_eq!(parse_leaf(&["skill", "upgrade", "--all"]), "skill.update");
    assert_eq!(parse_leaf(&["profile", "view", "dev"]), "profile.show");
    assert_eq!(parse_leaf(&["profile", "inspect", "dev"]), "profile.show");
    assert_eq!(
        parse_leaf(&["secret", "show", "native://a/b"]),
        "secret.get"
    );
    assert_eq!(parse_leaf(&["trust", "status"]), "trust.show");
    assert_eq!(parse_leaf(&["trust", "inspect"]), "trust.show");
    assert_eq!(
        parse_leaf(&["proposal", "approve", "id-1"]),
        "proposal.accept"
    );
    assert_eq!(parse_leaf(&["secret", "reject", "req-1"]), "secret.deny");

    // Flag aliases
    assert_eq!(
        parse_leaf(&["skill", "import", "my-skill", "--agent", "claude"]),
        "skill.import"
    );
    assert_eq!(
        parse_leaf(&[
            "skill",
            "file",
            "set",
            "demo",
            "--path",
            "a.md",
            "--contents",
            "hi"
        ]),
        "skill.file.set"
    );
    assert_eq!(
        parse_leaf(&[
            "proposal",
            "create",
            "--path",
            "muster.toml",
            "--content",
            "x"
        ]),
        "proposal.create"
    );
    assert_eq!(parse_leaf(&["ui", "--no-browser"]), "ui");
    assert_eq!(
        parse_leaf(&[
            "cloud",
            "login",
            "--endpoint",
            "https://c.example",
            "--no-open"
        ]),
        "cloud.login"
    );
    assert_eq!(
        parse_leaf(&["connection", "add", "github", "--no-open"]),
        "connection.add"
    );

    // Global short flags before and after subcommands, including shadowed `-y`
    for args in [
        &["-y", "-n", "-q", "trust", "resign"][..],
        &["trust", "resign", "-y", "-v"][..],
        &["-y", "sync", "--expect-signer", "SHA256:abc"][..],
    ] {
        let mut full = vec!["muster"];
        full.extend_from_slice(args);
        let m = parser
            .clone()
            .try_get_matches_from(full)
            .unwrap_or_else(|e| panic!("failed global short flags {args:?}: {e}"));
        assert!(m.get_flag("yes"), "{args:?}");
    }
}

#[test]
fn help_layout_examples_and_every_example_parses() {
    let mut root = muster::cli::command();
    let root_help = root.render_long_help().to_string();

    for expected in [
        "Core commands:",
        "Agents, skills & integrations:",
        "Secrets & trust:",
        "Fleet, team & cloud:",
        "Setup & utilities:",
        "Global options:",
        "Examples:",
    ] {
        assert!(
            root_help.contains(expected),
            "root --help missing `{expected}`:\n{root_help}"
        );
    }

    assert!(
        !root_help.contains("\nCommands:\n"),
        "root --help must not duplicate flat Commands section:\n{root_help}"
    );

    // Collect every command's long help text and verify formatting + examples
    let mut helps = vec![("muster".to_string(), root_help)];
    collect_subcommand_helps(&mut root, &["muster"], &mut helps);

    let mut problems = Vec::new();
    for (cmd_label, help_text) in &helps {
        if !help_text.contains("Examples:") {
            problems.push(format!("{cmd_label}: missing `Examples:` section"));
        }
        if help_text.matches("\nOptions:\n").count() > 1 {
            problems.push(format!("{cmd_label}: duplicate `Options:` heading"));
        }
        if cmd_label != "muster" {
            // If command-specific options exist, they must live under `Options:`
            // and never be mixed with global flags.
            if let Some((_, opt_block)) = help_text.split_once("\nOptions:\n") {
                let block = opt_block
                    .split("\nGlobal options:")
                    .next()
                    .unwrap_or(opt_block);
                for global in ["--config", "--format", "--quiet", "--verbose", "--dry-run"] {
                    if block.contains(global) {
                        problems.push(format!(
                            "{cmd_label}: global option {global} leaked into `Options:`"
                        ));
                    }
                }
            }
        }
        for example_cmd in extract_example_commands(help_text) {
            if let Err(err) = parse_shell_example(&example_cmd) {
                problems.push(format!(
                    "{cmd_label}: example `{example_cmd}` failed: {err}"
                ));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "help problems:\n{}",
        problems.join("\n")
    );
}

fn collect_subcommand_helps(cmd: &mut ClapCommand, path: &[&str], out: &mut Vec<(String, String)>) {
    let names: Vec<String> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .map(|s| s.get_name().to_owned())
        .collect();
    for name in names {
        let mut child_path = path.to_vec();
        child_path.push(&name);
        let sub = cmd.find_subcommand_mut(&name).expect("subcommand exists");
        let rendered = sub.render_long_help().to_string();
        out.push((child_path.join(" "), rendered));
        collect_subcommand_helps(sub, &child_path, out);
    }
}

fn extract_example_commands(help: &str) -> Vec<String> {
    let mut cmds = Vec::new();
    let Some((_, tail)) = help.split_once("Examples:") else {
        return cmds;
    };
    for raw in tail.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("Use 'muster") {
            continue;
        }
        // Handle `printf ... | muster ...`, `eval "$(muster ...)"`, or `muster ... | save ...`
        let cmd = if let Some((_, after_pipe)) = line.split_once("| muster ") {
            format!("muster {after_pipe}")
        } else if let Some((_, inside)) = line.split_once("\"$(") {
            inside.split(')').next().unwrap_or("").to_owned()
        } else if let Some((before_pipe, _)) = line.split_once(" | ") {
            before_pipe.to_owned()
        } else if let Some((before_redir, _)) = line.split_once(" > ") {
            before_redir.to_owned()
        } else {
            line.to_owned()
        };
        if cmd.starts_with("muster ") {
            cmds.push(cmd);
        }
    }
    cmds
}

fn parse_shell_example(example: &str) -> Result<(), String> {
    let sub_re = Regex::new(r"\$\([^)]+\)").unwrap();
    let clean = sub_re.replace_all(example, "sample");
    let tok_re = Regex::new(r#""[^"]*"|'[^']*'|\S+"#).unwrap();
    let tokens: Vec<String> = tok_re
        .find_iter(&clean)
        .map(|m| {
            let s = m.as_str();
            if (s.starts_with('"') && s.ends_with('"'))
                || (s.starts_with('\'') && s.ends_with('\''))
            {
                s[1..s.len() - 1].to_owned()
            } else {
                s.to_owned()
            }
        })
        .collect();
    muster::cli::command()
        .try_get_matches_from(tokens)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[test]
fn shell_completions_for_all_six_shells() {
    let env = MusterEnv::new();

    for shell in ["bash", "zsh", "fish", "powershell", "elvish", "nushell"] {
        let out = env.run(&["completion", shell]).output().unwrap();
        assert!(
            out.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let script = String::from_utf8_lossy(&out.stdout);
        assert!(!script.trim().is_empty(), "{shell} completion is empty");
        let expected_tokens: &[&str] = if shell == "fish" {
            &[
                "muster",
                "secret",
                "skill",
                "sync",
                "-l format",
                "-l config",
            ]
        } else {
            &["muster", "secret", "skill", "sync", "--format", "--config"]
        };
        for expected in expected_tokens {
            assert!(
                script.contains(expected),
                "{shell} completion missing `{expected}`"
            );
        }

        if shell == "bash" {
            let mut bash = Command::new("bash")
                .arg("-n")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("run bash -n");
            bash.stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let check = bash.wait_with_output().unwrap();
            assert!(
                check.status.success(),
                "bash -n failed: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }

        if shell == "nushell" {
            assert!(
                script.contains("export extern \"muster\"")
                    && script.contains("export extern \"muster cloud proposals resolve\""),
                "nushell script missing externs"
            );
            assert_eq!(
                script.matches("def \"nu-complete muster format\"").count(),
                1,
                "nushell script should emit global format completer once"
            );
            assert!(
                script.matches("def \"nu-complete").count() <= 5,
                "nushell script emitted too many duplicate completers"
            );
        }

        let (j_out, envelope) = env.run_json(&["completion", shell, "--format", "json"]);
        assert!(j_out.status.success(), "{shell}: {}", envelope.raw);
        assert_eq!(envelope.command(), "completion");
        assert!(envelope.ok());
        assert_eq!(envelope.result()["shell"], shell);
        assert!(!envelope.result()["script"].as_str().unwrap().is_empty());
        assert!(!envelope.result()["install_hint"]
            .as_str()
            .unwrap()
            .is_empty());
    }

    // `gh` `-s` flag and `uv` alias compatibility
    env.run(&["completion", "-s", "zsh"]).assert().success();
    env.run(&["completions", "fish"]).assert().success();
    env.run(&["generate-shell-completion", "bash"])
        .assert()
        .success();
}

#[test]
fn format_json_uniform_envelope_across_commands_and_groups() {
    let env = MusterEnv::new();

    // Every registered command (except passthrough `secret.exec` and stdio `mcp`)
    // emits one valid Envelope on `--format json` usage error, with a complete,
    // non-truncated error message.
    for spec in muster::registry::COMMANDS {
        if matches!(spec.name, "secret.exec" | "mcp") {
            continue;
        }
        let mut args: Vec<&str> = vec!["--format", "json"];
        args.extend(spec.name.split('.'));
        args.push("--__nonexistent_flag_probe");
        let (out, envelope) = env.run_json(&args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{}: {}",
            spec.name,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(envelope.schema_version(), 1);
        assert_eq!(envelope.command(), spec.name);
        assert!(!envelope.ok());
        assert_eq!(envelope.result(), &Value::Null);
        let diags = envelope.diagnostics().as_array().unwrap();
        assert_eq!(diags.len(), 1, "{}", envelope.raw);
        let msg = diags[0]["message"].as_str().unwrap();
        assert!(
            !msg.is_empty() && !msg.ends_with(':'),
            "{}: {msg}",
            spec.name
        );
    }

    // Every command group reports a clear `requires a subcommand` message in JSON mode.
    let mut groups: BTreeSet<String> = BTreeSet::new();
    for spec in muster::registry::COMMANDS {
        let parts: Vec<&str> = spec.name.split('.').collect();
        if parts.len() >= 2 && parts[0] != "agents" && parts[..2] != ["cloud", "proposals"] {
            groups.insert(parts[0].to_owned());
        }
    }
    groups.insert("skill.file".to_owned());
    for group in groups {
        let mut args = vec!["--format", "json"];
        let parts: Vec<&str> = group.split('.').collect();
        args.extend(parts);
        let (out, envelope) = env.run_json(&args);
        assert_eq!(out.status.code(), Some(2), "{group}");
        assert_eq!(envelope.command(), group);
        let diag = &envelope.diagnostics()[0];
        let msg = diag["message"].as_str().unwrap();
        assert!(
            msg.contains("requires a subcommand"),
            "{group}: message was `{msg}` instead of requires a subcommand"
        );
        assert!(
            diag["suggestion"]
                .as_str()
                .unwrap()
                .contains("Subcommands:"),
            "{group}: missing subcommands hint"
        );
    }

    // `mcp` HTTP-only error honors `--format json`
    let (out, envelope) = env.run_json(&[
        "--format",
        "json",
        "mcp",
        "--allow-origin",
        "https://a.test",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(envelope.command(), "mcp");
    assert!(!envelope.ok());
    assert_eq!(envelope.diagnostics()[0]["code"], "usage");

    // `version --format json`
    let (out, envelope) = env.run_json(&["version", "--format", "json"]);
    assert!(out.status.success());
    assert_eq!(envelope.command(), "version");
    assert_eq!(envelope.result()["version"], env!("CARGO_PKG_VERSION"));

    // `agents list --format json`
    let (out, envelope) = env.run_json(&["agents", "list", "--format", "json"]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.command(), "agents.list");
    assert!(envelope.ok());

    // `ui --format json` emits ONE standard Envelope on startup AND ONE on handoff
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("muster"));
    cmd.args(["ui", "--no-open", "--port", "0", "--format", "json"])
        .env("HOME", env.home.path())
        .env("XDG_CONFIG_HOME", env.home.path().join(".config"))
        .env("XDG_STATE_HOME", env.home.path().join(".local/state"))
        .env("XDG_DATA_HOME", env.home.path().join(".local/share"))
        .env("XDG_CACHE_HOME", env.home.path().join(".cache"))
        .env("PATH", env.path_var())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, _) in std::env::vars() {
        if k.starts_with("MUSTER_") {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd.spawn().expect("spawn muster ui --format json");
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let _proc = UiProc { child };
    let start_env: Value =
        serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("invalid UI JSON {e}: {line}"));
    assert_eq!(start_env["schema_version"], 1);
    assert_eq!(start_env["command"], "ui");
    assert_eq!(start_env["ok"], true);
    assert_eq!(start_env["result"]["handoff"], false);
    let port = start_env["result"]["port"].as_u64().unwrap();

    // Second invocation hands off a fresh login as ONE standard Envelope
    let (h_out, h_env) = env.run_json(&[
        "ui",
        "--no-open",
        "--port",
        &port.to_string(),
        "--format",
        "json",
    ]);
    assert!(h_out.status.success(), "{}", h_env.raw);
    assert_eq!(h_env.command(), "ui");
    assert!(h_env.ok());
    assert_eq!(h_env.result()["handoff"], true);
    assert_eq!(h_env.result()["port"], port);
}

#[test]
fn did_you_mean_suggestions_text_and_json() {
    let env = MusterEnv::new();

    let cases: &[(&[&str], &[&str])] = &[
        // Subcommand typos
        (&["snyc"], &["sync"]),
        (&["secret", "alow", "x"], &["allow"]),
        (&["compl"], &["completion"]),
        // Transposed verb-noun
        (&["add", "secret"], &["muster secret add"]),
        (&["list", "secrets"], &["muster secret list"]),
        (&["rm", "skill"], &["muster skill rm"]),
        (&["show", "trust"], &["muster trust show"]),
        // Nested command invoked directly at root
        (&["login"], &["muster cloud login", "muster provider login"]),
        (&["rotate"], &["muster secret rotate"]),
        (&["update"], &["muster self update", "muster skill update"]),
        (&["install"], &["muster agents install"]),
        // Cross-CLI habit flags
        (&["status", "--json"], &["--format json"]),
        (&["status", "--output", "json"], &["--format"]),
        (&["sync", "--force"], &["--yes"]),
        (&["sync", "--dry"], &["--dry-run"]),
        (&["status", "--silent"], &["--quiet"]),
        (&["status", "--debug"], &["--verbose"]),
        (&["status", "--no-color"], &["NO_COLOR=1"]),
        // Flag typos
        (&["sync", "--pul"], &["--pull"]),
        (&["status", "--formt", "json"], &["--format"]),
        // Enum / shell value typos
        (&["completion", "pwsh"], &["powershell"]),
        (&["completion", "nu"], &["nushell"]),
    ];

    for (args, expected_fragments) in cases {
        let out = env.run(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for frag in *expected_fragments {
            assert!(
                stderr.contains(frag),
                "text stderr for {args:?} missing `{frag}`:\n{stderr}"
            );
        }

        let mut json_args = vec!["--format", "json"];
        json_args.extend_from_slice(args);
        let (j_out, envelope) = env.run_json(&json_args);
        assert_eq!(j_out.status.code(), Some(2), "{json_args:?}");
        let suggestion = envelope.diagnostics()[0]["suggestion"]
            .as_str()
            .unwrap_or_default();
        for frag in *expected_fragments {
            assert!(
                suggestion.contains(frag),
                "json suggestion for {json_args:?} missing `{frag}`:\n{suggestion}"
            );
        }
    }

    // Enum value typo via MUSTER_FORMAT=json (since `--format` is single-use)
    let out = env.run(&["--format", "jsn", "status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("json"));
    let mut cmd = env.run(&["--format", "jsn", "status"]);
    cmd.env("MUSTER_FORMAT", "json");
    let (j_out, envelope) = support::json(cmd);
    assert_eq!(j_out.status.code(), Some(2));
    assert!(envelope.diagnostics()[0]["suggestion"]
        .as_str()
        .unwrap_or_default()
        .contains("json"));

    // Runtime agent-ID typo suggestion
    env.run(&["init", "--yes", "--machine", "box"])
        .assert()
        .success();
    let (out, envelope) = env.run_json(&[
        "--format",
        "json",
        "secret",
        "get",
        "native://a/b",
        "--agent",
        "claud",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(envelope.diagnostics()[0]["code"], "unknown_agent_id");
    let suggestion = envelope.diagnostics()[0]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("Did you mean 'claude'?"),
        "{suggestion}"
    );
    assert!(suggestion.contains("claude, codex"), "{suggestion}");
}
