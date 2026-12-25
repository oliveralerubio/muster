//! Vendor CLIs run as fake executables on an isolated PATH, without credentials
//! or network access. Exercise the public CLI and doctor diagnostics.
use crate::support;

use std::process::Output;
use support::{Envelope, MusterEnv};

const VALUE: &str = "fake-provider-value-71d2\nsecond line\n";
const PROVIDERS: [(&str, &str); 2] = [
    ("doppler", "doppler://backend/prd/API_KEY"),
    ("infisical", "infisical://project-id/prod/API_KEY"),
];

fn machine() -> MusterEnv {
    let env = MusterEnv::new();
    env.link_system_exe("git");
    env.run_isolated(&["--format", "json", "init", "--yes"])
        .assert()
        .success();
    env
}

fn run(env: &MusterEnv, args: &[&str]) -> (Output, Envelope) {
    let mut cmd = env.run_isolated(args);
    cmd.env("TEST_PROVIDER_VALUE", VALUE).env(
        "TEST_PROVIDER_JSON",
        serde_json::json!([{ "secretKey": "API_KEY", "secretValue": VALUE }]).to_string(),
    );
    support::json(cmd)
}

fn assert_private(output: &Output) {
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("fake-provider-value-71d2"));
    }
}

fn assert_no_persisted_values(path: &std::path::Path) {
    for entry in std::fs::read_dir(path).expect("read temporary machine") {
        let path = entry.unwrap().path();
        if path.is_symlink() {
            continue;
        }
        if path.is_dir() {
            assert_no_persisted_values(&path);
        } else {
            let data = std::fs::read(path).expect("read temporary file");
            assert!(!String::from_utf8_lossy(&data).contains("fake-provider-value-71d2"));
        }
    }
}

#[test]
fn resolves_single_secrets_with_explicit_scope_and_no_logging_or_history() {
    let cases = [
        (
            "doppler",
            "doppler://backend/prd/API_KEY",
            "secrets get API_KEY --project backend --config prd --plain",
            "printf '%s\\n' \"$TEST_PROVIDER_VALUE\"",
        ),
        (
            "infisical",
            "infisical://project-id/prod/API_KEY",
            "sm secrets get API_KEY --projectId project-id --env prod --path / --output json --silent",
            r#"printf '%s' "$TEST_PROVIDER_JSON""#,
        ),
        (
            "infisical",
            "infisical://project-id/prod/team/backend/API_KEY",
            "sm secrets get API_KEY --projectId project-id --env prod --path /team/backend --output json --silent",
            r#"printf '%s' "$TEST_PROVIDER_JSON""#,
        ),
    ];
    for (binary, reference, expected, value_script) in cases {
        let env = machine();
        // Compare every argument, including its boundary. Values and tokens
        // cannot accidentally become arguments without failing this shim.
        let args = expected
            .split(' ')
            .map(|arg| format!("[ \"$1\" = '{arg}' ] || exit 91\nshift\n"))
            .collect::<String>();
        env.fake_exe(
            binary,
            &format!("{args}[ $# -eq 0 ] || exit 92\n{value_script}"),
        );
        let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
        assert!(out.status.success(), "{}", envelope.raw);
        assert_eq!(envelope.result()["resolved"], true);
        assert_private(&out);

        // Explicit reveal is the sole opt-in value output; validate exact
        // multiline bytes, including a trailing newline, without logging them.
        let (out, envelope) = run(
            &env,
            &[
                "--format", "json", "secret", "get", reference, "--reveal", "--yes",
            ],
        );
        assert!(out.status.success());
        assert!(envelope.result().as_str() == Some(VALUE));
        assert!(out.stderr.is_empty());
        assert_no_persisted_values(&env.path());
        let history = std::process::Command::new("git")
            .arg("-C")
            .arg(env.config_dir())
            .args(["log", "--all", "-p"])
            .output()
            .expect("git history");
        assert!(history.status.success());
        assert_private(&history);
    }
}

#[test]
fn missing_clis_report_installation_errors() {
    for (binary, reference) in PROVIDERS {
        let env = machine();
        let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
        assert_eq!(out.status.code(), Some(4));
        assert_eq!(envelope.diagnostics()[0]["code"], "provider_unavailable");
        let message = envelope.diagnostics()[0]["message"].as_str().unwrap();
        assert!(message.contains(binary) && message.contains("PATH"));
        assert_private(&out);
    }
}

#[test]
fn vendor_failures_are_typed_and_never_echo_captured_values() {
    let failures = [
        ("unauthorized", "provider_unauthorized", 5),
        ("you must provide a token", "provider_unauthorized", 5),
        (
            "invalid service token entered. Please double check your service token and try again",
            "provider_unauthorized",
            5,
        ),
        (
            "You must be logged in to run this command. To login, run [infisical login]",
            "provider_unauthorized",
            5,
        ),
        ("Your login session has expired", "provider_unauthorized", 5),
        ("secret not found", "secret_not_found", 1),
        (
            "Could not find requested secret: API_KEY",
            "secret_not_found",
            1,
        ),
        ("rate limit exceeded", "provider_rate_limited", 4),
        ("unexpected failure", "provider_unavailable", 4),
    ];
    for (binary, reference) in PROVIDERS {
        let env = machine();
        for (reason, code, exit) in failures {
            env.fake_exe(binary, &format!("printf '%s' \"$TEST_PROVIDER_VALUE\"\nprintf '%s: %s' '{reason}' \"$TEST_PROVIDER_VALUE\" >&2\nexit 1"));
            let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
            assert_eq!(out.status.code(), Some(exit), "{}", envelope.raw);
            assert_eq!(envelope.diagnostics()[0]["code"], code);
            if exit == 5 {
                assert!(envelope.diagnostics()[0]["message"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{binary} login")));
            }
            assert_private(&out);
        }
        assert_no_persisted_values(&env.path());
    }
}

#[test]
fn successful_stderr_and_invalid_utf8_never_leak_values() {
    for (binary, reference) in PROVIDERS {
        let env = machine();
        let response = if binary == "infisical" {
            r#"printf '%s' "$TEST_PROVIDER_JSON""#
        } else {
            "printf '%s\\n' \"$TEST_PROVIDER_VALUE\""
        };
        env.fake_exe(
            binary,
            &format!("printf '%s' \"$TEST_PROVIDER_VALUE\" >&2\n{response}"),
        );
        let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
        assert!(out.status.success());
        assert_eq!(envelope.result()["resolved"], true);
        assert_private(&out);

        env.fake_exe(
            binary,
            "printf '%s' \"$TEST_PROVIDER_VALUE\"\nprintf '\\377'",
        );
        let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
        assert_eq!(out.status.code(), Some(4));
        assert_eq!(envelope.diagnostics()[0]["code"], "provider_unavailable");
        assert_private(&out);
    }
}

#[test]
fn existing_cli_provider_errors_also_redact_vendor_output() {
    for (binary, reference, hint) in [
        ("op", "op://vault/item/field", "op signin"),
        ("bws", "bws://item/value", "BWS_ACCESS_TOKEN"),
    ] {
        let env = machine();
        env.fake_exe(
            binary,
            "printf '%s' \"$TEST_PROVIDER_VALUE\"\nprintf 'unauthorized: %s' \"$TEST_PROVIDER_VALUE\" >&2\nexit 1",
        );
        let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
        assert_eq!(out.status.code(), Some(5));
        assert_eq!(envelope.diagnostics()[0]["code"], "provider_unauthorized");
        assert!(envelope.diagnostics()[0]["message"]
            .as_str()
            .unwrap()
            .contains(hint));
        assert_private(&out);
    }
}

#[test]
fn infisical_distinguishes_missing_empty_and_invalid_responses() {
    let env = machine();
    let reference = PROVIDERS[1].1;
    for response in [
        "[]",
        r#"[{"secretKey":"API_KEY","secretValue":"*not found*"}]"#,
        r#"[{"secretKey":"OTHER_KEY","secretValue":"fake-provider-value-71d2"}]"#,
    ] {
        env.fake_exe("infisical", &format!("printf '%s' '{response}'"));
        let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(envelope.diagnostics()[0]["code"], "secret_not_found");
        assert_private(&out);
    }
    env.fake_exe(
        "infisical",
        r#"printf '%s' '[{"secretKey":"API_KEY","secretValue":""}]'"#,
    );
    let (out, envelope) = run(
        &env,
        &[
            "--format", "json", "secret", "get", reference, "--reveal", "--yes",
        ],
    );
    assert!(out.status.success());
    assert_eq!(envelope.result(), "");
    env.fake_exe("infisical", "printf '%s' \"$TEST_PROVIDER_VALUE\"");
    let (out, envelope) = run(&env, &["--format", "json", "secret", "get", reference]);
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(envelope.diagnostics()[0]["code"], "provider_unavailable");
    assert_private(&out);
}

#[test]
fn doctor_reports_optional_provider_health_and_safe_remediation() {
    for (binary, reference) in PROVIDERS {
        let env = machine();
        let manifest = env.config_dir().join("muster.toml");
        let mut text = std::fs::read_to_string(&manifest).unwrap();
        text.push_str(&format!(
            "\n[mcp.tools]\ncommand = \"tools\"\n[mcp.tools.env]\nAPI_KEY = \"{reference}\"\n"
        ));
        std::fs::write(manifest, text).unwrap();
        let (out, envelope) = run(&env, &["--format", "json", "doctor"]);
        let find = |envelope: &Envelope, code| {
            envelope
                .diagnostics()
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["code"] == code)
                .cloned()
                .expect("provider diagnostic")
        };
        let missing = find(&envelope, "provider_unavailable");
        assert!(missing["suggestion"].as_str().unwrap().contains(binary));
        assert_private(&out);

        env.fake_exe(binary, "if [ \"$1\" = --version ]; then echo 1.0.0; exit 0; fi\nprintf 'You must be logged in: %s' \"$TEST_PROVIDER_VALUE\" >&2\nexit 1");
        let (out, envelope) = run(&env, &["--format", "json", "doctor"]);
        let unauthorized = find(&envelope, "provider_unauthorized");
        assert!(unauthorized["suggestion"]
            .as_str()
            .unwrap()
            .contains("sign in"));
        assert_private(&out);

        let response = if binary == "infisical" {
            r#"printf '%s' "$TEST_PROVIDER_JSON""#
        } else {
            "printf '%s' \"$TEST_PROVIDER_VALUE\""
        };
        env.fake_exe(
            binary,
            &format!("if [ \"$1\" = --version ]; then echo 1.0.0; exit 0; fi\n{response}"),
        );
        let (out, envelope) = run(&env, &["--format", "json", "doctor"]);
        assert!(envelope
            .diagnostics()
            .as_array()
            .unwrap()
            .iter()
            .all(|d| !matches!(
                d["code"].as_str(),
                Some("provider_unavailable" | "provider_unauthorized" | "secret_not_found")
            )));
        assert_private(&out);
        assert_no_persisted_values(&env.path());
    }
}

/// Script that holds every call after the first until `total` calls have
/// started, so it only ends quickly when they run at the same time. It gives
/// up after ten seconds and leaves `$log/gave-up`.
fn wait_until_started(total: usize) -> String {
    format!(
        r#"tries=0
started() {{ n=0; while read -r _; do n=$((n+1)); done < "$log/calls"; echo $n; }}
while [ "$(started)" -gt 1 ] && [ "$(started)" -lt {total} ] && [ $tries -lt 200 ]; do
  sleep 0.05; tries=$((tries+1))
done
[ $tries -lt 200 ] || echo alone >> "$log/gave-up"
printf '%s' "$TEST_PROVIDER_VALUE""#
    )
}

/// Add `count` MCP servers that each need `reference(i)`, and a fake `binary`
/// that logs every call, and how many copies were running as it started,
/// before it runs `script`. In the script, `running` prints how many run now.
fn servers_with_recorded_cli(
    env: &MusterEnv,
    binary: &str,
    count: usize,
    reference: impl Fn(usize) -> String,
    script: &str,
) {
    let manifest = env.config_dir().join("muster.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    for i in 0..count {
        text.push_str(&format!(
            "\n[mcp.server-{i:02}]\ncommand = \"tools\"\nenv = {{ API_KEY = \"{}\" }}\n",
            reference(i)
        ));
    }
    std::fs::write(manifest, text).unwrap();
    for tool in ["rm", "sleep"] {
        env.link_system_exe(tool);
    }
    let log = env.path().join("cli-log");
    std::fs::create_dir_all(log.join("running")).unwrap();
    env.fake_exe(
        binary,
        &format!(
            r#"log='{}'
running() {{ set -- "$log"/running/*; echo $#; }}
: > "$log/running/$$"
running >> "$log/overlap"
echo call >> "$log/calls"
{script}
code=$?
rm "$log/running/$$"
exit $code"#,
            log.display()
        ),
    );
}

/// How many copies ran at once as each call started, in starting order.
fn overlaps(env: &MusterEnv) -> Vec<usize> {
    std::fs::read_to_string(env.path().join("cli-log/overlap"))
        .unwrap_or_default()
        .lines()
        .map(|n| n.trim().parse().unwrap())
        .collect()
}

fn warnings(envelope: &Envelope) -> Vec<String> {
    let diagnostics = envelope.diagnostics().as_array().unwrap().clone();
    diagnostics
        .iter()
        .filter(|d| {
            d["code"] == "secret_not_found" || d["code"].as_str().unwrap().starts_with("provider_")
        })
        .map(|d| {
            format!(
                "{} {}",
                d["code"].as_str().unwrap(),
                d["message"].as_str().unwrap()
            )
        })
        .collect()
}

#[test]
fn vendor_clis_resolve_together_after_the_first_call_and_within_a_bound() {
    let env = machine();
    // Eight calls at once: numbers 2 to 9 leave together.
    servers_with_recorded_cli(
        &env,
        "op",
        25,
        |i| format!("op://vault/item-{i}/field"),
        &wait_until_started(9),
    );
    let (out, envelope) = run(&env, &["--format", "json", "plan"]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(warnings(&envelope), Vec::<String>::new());
    assert_private(&out);

    let overlaps = overlaps(&env);
    assert_eq!(overlaps.len(), 25, "one call per reference");
    assert!(
        !env.path().join("cli-log/gave-up").exists(),
        "calls ran one at a time: {overlaps:?}"
    );
    assert_eq!(overlaps[0], 1);
    assert_eq!(overlaps.iter().max(), Some(&8), "{overlaps:?}");
}

#[test]
fn a_vendor_cli_that_is_not_signed_in_is_never_asked_twice_at_once() {
    let env = machine();
    servers_with_recorded_cli(
        &env,
        "op",
        10,
        |i| format!("op://vault/item-{i}/field"),
        "sleep 0.05; printf 'not signed in: %s' \"$TEST_PROVIDER_VALUE\" >&2; false",
    );
    let (out, envelope) = run(&env, &["--format", "json", "plan"]);
    let warnings = warnings(&envelope);
    assert_eq!(warnings.len(), 10);
    for (i, warning) in warnings.iter().enumerate() {
        assert!(
            warning.starts_with(&format!("provider_unauthorized MCP server `server-{i:02}`")),
            "{warning}"
        );
    }
    assert_private(&out);
    assert_eq!(overlaps(&env), vec![1; 10]);
}

#[test]
fn failures_caused_by_running_together_are_asked_again_alone() {
    let env = machine();
    // Two items do not exist; every other call fails while another one runs.
    servers_with_recorded_cli(
        &env,
        "op",
        20,
        |i| format!("op://vault/item-{i}/field"),
        r#"sleep 0.2
case "$3" in
  */item-4/*|*/item-15/*) echo 'item not found' >&2; false ;;
  *) if [ "$(running)" -gt 1 ]; then echo 'too many requests' >&2; false
     else printf '%s' "$TEST_PROVIDER_VALUE"; fi ;;
esac"#,
    );
    let (out, envelope) = run(&env, &["--format", "json", "plan"]);
    let warnings = warnings(&envelope);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].starts_with("secret_not_found MCP server `server-04`"));
    assert!(warnings[1].starts_with("secret_not_found MCP server `server-15`"));
    assert_private(&out);
    let calls = overlaps(&env).len();
    assert!((20..=28).contains(&calls), "{calls} calls");
    let left = std::fs::read_dir(env.path().join("cli-log/running")).unwrap();
    assert_eq!(left.count(), 0, "every call runs to its own end");
}

#[test]
fn infisical_runs_one_copy_at_a_time_and_a_shared_reference_is_asked_once() {
    let env = machine();
    servers_with_recorded_cli(
        &env,
        "infisical",
        8,
        |i| format!("infisical://project-id/env-{}/API_KEY", i / 2),
        "sleep 0.05; printf '%s' \"$TEST_PROVIDER_JSON\"",
    );
    let (out, envelope) = run(&env, &["--format", "json", "plan"]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(warnings(&envelope), Vec::<String>::new());
    assert_eq!(overlaps(&env), vec![1; 4]);
}

/// `secret run` with `count` references; the child prints `ran`.
fn secret_run(env: &MusterEnv, count: usize) -> (Output, Envelope) {
    let bindings: Vec<String> = (0..count)
        .map(|i| format!("KEY_{i:02}=op://vault/item-{i:02}/field"))
        .collect();
    let mut args = vec!["--format", "json", "--yes", "secret", "run"];
    for binding in &bindings {
        args.extend(["--env", binding.as_str()]);
    }
    args.extend(["--", "sh", "-c", "echo ran"]);
    env.link_system_exe("sh");
    run(env, &args)
}

fn audited_runs(env: &MusterEnv) -> Vec<String> {
    muster::audit::events(&env.path().join(".local/state/muster"))
        .unwrap()
        .into_iter()
        .filter(|event| event["action"] == "secret.run")
        .map(|event| event["subject"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn secret_run_fetches_together_audits_in_order_and_stops_at_the_first_failure() {
    let item = |i: usize| format!("op://vault/item-{i:02}/field");
    let env = machine();
    servers_with_recorded_cli(&env, "op", 0, item, &wait_until_started(9));
    let (out, envelope) = secret_run(&env, 10);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["stdout"], "ran\n");
    assert_private(&out);
    assert_eq!(audited_runs(&env), (0..10).map(item).collect::<Vec<_>>());
    let seen = overlaps(&env);
    assert_eq!((seen.len(), seen[0]), (10, 1));
    assert_eq!(seen.iter().max(), Some(&8), "{seen:?}");
    assert!(!env.path().join("cli-log/gave-up").exists());

    // The fourth item is missing: the three before it are on record, and the
    // command never starts.
    let env = machine();
    servers_with_recorded_cli(
        &env,
        "op",
        0,
        item,
        "case \"$3\" in */item-03/*) echo 'item not found' >&2; false ;; *) echo value ;; esac",
    );
    let (out, envelope) = secret_run(&env, 10);
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    assert_eq!(envelope.diagnostics()[0]["code"], "secret_not_found");
    assert_eq!(audited_runs(&env), (0..3).map(item).collect::<Vec<_>>());

    // Not signed in: one call, one prompt.
    let env = machine();
    servers_with_recorded_cli(&env, "op", 0, item, "echo 'not signed in' >&2; false");
    let (out, _) = secret_run(&env, 10);
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(overlaps(&env), [1]);
    assert!(audited_runs(&env).is_empty());
}

/// Ten references with their policies signed. `last` is what the policy of
/// `item-09` holds; the others allow `claude`.
fn machine_with_policies(last: &str) -> (MusterEnv, Vec<String>) {
    let env = machine();
    let references: Vec<_> = (0..10)
        .map(|i| format!("op://vault/item-{i:02}/field"))
        .collect();
    let manifest = env.config_dir().join("muster.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    for (i, reference) in references.iter().enumerate() {
        let policy = if i == 9 { last } else { "allow = [\"claude\"]" };
        text.push_str(&format!("\n[secrets.\"{reference}\"]\n{policy}\n"));
    }
    std::fs::write(manifest, text).unwrap();
    env.run_isolated(&["trust", "resign", "--yes"])
        .assert()
        .success();
    env.link_system_exe("sh");
    (env, references)
}

/// `secret run` or `secret exec` by `claude` with every reference.
fn use_as_claude(env: &MusterEnv, command: &str, references: &[String]) -> Output {
    let bindings: Vec<_> = references
        .iter()
        .enumerate()
        .map(|(i, r)| format!("KEY_{i:02}={r}"))
        .collect();
    let mut args = vec!["--yes", "secret", command, "--agent", "claude"];
    for binding in &bindings {
        args.extend(["--env", binding.as_str()]);
    }
    args.extend(["--", "sh", "-c", "echo ran"]);
    let mut cmd = env.run_isolated(&args);
    cmd.env("TEST_PROVIDER_VALUE", VALUE);
    cmd.output().unwrap()
}

#[test]
fn each_read_is_on_record_before_a_later_one_is_waited_for() {
    for command in ["run", "exec"] {
        let (env, references) = machine_with_policies("allow = [\"claude\"]");
        servers_with_recorded_cli(&env, "op", 0, |_| String::new(), "");
        let history = env.path().join(".local/state/muster/history.jsonl");
        // The second call starts after the first read is recorded. The tenth
        // waits for the second read, which was made beside seven others.
        env.fake_exe(
            "op",
            &format!(
                r#"case "$3" in */item-01/*) want=item-00 ;; */item-09/*) want=item-01 ;; *) want= ;; esac
tries=0
recorded() {{ while read -r line; do case "$line" in *secret.{command}*$want*) return 0 ;; esac; done < '{}'; return 1; }}
while [ -n "$want" ] && ! recorded; do
  tries=$((tries+1)); [ $tries -lt 200 ] || {{ echo 'never recorded' >&2; exit 1; }}
  sleep 0.05
done
printf '%s' "$TEST_PROVIDER_VALUE""#,
                history.display()
            ),
        );
        let out = use_as_claude(&env, command, &references);
        assert!(
            out.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let action = format!("secret.{command}");
        let recorded: Vec<_> = muster::audit::events(&env.path().join(".local/state/muster"))
            .unwrap()
            .into_iter()
            .filter(|event| event["action"] == action.as_str())
            .map(|event| event["subject"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(recorded, references, "{command}");
    }
}

#[test]
fn no_vendor_is_called_when_a_later_reference_is_refused() {
    for (policy, code) in [
        ("allow = [\"codex\"]", "secret_not_allowed_for_agent"),
        (
            "allow = [\"claude\"]\napproval = \"each\"",
            "secret_approval_required",
        ),
    ] {
        for command in ["run", "exec"] {
            let (env, references) = machine_with_policies(policy);
            servers_with_recorded_cli(&env, "op", 0, |_| String::new(), "printf value");
            let out = use_as_claude(&env, command, &references);
            assert!(!out.status.success(), "{command} {policy}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(code), "{command} {policy}: {stderr}");
            assert!(!String::from_utf8_lossy(&out.stdout).contains("ran"));
            assert_eq!(overlaps(&env), Vec::<usize>::new(), "{command} {policy}");
        }
    }
}

#[test]
fn the_first_reference_of_the_manifest_is_asked_first() {
    let env = machine();
    let names = ["zulu", "alpha", "mike", "bravo"];
    let reference = |i: usize| format!("op://vault/{}/field", names[i]);
    servers_with_recorded_cli(&env, "op", 4, reference, "");
    let log = env.path().join("asked");
    env.fake_exe(
        "op",
        &format!(
            "[ \"$1\" = --version ] || echo \"$3\" >> '{}'\nprintf value",
            log.display()
        ),
    );
    for command in ["plan", "doctor"] {
        run(&env, &["--format", "json", command]);
        let asked = std::fs::read_to_string(&log).unwrap();
        assert_eq!(asked.lines().next(), Some("op://vault/zulu/field"));
        std::fs::remove_file(&log).unwrap();
    }
}
