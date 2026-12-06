use crate::support;

use assert_cmd::Command as TestCommand;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use support::MusterEnv;

const REFERENCE: &str = "native://app/demo";
const CLAUDE_MCP: &str = ".claude.json";
const ALL_AGENTS: &[&str] = &["claude", "codex", "opencode", "antigravity", "pi", "hermes"];

#[test]
fn cli_preserves_argument_boundaries_and_runtime_opt_in() {
    let env = init();
    let add = ["mcp-server", "add", "demo", "--command", "sh"];
    let created = ok(
        &env,
        &[
            &add[..],
            &[
                "--args",
                "-c,printf '%s' 'a,b'",
                "--args",
                "literal,comma",
                "--args=--flag,comma",
                "--env",
                "TOKEN=native://app/demo",
                "--runtime-secrets",
                "--yes",
            ],
        ]
        .concat(),
    );
    assert_eq!(
        created.result()["server"]["args"],
        json!(["-c", "printf '%s' 'a,b'", "literal,comma", "--flag,comma",])
    );
    assert_eq!(created.result()["server"]["runtime_secrets"], true);

    let refused = env
        .run(&[&add[..], &["--args", "--dry-run", "--yes"]].concat())
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    let listed = ok(&env, &["mcp-server", "list"]);
    assert_eq!(
        listed.result()["servers"][0]["server"],
        created.result()["server"]
    );

    let replaced = ok(&env, &[&add[..], &["--yes"]].concat());
    assert_eq!(replaced.result()["server"]["runtime_secrets"], true);
    let disabled = ok(
        &env,
        &[&add[..], &["--no-runtime-secrets", "--yes"]].concat(),
    );
    assert!(disabled.result()["server"].get("runtime_secrets").is_none());
}

fn init() -> MusterEnv {
    let env = MusterEnv::new();
    ok(&env, &["init", "--yes", "--machine", "laptop"]);
    env
}

fn ok(env: &MusterEnv, args: &[&str]) -> support::Envelope {
    let (out, envelope) = env.run_json(&[args, &["--format", "json"]].concat());
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    envelope
}

fn seed(env: &MusterEnv, allow: &[&str]) -> String {
    let path = env.path();
    let marker = format!(
        "runtime-test-{}",
        path.file_name().unwrap().to_string_lossy()
    );
    let mut args = vec!["secret", "add", "app/demo", "--value-stdin", "--yes"];
    for agent in allow {
        args.extend(["--allow", agent]);
    }
    let out = env
        .run(&args)
        .write_stdin(marker.as_bytes())
        .output()
        .unwrap();
    no_output_secret(&out, &marker);
    assert!(out.status.success());
    marker
}

fn configure(env: &MusterEnv, toml: &str) {
    let path = env.config_dir().join("muster.toml");
    let mut manifest = fs::read_to_string(&path).unwrap();
    manifest.push_str(toml);
    fs::write(path, manifest).unwrap();
    ok(env, &["trust", "resign", "--yes"]);
}

fn add_stdio(env: &MusterEnv, command: &str, runtime: bool) {
    let mut args = vec![
        "mcp-server",
        "add",
        "demo",
        "--command",
        command,
        "--env",
        "GITHUB_TOKEN=native://app/demo",
        "--env",
        "MODE=stdio",
        "--yes",
    ];
    if runtime {
        args.push("--runtime-secrets");
    }
    ok(env, &args);
}

fn apply(env: &MusterEnv, marker: &str) -> support::Envelope {
    let (out, envelope) = env.run_json(&["agents", "apply", "--yes", "--format", "json"]);
    no_output_secret(&out, marker);
    assert!(out.status.success(), "{}", envelope.raw);
    envelope
}

fn diagnostic(envelope: &support::Envelope, code: &str) -> Option<Value> {
    envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["code"] == code)
        .cloned()
}

fn no_output_secret(out: &Output, marker: &str) {
    for bytes in [&out.stdout, &out.stderr] {
        assert!(
            !String::from_utf8_lossy(bytes).contains(marker),
            "secret leaked in command output"
        );
    }
}

fn no_file_secret(dir: &Path, marker: &str) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            no_file_secret(&entry.path(), marker);
        } else if kind.is_file() {
            let bytes = fs::read(entry.path()).unwrap();
            assert!(
                !String::from_utf8_lossy(&bytes).contains(marker),
                "secret leaked in {}",
                entry.path().display()
            );
        }
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn argv(server: &Value) -> Vec<&str> {
    server["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect()
}

fn wrapper_command(env: &MusterEnv, server: &Value) -> Command {
    let binary = Path::new(env!("CARGO_BIN_EXE_muster"));
    let link = env.bin.join("muster");
    if !link.exists() {
        std::os::unix::fs::symlink(binary, &link).unwrap();
    }

    let mut command = Command::new(env.bin.join(server["command"].as_str().unwrap()));
    command.args(argv(server));
    let template = env.run(&[]);
    for (name, value) in template.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        } else {
            command.env_remove(name);
        }
    }
    if let Some(vars) = server["env"].as_object() {
        command.envs(
            vars.iter()
                .map(|(key, value)| (key, value.as_str().unwrap())),
        );
    }
    command
}

fn capture(command: Command) -> Output {
    let program = Path::new(command.get_program()).to_path_buf();
    TestCommand::from_std(command)
        .timeout(Duration::from_secs(10))
        .output()
        .unwrap_or_else(|e| {
            let target = std::fs::read_link(&program).ok();
            panic!(
                "spawn {}: {e} (link target {target:?}, target exists: {})",
                program.display(),
                target.as_deref().is_some_and(Path::exists)
            )
        })
}

fn assert_wrapper(args: &[&str], agent: &str, config_dir: &Path, program: &str) {
    assert_eq!(
        args,
        [
            "secret",
            "exec",
            "--config",
            config_dir.to_str().unwrap(),
            "--agent",
            agent,
            "--env",
            "GITHUB_TOKEN=native://app/demo",
            "--",
            program,
        ]
    );
}

#[test]
fn all_adapters_write_references_in_wrapper_args_and_keep_plain_environment() {
    let env = init();
    let marker = seed(&env, ALL_AGENTS);
    configure(&env, &format!("\n[agents]\nenabled = {ALL_AGENTS:?}\n"));
    add_stdio(&env, "demo-mcp", true);

    let apply = apply(&env, &marker);
    assert!(diagnostic(&apply, "secret_not_allowed_for_agent").is_none());
    no_file_secret(&env.path(), &marker);

    for (agent, path, key) in [
        ("claude", CLAUDE_MCP, "mcpServers"),
        (
            "antigravity",
            ".gemini/config/mcp_config.json",
            "mcpServers",
        ),
        ("pi", ".pi/agent/mcp.json", "mcpServers"),
        ("opencode", ".config/opencode/opencode.json", "mcp"),
    ] {
        let native = read_json(&env.path().join(path));
        let server = &native[key]["demo"];
        if agent == "opencode" {
            let command: Vec<_> = server["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part.as_str().unwrap())
                .collect();
            assert_eq!(command[0], "muster");
            assert_wrapper(&command[1..], agent, &env.config_dir(), "demo-mcp");
            assert_eq!(server["environment"], json!({"MODE": "stdio"}));
        } else {
            assert_eq!(server["command"], "muster");
            assert_wrapper(&argv(server), agent, &env.config_dir(), "demo-mcp");
            assert_eq!(server["env"], json!({"MODE": "stdio"}));
        }
    }
    let codex = fs::read_to_string(env.path().join(".codex/config.toml")).unwrap();
    let codex: toml::Value = toml::from_str(&codex).unwrap();
    let server = &codex["mcp_servers"]["demo"];
    assert_eq!(server["command"].as_str(), Some("muster"));
    let args: Vec<_> = server["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_wrapper(&args, "codex", &env.config_dir(), "demo-mcp");
    assert_eq!(server["env"]["MODE"].as_str(), Some("stdio"));
    assert!(server["env"].get("GITHUB_TOKEN").is_none());

    let hermes = fs::read_to_string(env.path().join(".hermes/config.yaml")).unwrap();
    let hermes = yaml_rust2::YamlLoader::load_from_str(&hermes).unwrap();
    let server = &hermes[0]["mcp_servers"]["demo"];
    assert_eq!(server["command"].as_str(), Some("muster"));
    let args: Vec<_> = server["args"]
        .as_vec()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_wrapper(&args, "hermes", &env.config_dir(), "demo-mcp");
    assert_eq!(server["env"]["MODE"].as_str(), Some("stdio"));
    assert!(server["env"]["GITHUB_TOKEN"].is_badvalue());

    for args in [&["plan", "--explain"][..], &["effective"][..]] {
        let (out, envelope) = env.run_json(&[args, &["--format", "json"]].concat());
        no_output_secret(&out, &marker);
        assert!(out.status.success(), "{}", envelope.raw);
        if args[0] == "effective" {
            let demo = &envelope.result()["mcp"][0];
            assert_eq!(demo["runtime_secrets"], true);
            for agent in ALL_AGENTS {
                assert_eq!(demo["adapters"][*agent]["state"], "in_sync", "{agent}");
            }
        }
    }
}

#[test]
fn rendered_wrapper_streams_requests_before_stdin_closes_and_propagates_exit() {
    let env = init();
    let marker = seed(&env, &["claude"]);
    configure(&env, "\n[agents]\nenabled = ['claude']\n");
    let mut digest = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    digest
        .stdin
        .take()
        .unwrap()
        .write_all(marker.as_bytes())
        .unwrap();
    let digest = digest.wait_with_output().unwrap();
    assert!(digest.status.success());
    let digest = String::from_utf8(digest.stdout).unwrap();
    env.fake_exe(
        "echo-mcp",
        &format!(
            r#"[ "$MODE" = stdio ] || exit 41
[ "$(printf '%s' "$GITHUB_TOKEN" | git hash-object --stdin)" = '{}' ] || exit 42
id=1
while IFS= read -r line; do
    [ -n "$line" ] || exit 43
    printf '{{"jsonrpc":"2.0","id":%s,"result":"ok"}}\n' "$id"
    id=$((id + 1))
done
printf '%s\n' 'server stopped' >&2
exit 17"#,
            digest.trim()
        ),
    );
    add_stdio(&env, "echo-mcp", true);
    apply(&env, &marker);

    let native = read_json(&env.path().join(CLAUDE_MCP));
    let mut child = wrapper_command(&env, &native["mcpServers"]["demo"])
        .env("MUSTER_FORMAT", "json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in stdout.lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    for id in [1, 2] {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": "echo"}).to_string();
        writeln!(stdin, "{request}").unwrap();
        let result = receive.recv_timeout(Duration::from_secs(10));
        if result.is_err() {
            let _ = child.kill();
            child.wait().unwrap();
            reader.join().unwrap();
            panic!("MCP response did not arrive while stdin was open");
        }
        let line = result.unwrap();
        assert!(!line.contains(&marker), "secret leaked on stdout");
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"jsonrpc": "2.0", "id": id, "result": "ok"})
        );
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    reader.join().unwrap();
    no_output_secret(&output, &marker);
    assert_eq!(output.status.code(), Some(17));
    assert_eq!(output.stderr, b"server stopped\n");
    assert!(receive.try_recv().is_err(), "unexpected extra stdout");
    let audit = fs::read_to_string(env.path().join(".local/state/muster/history.jsonl")).unwrap();
    assert!(audit.contains("secret.exec"));
    assert!(audit.contains(REFERENCE));
    no_file_secret(&env.path(), &marker);
}

#[test]
fn runtime_secret_stays_out_of_config_and_cannot_run_without_allow() {
    let env = init();
    let marker = seed(&env, &[]);
    configure(&env, "\n[agents]\nenabled = ['claude']\n");
    add_stdio(&env, "demo-mcp", true);

    let result = apply(&env, &marker);
    let denied = diagnostic(&result, "secret_not_allowed_for_agent").unwrap();
    assert_eq!(denied["severity"], "warning");
    let native = read_json(&env.path().join(CLAUDE_MCP));
    let server = &native["mcpServers"]["demo"];
    assert_eq!(server["command"], "demo-mcp");
    assert!(server["args"].is_null());
    assert_eq!(server["env"], json!({"MODE": "stdio"}));

    let out = env
        .run(&[
            "secret",
            "exec",
            "--format",
            "json",
            "--agent",
            "claude",
            "--env",
            "GITHUB_TOKEN=native://app/demo",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("secret_not_allowed_for_agent"));
    no_output_secret(&out, &marker);
    no_file_secret(&env.path(), &marker);
}

#[test]
fn exec_requires_a_declared_or_detected_agent() {
    let env = init();
    let marker = seed(&env, &["claude"]);
    let args = [
        "secret",
        "exec",
        "--env",
        "GITHUB_TOKEN=native://app/demo",
        "--",
        "sh",
        "-c",
        "test -n \"$GITHUB_TOKEN\"",
    ];
    let unnamed = env.run(&args).output().unwrap();
    no_output_secret(&unnamed, &marker);
    assert_eq!(unnamed.status.code(), Some(5));
    assert!(unnamed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unnamed.stderr).contains("secret_policy_requires_agent"));

    let inferred = env.run(&args).env("CLAUDECODE", "1").output().unwrap();
    no_output_secret(&inferred, &marker);
    assert!(inferred.status.success());
    assert!(inferred.stdout.is_empty());
    assert!(String::from_utf8_lossy(&inferred.stderr).contains("secret_agent_inferred"));
}

#[test]
fn apply_and_doctor_report_runtime_bindings_that_exec_cannot_inject() {
    let env = init();
    let marker = seed(&env, &["claude"]);
    configure(
        &env,
        r#"
[agents]
enabled = ["claude"]

[mcp.demo]
command = "demo-mcp"
runtime_secrets = true
env = { "BAD-NAME" = "native://app/demo", PATH = "native://app/demo" }
"#,
    );
    let applied = apply(&env, &marker);
    let doctor = ok(&env, &["doctor", "--offline"]);
    for result in [applied, doctor] {
        let warnings: Vec<_> = result
            .diagnostics()
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["code"] == "mcp_runtime_secret_binding_invalid")
            .collect();
        assert_eq!(warnings.len(), 2);
        assert!(warnings
            .iter()
            .all(|item| item["severity"] == "warning" && item["path"] == "mcp.demo"));
    }
    let native = read_json(&env.path().join(CLAUDE_MCP));
    let demo = &native["mcpServers"]["demo"];
    assert_eq!(demo["command"], "demo-mcp");
    assert!(demo["args"].is_null());
    assert!(demo["env"].is_null());
    no_file_secret(&env.path(), &marker);
}

fn approval(env: &MusterEnv, references: &[&str], project: Option<&str>) -> (String, String) {
    let requests = ok(env, &["secret", "requests"]);
    let pending = requests.result().as_array().unwrap();
    assert_eq!(pending.len(), 1);
    let reference = pending[0]["reference"].as_str().unwrap();
    assert!(
        references.contains(&reference),
        "unexpected request for {reference}"
    );
    assert_eq!(pending[0]["agent"], "claude");
    assert_eq!(pending[0]["project"].as_str(), project);

    let state = env.path().join(".local/state/muster");
    let mut store = muster::secret_leases::Store::open(&state).unwrap();
    let lease = store
        .approve(
            &state,
            pending[0]["id"].as_str().unwrap(),
            None,
            "test-operator",
            &env.config_dir(),
        )
        .unwrap();
    (lease.id, reference.into())
}

fn assert_approval_required(out: &Output, marker: &str) {
    no_output_secret(out, marker);
    assert_eq!(out.status.code(), Some(5));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("secret_approval_required"));
}

#[test]
fn launch_requires_all_leases_and_dry_run_only_checks_policy() {
    let env = init();
    let marker = seed(&env, &[]);
    configure(
        &env,
        r#"
[agents]
enabled = ["claude"]

[secrets."native://app/demo"]
allow = ["claude"]
approval = "each"

[secrets."env://RUNTIME_SECOND"]
allow = ["claude"]
approval = "each"

[mcp.demo]
command = "sh"
args = ["-c", "test -n \"$GITHUB_TOKEN\" && test \"$SECOND\" = enabled"]
runtime_secrets = true
env = { GITHUB_TOKEN = "native://app/demo", SECOND = "env://RUNTIME_SECOND" }
"#,
    );
    let result = apply(&env, &marker);
    assert!(diagnostic(&result, "secret_not_found").is_none());
    let native = read_json(&env.path().join(CLAUDE_MCP));
    let launch = || wrapper_command(&env, &native["mcpServers"]["demo"]);
    no_file_secret(&env.path(), &marker);

    let dry = env
        .run(&[
            "secret",
            "exec",
            "--dry-run",
            "--agent",
            "claude",
            "--env",
            "SECOND=env://RUNTIME_SECOND",
            "--",
            "false",
        ])
        .env_remove("RUNTIME_SECOND")
        .output()
        .unwrap();
    assert!(dry.status.success());
    assert!(dry.stdout.is_empty());
    assert_eq!(ok(&env, &["secret", "requests"]).result(), &json!([]));

    assert_approval_required(&capture(launch()), &marker);
    let references = [REFERENCE, "env://RUNTIME_SECOND"];
    let (lease_id, first) = approval(&env, &references, None);
    assert_approval_required(&capture(launch()), &marker);
    let remaining = references
        .into_iter()
        .find(|reference| *reference != first)
        .unwrap();
    approval(&env, &[remaining], None);

    let mut command = launch();
    command.env("RUNTIME_SECOND", "enabled");
    let allowed = capture(command);
    no_output_secret(&allowed, &marker);
    assert!(allowed.status.success());
    assert!(allowed.stdout.is_empty());

    ok(&env, &["secret", "revoke", &lease_id, "--yes"]);
    assert_approval_required(&capture(launch()), &marker);
    no_file_secret(&env.path(), &marker);
}

#[test]
fn project_policy_and_lease_are_scoped_and_project_manifest_cannot_grant() {
    let env = init();
    let marker = seed(&env, &[]);
    configure(
        &env,
        r#"
[agents]
enabled = ["claude"]

[secrets."native://app/demo"]
allow = ["claude@work"]
approval = "each"
"#,
    );
    let project = env.path().join("work");
    fs::create_dir_all(project.join(".muster")).unwrap();
    fs::write(
        project.join(".muster/muster.toml"),
        r#"version = 1
[secrets."env://UNTRUSTED"]
allow = ["claude@work"]

[mcp.demo]
command = "sh"
args = ["-c", "test -n \"$GITHUB_TOKEN\" && test -z \"$UNTRUSTED_TOKEN\""]
runtime_secrets = true
env = { GITHUB_TOKEN = "native://app/demo", UNTRUSTED_TOKEN = "env://UNTRUSTED" }
"#,
    )
    .unwrap();
    let (_, synced) = env.run_json(&[
        "sync",
        "--project",
        project.to_str().unwrap(),
        "--yes",
        "--format",
        "json",
    ]);
    assert!(synced.ok(), "{}", synced.raw);
    assert!(diagnostic(&synced, "secret_not_allowed_for_agent").is_some());
    let native = read_json(&project.join(".mcp.json"));
    let server = &native["mcpServers"]["demo"];
    let args = argv(server);
    assert!(args.windows(2).any(|pair| pair == ["--project", "work"]));
    assert!(!args
        .windows(2)
        .any(|pair| pair[0] == "--env" && pair[1].contains("UNTRUSTED")));
    let launch = || {
        let mut cmd = wrapper_command(&env, server);
        cmd.current_dir(&project);
        capture(cmd)
    };

    assert_approval_required(&launch(), &marker);
    approval(&env, &[REFERENCE], Some("work"));
    assert!(launch().status.success());

    let scoped = env
        .run(&[
            "secret",
            "exec",
            "--agent",
            "claude",
            "--project",
            "other",
            "--env",
            "GITHUB_TOKEN=native://app/demo",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(scoped.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&scoped.stderr).contains("secret_not_allowed_for_agent"));
    no_output_secret(&scoped, &marker);
    no_file_secret(&env.path(), &marker);
}

#[test]
fn migration_replaces_native_plaintext_and_keeps_it_out_of_reports() {
    let env = init();
    let marker = seed(&env, &["claude"]);
    configure(&env, "\n[agents]\nenabled = ['claude']\n");
    add_stdio(&env, "demo-mcp", false);
    apply(&env, &marker);
    let native_path = env.path().join(CLAUDE_MCP);
    assert!(fs::read_to_string(&native_path).unwrap().contains(&marker));

    let warning = diagnostic(&ok(&env, &["doctor", "--offline"]), "mcp_plaintext_secret").unwrap();
    assert_eq!(warning["severity"], "info");
    assert_eq!(warning["path"], "mcp.demo");
    assert!(warning["suggestion"]
        .as_str()
        .unwrap()
        .contains("mcp.demo.runtime_secrets = true"));
    add_stdio(&env, "demo-mcp", true);
    for args in [&["plan", "--explain"][..], &["effective"][..]] {
        let (out, _) = env.run_json(&[args, &["--format", "json"]].concat());
        no_output_secret(&out, &marker);
        assert!(out.status.success());
    }
    apply(&env, &marker);
    assert!(!fs::read_to_string(&native_path).unwrap().contains(&marker));
    assert_eq!(
        read_json(&native_path)["mcpServers"]["demo"]["command"],
        "muster"
    );
    assert!(diagnostic(&ok(&env, &["doctor", "--offline"]), "mcp_plaintext_secret").is_none());
}

#[test]
fn remote_runtime_option_warns_and_plain_stdio_keeps_original_command() {
    let env = init();
    configure(
        &env,
        r#"
[agents]
enabled = ["claude"]

[mcp.remote]
url = "https://example.invalid/mcp"
runtime_secrets = true
headers = { "X-Test" = "keep" }

[mcp.plain]
command = "plain-mcp"
args = ["--one", "a,b"]
runtime_secrets = true
env = { MODE = "stdio" }
"#,
    );
    let result = ok(&env, &["agents", "apply", "--yes"]);
    let warning = diagnostic(&result, "mcp_runtime_secrets_unsupported").unwrap();
    assert_eq!(warning["severity"], "warning");
    assert_eq!(warning["path"], "mcp.remote");
    let native = read_json(&env.path().join(CLAUDE_MCP));
    assert_eq!(
        native["mcpServers"]["remote"]["url"],
        "https://example.invalid/mcp"
    );
    assert_eq!(native["mcpServers"]["remote"]["headers"]["X-Test"], "keep");
    assert_eq!(native["mcpServers"]["plain"]["command"], "plain-mcp");
    assert_eq!(
        native["mcpServers"]["plain"]["args"],
        json!(["--one", "a,b"])
    );
}
