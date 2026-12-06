//! `muster start` / `muster hub invite` / `muster join mj1...`: a second machine
//! joins through the first one's hub with no Git remote, gets its skills and
//! secrets, and changes flow both ways.

use crate::support;

use std::time::{Duration, Instant};

use serde_json::Value;
use support::MusterEnv;

fn machine() -> MusterEnv {
    let env = MusterEnv::new();
    env.link_system_exe("git");
    env
}

fn ok(env: &MusterEnv, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (output, envelope) = support::json(env.run_isolated(&full));
    assert!(
        output.status.success() && envelope.ok(),
        "muster {args:?} failed: {}\n{}",
        envelope.raw,
        String::from_utf8_lossy(&output.stderr)
    );
    envelope.result().clone()
}

fn reveal(env: &MusterEnv, reference: &str) -> Option<String> {
    let (output, envelope) = support::json(env.run_isolated(&[
        "--format", "json", "--yes", "secret", "get", reference, "--agent", "claude", "--reveal",
    ]));
    (output.status.success() && envelope.ok())
        .then(|| envelope.result().as_str().map(str::to_owned))
        .flatten()
}

/// Stops the hub `muster start` left running in `env`.
struct Hub<'a>(&'a MusterEnv);

impl Drop for Hub<'_> {
    fn drop(&mut self) {
        let listen = self.0.path().join(".local/state/muster/hub/listen.json");
        if let Ok(text) = std::fs::read_to_string(listen) {
            let pid = serde_json::from_str::<Value>(&text).unwrap()["pid"]
                .as_u64()
                .unwrap();
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
    }
}

#[test]
fn a_second_machine_joins_with_one_invite_and_syncs_both_ways() {
    let alpha = machine();
    let skill = alpha.path().join(".claude/skills/demo-skill");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Greets\n---\nSay hello.\n",
    )
    .unwrap();
    std::fs::write(alpha.path().join(".claude.json"), "{}").unwrap();

    let started = ok(&alpha, &["start"]);
    let _hub = Hub(&alpha);
    assert_eq!(started["created"], true);
    assert_eq!(started["imported"]["skills"], 1);
    let ticket = started["invite"]["ticket"].as_str().unwrap().to_string();
    assert!(ticket.starts_with("mj1"));
    assert!(started["invite"]["command"]
        .as_str()
        .unwrap()
        .ends_with(&format!("| MUSTER_INVITE={ticket} sh")));

    let mut add = alpha.run_isolated(&[
        "--yes",
        "secret",
        "add",
        "demo/api-key",
        "--value-stdin",
        "--allow",
        "claude",
    ]);
    assert!(add
        .write_stdin("sk-demo-123")
        .output()
        .unwrap()
        .status
        .success());
    ok(&alpha, &["--yes", "sync"]);

    // The invite travels in the environment, as the printed line passes it.
    let beta = machine();
    let mut join = beta.run_isolated(&["--format", "json", "join", "--name", "beta"]);
    join.env("MUSTER_INVITE", &ticket);
    let (output, envelope) = support::json(join);
    assert!(output.status.success() && envelope.ok(), "{}", envelope.raw);
    let joined = envelope.result().clone();
    assert_eq!(joined["status"], "member");
    assert_eq!(joined["vouched"], true);
    assert_eq!(joined["machine"], "beta");
    assert!(joined["remote"].as_str().unwrap().starts_with("muster://"));
    assert!(beta
        .path()
        .join(".claude/skills/demo-skill/SKILL.md")
        .is_file());
    assert_eq!(
        reveal(&beta, "native://demo/api-key").as_deref(),
        Some("sk-demo-123")
    );

    // The invite works once.
    let gamma = machine();
    let (output, envelope) =
        support::json(gamma.run_isolated(&["--format", "json", "join", &ticket]));
    assert!(!output.status.success());
    assert!(
        envelope
            .raw
            .to_string()
            .contains("already used or has expired"),
        "{}",
        envelope.raw
    );

    // A join cut off after the hub admitted the machine runs again with the
    // same (now used) invite: the hub knows beta's key. With its config and
    // pin already written...
    let rejoined = ok(&beta, &["join", &ticket, "--name", "beta"]);
    assert_eq!(rejoined["machine"], "beta");
    // ...with the config pulled but the pin not written yet...
    std::fs::remove_file(beta.path().join(".local/state/muster/trust.json")).unwrap();
    let rejoined = ok(&beta, &["join", &ticket, "--name", "beta"]);
    assert_eq!(rejoined["machine"], "beta");
    assert!(beta.path().join(".local/state/muster/trust.json").exists());
    // ...and with nothing written yet.
    std::fs::remove_dir_all(beta.config_dir()).unwrap();
    std::fs::remove_file(beta.path().join(".local/state/muster/trust.json")).unwrap();
    let rejoined = ok(&beta, &["join", &ticket, "--name", "beta"]);
    assert_eq!(rejoined["machine"], "beta");
    assert!(beta
        .path()
        .join(".claude/skills/demo-skill/SKILL.md")
        .is_file());

    // beta -> alpha: the hub syncs itself after beta pushes.
    let mut add = beta.run_isolated(&[
        "--yes",
        "secret",
        "add",
        "demo/from-beta",
        "--value-stdin",
        "--allow",
        "claude",
    ]);
    assert!(add
        .write_stdin("from-beta")
        .output()
        .unwrap()
        .status
        .success());
    ok(&beta, &["--yes", "sync"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut got = None;
    while Instant::now() < deadline && got.is_none() {
        got = reveal(&alpha, "native://demo/from-beta");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(got.as_deref(), Some("from-beta"));

    // alpha -> beta on beta's next sync.
    let mut add = alpha.run_isolated(&[
        "--yes",
        "secret",
        "add",
        "demo/from-alpha",
        "--value-stdin",
        "--allow",
        "claude",
    ]);
    assert!(add
        .write_stdin("from-alpha")
        .output()
        .unwrap()
        .status
        .success());
    ok(&alpha, &["--yes", "sync"]);
    ok(&beta, &["--yes", "sync"]);
    assert_eq!(
        reveal(&beta, "native://demo/from-alpha").as_deref(),
        Some("from-alpha")
    );

    // A machine the fleet removes loses the hub too.
    ok(&alpha, &["--yes", "revoke", "beta"]);
    let (output, _) = support::json(beta.run_isolated(&["--format", "json", "--yes", "sync"]));
    assert!(
        !output.status.success(),
        "a revoked machine must not sync through the hub"
    );
}

#[test]
fn a_damaged_invite_is_refused_before_anything_is_written() {
    let beta = machine();
    let (output, envelope) =
        support::json(beta.run_isolated(&["--format", "json", "join", "mj1abcdefgh"]));
    assert!(!output.status.success());
    assert!(
        envelope.raw.to_string().contains("incomplete or mistyped"),
        "{}",
        envelope.raw
    );
    assert!(!beta.config_dir().join("muster.toml").exists());
}

#[test]
fn the_hub_vouches_only_for_code_it_approved_itself() {
    let alpha = machine();
    std::fs::write(alpha.path().join(".claude.json"), "{}").unwrap();
    let started = ok(&alpha, &["start"]);
    let _hub = Hub(&alpha);
    let ticket = started["invite"]["ticket"].as_str().unwrap().to_string();

    // An MCP server reaches the fleet, but alpha never approves it: its sync
    // publishes the change and stops before applying it.
    ok(
        &alpha,
        &[
            "--yes",
            "mcp-server",
            "add",
            "unvetted",
            "--command",
            "echo",
            "--args",
            "hi",
        ],
    );
    let (_, envelope) = support::json(alpha.run_isolated(&["--format", "json", "sync"]));
    assert!(
        envelope.raw.to_string().contains("approval required"),
        "{}",
        envelope.raw
    );

    let beta = machine();
    std::fs::write(beta.path().join(".claude.json"), "{}").unwrap();
    let mut join = beta.run_isolated(&["--format", "json", "join", "--name", "beta"]);
    join.env("MUSTER_INVITE", &ticket);
    let (output, envelope) = support::json(join);
    assert!(output.status.success() && envelope.ok(), "{}", envelope.raw);
    let joined = envelope.result();
    assert_eq!(joined["status"], "member");
    assert_eq!(joined["vouched"], false);
    assert!(joined["next"][0].as_str().unwrap().contains("muster sync"));
    let claude = std::fs::read_to_string(beta.path().join(".claude.json")).unwrap();
    assert!(
        !claude.contains("unvetted"),
        "beta installed an MCP server nobody approved: {claude}"
    );
}
