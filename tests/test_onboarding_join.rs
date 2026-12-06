//! Onboarding UX: every top-level command has `--help` text, the onboarding
//! and daily commands print human text by default (JSON stays a valid
//! envelope), and a second machine joins a Git fleet in three commands:
//! `trust show` (machine 1), `join` (machine 2), `approve` (machine 1),
//! without weakening first-use trust pinning (ADR-0005).

use crate::support;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use support::{fleet_signer, Envelope, MusterEnv};

fn bare_remote() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.git");
    let status = Command::new("git")
        .args(["init", "--quiet", "--bare", "--initial-branch=main"])
        .arg(&path)
        .status()
        .expect("git init --bare");
    assert!(status.success());
    (dir, path)
}

fn json_run(env: &MusterEnv, args: &[&str]) -> (i32, Envelope) {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (out, envelope) = env.run_json(&full);
    (out.status.code().unwrap_or(-1), envelope)
}

fn ok(env: &MusterEnv, args: &[&str]) -> Value {
    let (code, envelope) = json_run(env, args);
    assert_eq!(code, 0, "{args:?}: {}", envelope.raw);
    assert!(envelope.ok(), "{args:?}: {}", envelope.raw);
    envelope.result().clone()
}

/// Default (`--format text`) run: exit code, stdout, stderr.
fn text(cmd: &mut assert_cmd::Command) -> (i32, String, String) {
    let out = cmd.output().expect("run muster");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn assert_human(args: &[&str], stdout: &str) {
    let start = stdout.trim_start();
    assert!(
        !start.is_empty() && !start.starts_with('{') && !start.starts_with('['),
        "`muster {}` printed JSON or nothing in text mode:\n{stdout}",
        args.join(" ")
    );
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Attacker",
            "-c",
            "user.email=attacker@example.com",
        ])
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Machine 1: `init` then publish the fleet on `remote`.
fn first_machine(remote: &Path) -> MusterEnv {
    let m1 = MusterEnv::new();
    ok(&m1, &["init", "--yes", "--machine", "m1"]);
    ok(&m1, &["sync", "--remote", remote.to_str().unwrap()]);
    m1
}

fn signer_fingerprint(m1: &MusterEnv) -> String {
    ok(m1, &["trust", "show"])["fleet_state"]["signer_fingerprint"]
        .as_str()
        .expect("signer fingerprint")
        .to_string()
}

fn manifest(env: &MusterEnv) -> String {
    std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// --help
// ---------------------------------------------------------------------------

/// The command lines across all command sections of a help page: `(name, description)`.
fn help_commands(help: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut in_cmd_section = false;
    for line in help.lines() {
        if !line.starts_with(' ') {
            let trimmed = line.trim();
            if trimmed.starts_with("Usage:") {
                in_cmd_section = false;
            } else if trimmed.ends_with(':') {
                in_cmd_section = !matches!(
                    trimmed,
                    "Options:" | "Global options:" | "Arguments:" | "Examples:"
                );
            } else if trimmed.is_empty() {
                in_cmd_section = false;
            }
            continue;
        }
        if in_cmd_section
            && line.starts_with("  ")
            && line
                .as_bytes()
                .get(2)
                .is_some_and(|b| !b.is_ascii_whitespace())
        {
            let trimmed = line.trim();
            let (name, about) = trimmed
                .split_once(char::is_whitespace)
                .unwrap_or((trimmed, ""));
            out.push((name.to_string(), about.trim().to_string()));
        }
    }
    out
}

#[test]
fn help_describes_every_command_and_command_group() {
    let env = MusterEnv::new();
    let (code, help, _) = text(&mut env.run(&["--help"]));
    assert_eq!(code, 0);
    let commands = help_commands(&help);
    assert!(commands.len() > 20, "{help}");
    for (name, about) in &commands {
        assert!(
            !about.is_empty(),
            "`muster --help` has no description for `{name}`:\n{help}"
        );
    }
    for group in [
        "cloud",
        "provider",
        "machine",
        "secret",
        "skill",
        "member",
        "group",
        "profile",
        "mcp-server",
        "schedule",
        "import",
        "proposal",
        "trust",
        "join",
    ] {
        assert!(
            commands.iter().any(|(name, _)| name == group),
            "`{group}` missing from `muster --help`"
        );
    }
    // Nested groups (`skill file`) are described too.
    let (_, skill_help, _) = text(&mut env.run(&["skill", "--help"]));
    for (name, about) in help_commands(&skill_help) {
        assert!(
            !about.is_empty(),
            "`muster skill --help`: `{name}` has no description"
        );
    }
}

// ---------------------------------------------------------------------------
// --format text
// ---------------------------------------------------------------------------

#[test]
fn onboarding_and_daily_commands_print_text_and_keep_json_envelopes() {
    let env = MusterEnv::new();
    let (code, stdout, _) = text(&mut env.run(&["init", "--yes", "--machine", "box"]));
    assert_eq!(code, 0, "{stdout}");
    assert_human(&["init"], &stdout);
    assert!(stdout.contains("Initialized Muster on 'box'"), "{stdout}");
    assert!(stdout.contains("Next steps:"), "{stdout}");
    assert!(
        stdout.contains("muster sync --remote <git-url>"),
        "{stdout}"
    );
    assert!(
        stdout.contains("muster sync                      apply locally"),
        "{stdout}"
    );
    assert!(
        stdout.contains("muster ui                        open the local web panel"),
        "{stdout}"
    );
    assert!(stdout.contains("muster agents apply"), "{stdout}");
    assert!(
        stdout.contains("muster sync --remote <git-url>"),
        "{stdout}"
    );
    // `--yes` shows the recovery key exactly once, in this output.
    assert_eq!(stdout.matches("AGE-SECRET-KEY-").count(), 1, "{stdout}");

    let (_, plan, _) = text(&mut env.run(&["plan"]));
    assert_human(&["plan"], &plan);
    assert!(plan.contains("Planned: "), "{plan}");
    assert!(
        plan.lines().any(|l| l.starts_with("+++ ")),
        "plan text has no multi-line diff: {plan}"
    );
    assert!(
        !plan.contains("\\n"),
        "plan text has JSON-escaped newlines: {plan}"
    );

    let commands: &[&[&str]] = &[
        &["agents", "apply", "--yes"],
        &["plan"],
        &["doctor"],
        &["trust", "show"],
        &["skill", "list"],
        &["history"],
        &["schedule", "status"],
        &["mcp-server", "list"],
        &["profile", "list"],
        &["provider", "list"],
    ];
    for args in commands {
        let (_, stdout, _) = text(&mut env.run(args));
        assert_human(args, &stdout);
        if *args == ["plan"] {
            // Right after `agents apply` (later commands may touch agent
            // files: `provider list` runs each agent's own status command).
            assert!(
                stdout.contains("No changes planned; already converged."),
                "{stdout}"
            );
        }
        assert!(
            !stdout.contains("\"schema_version\"") && !stdout.contains("{}"),
            "`muster {}` text shows raw JSON: {stdout}",
            args.join(" ")
        );
        let (_, envelope) = json_run(&env, args);
        assert_eq!(envelope.schema_version(), 1, "{}", envelope.raw);
        let name: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| !a.starts_with("--"))
            .collect();
        assert_eq!(envelope.command(), name.join("."), "{}", envelope.raw);
        assert!(envelope.result().is_object(), "{}", envelope.raw);
    }

    let (_, doctor, _) = text(&mut env.run(&["doctor"]));
    assert!(doctor.starts_with("Doctor: "), "{doctor}");
    assert!(doctor.contains(" git\n"), "{doctor}");
    let (_, empty, _) = text(&mut env.run(&["mcp-server", "list"]));
    assert!(empty.starts_with("No MCP servers configured."), "{empty}");
    let (_, trust, _) = text(&mut env.run(&["trust", "show"]));
    assert!(trust.starts_with("Fleet trust: verified"), "{trust}");
    assert!(trust.contains("muster sync --remote <git-url>"), "{trust}");
}

// ---------------------------------------------------------------------------
// Second machine over Git: three commands
// ---------------------------------------------------------------------------

#[test]
fn second_machine_joins_a_git_fleet_in_three_steps() {
    let (_remote_dir, remote) = bare_remote();
    let url = remote.to_str().unwrap();
    let m1 = first_machine(&remote);

    // 1. Machine 1 prints the exact command for machine 2.
    let fingerprint = signer_fingerprint(&m1);
    assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
    let (code, trust, _) = text(&mut m1.run(&["trust", "show"]));
    assert_eq!(code, 0, "{trust}");
    let join_line = format!("muster join {url} --expect-signer {fingerprint}");
    assert!(trust.contains(&join_line), "trust show:\n{trust}");

    // 2. Machine 2 joins, pins the fleet and publishes its request at once.
    let m2 = MusterEnv::new();
    let (code, joined, stderr) =
        text(&mut m2.run_strict(&["join", url, "--name", "m2", "--expect-signer", &fingerprint]));
    assert_eq!(code, 0, "{joined}\n{stderr}");
    assert_human(&["join"], &joined);
    assert!(
        joined.contains("Enrollment request created for 'm2'"),
        "{joined}"
    );
    assert!(
        joined.contains("Pushed to the fleet remote: yes"),
        "{joined}"
    );
    assert!(joined.contains("muster approve m2"), "{joined}");
    assert!(
        m2.path().join(".local/state/muster/trust.json").exists(),
        "join did not pin the fleet"
    );
    assert!(!manifest(&m2).contains("[machines.m2]"));

    // 3. Machine 1 approves without a manual `sync --pull`.
    assert!(
        !m1.config_dir().join("enroll/m2.toml").exists(),
        "the request must only be on the remote before approve"
    );
    let (code, approved, stderr) = text(&mut m1.run(&["approve", "m2", "--yes"]));
    assert_eq!(code, 0, "{approved}\n{stderr}");
    assert_human(&["approve"], &approved);
    assert!(approved.contains("Approved 'm2'"), "{approved}");
    assert!(
        approved.contains("Next: run `muster sync` on 'm2'"),
        "{approved}"
    );
    assert!(manifest(&m1).contains("[machines.m2]"));

    // 4. Machine 2 converges as an active member.
    let synced = ok(&m2, &["sync"]);
    assert_eq!(synced["applied"], true, "{synced}");
    assert!(manifest(&m2).contains("[machines.m2]"));
    let status = ok(&m2, &["status"]);
    assert!(
        status["enrollment"].is_null(),
        "m2 still enrolling: {status}"
    );
    let (_, status_text, _) = text(&mut m2.run(&["status"]));
    assert!(status_text.contains("m2 (this machine)"), "{status_text}");

    // Joining again is refused cleanly, with guidance.
    let (code, envelope) = json_run(&m2, &["join", url, "--name", "m2"]);
    assert_eq!(code, 2, "{}", envelope.raw);
    assert!(
        envelope
            .raw
            .to_string()
            .contains("already has a Muster config"),
        "{}",
        envelope.raw
    );
}

#[test]
fn enroll_text_and_approve_json_over_git() {
    let (_remote_dir, remote) = bare_remote();
    let url = remote.to_str().unwrap();
    let m1 = first_machine(&remote);
    let signer = fleet_signer(&m1.config_dir());

    let m2 = MusterEnv::new();
    ok(
        &m2,
        &[
            "sync",
            "--remote",
            url,
            "--pull",
            "--expect-signer",
            &signer,
        ],
    );
    let (code, enrolled, stderr) = text(&mut m2.run(&["enroll", "--name", "m2"]));
    assert_eq!(code, 0, "{enrolled}\n{stderr}");
    assert_human(&["enroll"], &enrolled);
    assert!(
        enrolled.contains("Enrollment request created for 'm2'"),
        "{enrolled}"
    );
    assert!(
        enrolled.contains(
            "Next: run `muster approve m2` on an enrolled machine, then `muster sync` here."
        ),
        "{enrolled}"
    );

    let approved = ok(&m1, &["approve", "m2", "--yes"]);
    assert_eq!(approved["approved"], "m2", "{approved}");
    assert_eq!(approved["status"], "active", "{approved}");
}

#[test]
fn join_json_result_and_first_use_gate() {
    let (_remote_dir, remote) = bare_remote();
    let url = remote.to_str().unwrap();
    let m1 = first_machine(&remote);
    let fingerprint = signer_fingerprint(&m1);
    let m2 = MusterEnv::new();

    // Without --expect-signer and without a terminal: refused, nothing kept.
    let (out, envelope) =
        support::json(m2.run_strict(&["--format", "json", "join", url, "--name", "m2"]));
    assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    assert!(!envelope.ok());
    assert!(
        envelope.raw.to_string().contains("discarded"),
        "{}",
        envelope.raw
    );
    assert!(!m2.config_dir().join("muster.toml").exists());
    assert!(!m2.config_dir().join("fleet.state.json").exists());
    assert!(!m2.path().join(".local/state/muster/trust.json").exists());
    assert!(!m2.config_dir().join("enroll/m2.toml").exists());

    // A wrong signer is refused the same way.
    let (out, _) = support::json(m2.run_strict(&[
        "--format",
        "json",
        "join",
        url,
        "--name",
        "m2",
        "--expect-signer",
        "SHA256:0000000000000000000000000000000000000000000000000000000000000000",
    ]));
    assert_eq!(out.status.code(), Some(5));
    assert!(!m2.config_dir().join("muster.toml").exists());

    // --dry-run writes nothing.
    let (out, envelope) = support::json(m2.run_strict(&[
        "--format",
        "json",
        "--dry-run",
        "join",
        url,
        "--name",
        "m2",
        "--expect-signer",
        &fingerprint,
    ]));
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["dry_run"], true);
    assert!(!m2.config_dir().join("muster.toml").exists());

    // The retry after a refusal succeeds and reports a structured result.
    let (out, envelope) = support::json(m2.run_strict(&[
        "--format",
        "json",
        "join",
        url,
        "--name",
        "m2",
        "--expect-signer",
        &fingerprint,
    ]));
    assert!(out.status.success(), "{}", envelope.raw);
    let result = envelope.result();
    assert_eq!(envelope.command(), "join");
    assert_eq!(result["joined"], true, "{result}");
    assert_eq!(result["enrolled"], true, "{result}");
    assert_eq!(result["machine"], "m2", "{result}");
    assert_eq!(result["pushed"], true, "{result}");
    assert!(result["recipient"].as_str().unwrap().starts_with("age1"));
    assert!(result["next"].as_array().is_some_and(|n| !n.is_empty()));
    assert_eq!(result["signer_fingerprint"], fingerprint.as_str());

    // An initialized machine is refused before anything is pulled.
    let (code, envelope) = json_run(&m1, &["join", url, "--name", "other"]);
    assert_eq!(code, 2, "{}", envelope.raw);
}

#[test]
fn approve_auto_pull_refuses_a_tampered_remote() {
    let (remote_dir, remote) = bare_remote();
    let url = remote.to_str().unwrap();
    let m1 = first_machine(&remote);
    let fingerprint = signer_fingerprint(&m1);
    let m2 = MusterEnv::new();
    ok(
        &m2,
        &["join", url, "--name", "m2", "--expect-signer", &fingerprint],
    );

    // Someone with write access to the remote alters the signed state.
    let work = remote_dir.path().join("attacker");
    git(
        remote_dir.path(),
        &["clone", "--quiet", url, work.to_str().unwrap()],
    );
    let state_path = work.join("fleet.state.json");
    let mut state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    let epoch = state["payload"]["epoch"].as_u64().unwrap();
    state["payload"]["epoch"] = Value::from(epoch + 1);
    std::fs::write(&state_path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
    git(&work, &["commit", "--quiet", "-am", "tamper"]);
    git(&work, &["push", "--quiet", "origin", "HEAD:main"]);

    let before = manifest(&m1);
    let (code, envelope) = json_run(&m1, &["approve", "m2", "--yes"]);
    assert_eq!(code, 5, "{}", envelope.raw);
    assert!(!envelope.ok());
    assert!(
        envelope.raw.to_string().contains("discarded"),
        "{}",
        envelope.raw
    );
    assert_eq!(
        manifest(&m1),
        before,
        "the refused pull changed the manifest"
    );
    assert!(!m1.config_dir().join("enroll/m2.toml").exists());
    assert!(!manifest(&m1).contains("[machines.m2]"));
}

#[test]
fn approve_does_not_pull_into_a_dirty_repo_and_says_how_to_fetch() {
    let (_remote_dir, remote) = bare_remote();
    let url = remote.to_str().unwrap();
    let m1 = first_machine(&remote);
    let fingerprint = signer_fingerprint(&m1);
    let m2 = MusterEnv::new();
    ok(
        &m2,
        &["join", url, "--name", "m2", "--expect-signer", &fingerprint],
    );
    std::fs::write(m1.config_dir().join("notes.md"), "local edit\n").unwrap();

    let (code, envelope) = json_run(&m1, &["approve", "m2", "--yes"]);
    assert_eq!(code, 1, "{}", envelope.raw);
    let raw = envelope.raw.to_string();
    assert!(raw.contains("uncommitted changes"), "{raw}");
    assert!(raw.contains("muster sync --pull"), "{raw}");
    assert!(!m1.config_dir().join("enroll/m2.toml").exists());
}

/// A bare remote serving machine 1's fleet with `edit` applied by hand
/// (someone with push access and no signing key).
fn forged_copy(source: &Path, edit: impl FnOnce(&Path)) -> (tempfile::TempDir, PathBuf) {
    let (dir, forged) = bare_remote();
    let work = dir.path().join("work");
    git(
        dir.path(),
        &[
            "clone",
            "--quiet",
            source.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    edit(&work);
    git(&work, &["commit", "--quiet", "-am", "forge"]);
    git(
        &work,
        &["push", "--quiet", forged.to_str().unwrap(), "HEAD:main"],
    );
    (dir, forged)
}

#[test]
fn join_refuses_a_fleet_without_signed_state() {
    let (_remote_dir, remote) = bare_remote();
    let m1 = first_machine(&remote);
    let fingerprint = signer_fingerprint(&m1);
    let (_forged_dir, forged) = forged_copy(&remote, |work| {
        git(work, &["rm", "--quiet", "fleet.state.json"]);
    });
    let url = forged.to_str().unwrap();
    let m2 = MusterEnv::new();
    for extra in [
        vec![],
        vec!["--expect-signer", fingerprint.as_str()],
        vec![
            "--expect-state",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ],
    ] {
        let mut args = vec!["--format", "json", "join", url, "--name", "m2"];
        args.extend(extra.iter().copied());
        let (out, envelope) = support::json(m2.run_strict(&args));
        assert_eq!(out.status.code(), Some(5), "{args:?}: {}", envelope.raw);
        assert!(!m2.config_dir().join("muster.toml").exists(), "{args:?}");
        assert!(!m2.path().join(".local/state/muster/trust.json").exists());
    }
    // Nothing was published to the remote either.
    let check = tempfile::tempdir().unwrap();
    let clone = check.path().join("c");
    git(
        check.path(),
        &["clone", "--quiet", url, clone.to_str().unwrap()],
    );
    assert!(!clone.join("enroll/m2.toml").exists());
}

#[test]
fn join_with_expect_state_pins_only_the_named_state() {
    let (_remote_dir, remote) = bare_remote();
    let url = remote.to_str().unwrap();
    let m1 = first_machine(&remote);
    let payload = ok(&m1, &["trust", "show"])["trust_pin"]["payload_hash"]
        .as_str()
        .unwrap()
        .to_string();

    let wrong = MusterEnv::new();
    let (out, envelope) = support::json(wrong.run_strict(&[
        "--format",
        "json",
        "join",
        url,
        "--name",
        "m2",
        "--expect-state",
        "0000000000000000000000000000000000000000000000000000000000000000",
    ]));
    assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    assert!(!wrong.config_dir().join("muster.toml").exists());

    let m2 = MusterEnv::new();
    let (out, envelope) = support::json(m2.run_strict(&[
        "--format",
        "json",
        "join",
        url,
        "--name",
        "m2",
        "--expect-state",
        &payload,
    ]));
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["enrolled"], true);
}

#[test]
fn trust_show_quotes_the_join_command_and_join_ignores_a_parent_checkout() {
    let base = tempfile::tempdir().unwrap();
    let remote = base.path().join("my fleet.git");
    let status = Command::new("git")
        .args(["init", "--quiet", "--bare", "--initial-branch=main"])
        .arg(&remote)
        .status()
        .unwrap();
    assert!(status.success());
    let m1 = first_machine(&remote);
    let fingerprint = signer_fingerprint(&m1);
    let (_, trust, _) = text(&mut m1.run(&["trust", "show"]));
    let quoted = format!("muster join '{}' --expect-signer", remote.display());
    assert!(trust.contains(&quoted), "{trust}");

    // The new machine keeps its config inside an unrelated Git checkout.
    let m2 = MusterEnv::new();
    let parent = m2.path().join("dotfiles");
    std::fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "--quiet"]);
    std::fs::write(parent.join("README"), "mine\n").unwrap();
    git(&parent, &["add", "README"]);
    git(&parent, &["commit", "--quiet", "-m", "mine"]);
    let config = parent.join("muster");
    std::fs::create_dir_all(&config).unwrap();
    let (out, envelope) = support::json(m2.run_strict(&[
        "--format",
        "json",
        "--config",
        config.to_str().unwrap(),
        "join",
        remote.to_str().unwrap(),
        "--name",
        "m2",
        "--expect-signer",
        &fingerprint,
    ]));
    assert!(out.status.success(), "{}", envelope.raw);
    assert!(config.join("muster.toml").exists());
}

#[test]
fn join_refuses_a_config_directory_with_files_and_keeps_them() {
    let (_remote_dir, remote) = bare_remote();
    let m1 = first_machine(&remote);
    let fingerprint = signer_fingerprint(&m1);
    let m2 = MusterEnv::new();
    std::fs::create_dir_all(m2.config_dir()).unwrap();
    std::fs::write(m2.config_dir().join("local-notes.txt"), "mine\n").unwrap();
    let (out, envelope) = support::json(m2.run_strict(&[
        "--format",
        "json",
        "join",
        remote.to_str().unwrap(),
        "--name",
        "m2",
        "--expect-signer",
        &fingerprint,
    ]));
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert_eq!(
        std::fs::read_to_string(m2.config_dir().join("local-notes.txt")).unwrap(),
        "mine\n"
    );
    assert!(!m2.config_dir().join("muster.toml").exists());
}
