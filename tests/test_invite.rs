//! Invitation links: `muster invite` on an admin machine, `muster join
//! <link>` on an empty one. The link alone pins the fleet signer, the admin
//! machine approves the request that proves the invitation exactly once,
//! and the new machine ends with its agents applied and its group's secrets.

use crate::support;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use support::{Envelope, MusterEnv};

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

fn run(env: &MusterEnv, args: &[&str]) -> (i32, Envelope) {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    // Strict: the joining machine must get its signer pin from the link.
    let (out, envelope) = env.run_json_strict(&full);
    (out.status.code().unwrap_or(-1), envelope)
}

fn ok(env: &MusterEnv, args: &[&str]) -> Value {
    let (code, envelope) = run(env, args);
    assert_eq!(code, 0, "{args:?}: {}", envelope.raw);
    envelope.result().clone()
}

fn add_secret(env: &MusterEnv, path: &str, value: &str) {
    let out = env
        .run(&[
            "--format",
            "json",
            "--yes",
            "secret",
            "add",
            path,
            "--value-stdin",
        ])
        .write_stdin(value.to_owned())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn admin_with_team_secret(remote: &Path) -> MusterEnv {
    let ana = MusterEnv::new();
    ok(&ana, &["init", "--yes", "--machine", "ana-laptop"]);
    add_secret(&ana, "equipo/openai_api_key", "sk-invite-test-value");
    ok(&ana, &["sync", "--remote", remote.to_str().unwrap()]);
    ana
}

fn machines(env: &MusterEnv) -> toml::Table {
    let text = std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
    let manifest: toml::Table = toml::from_str(&text).unwrap();
    manifest
        .get("machines")
        .and_then(|m| m.as_table())
        .cloned()
        .unwrap_or_default()
}

#[test]
fn invited_machine_joins_once_with_its_group_secrets() {
    let (_dir, remote) = bare_remote();
    let ana = admin_with_team_secret(&remote);

    let invite = ok(
        &ana,
        &["invite", "beto", "--group", "equipo", "--wait", "0"],
    );
    let link = invite["link"].as_str().unwrap().to_string();
    assert!(link.contains("#mi1."), "{invite}");
    assert!(invite["command"]
        .as_str()
        .unwrap()
        .contains("| MUSTER_INVITE='mi1."));
    assert_eq!(invite["approved"], Value::Array(Vec::new()));

    // The new machine publishes its request and stops waiting.
    let beto = MusterEnv::new();
    let pending = ok(
        &beto,
        &["join", &link, "--name", "beto-laptop", "--wait", "0"],
    );
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["pushed"], true);

    // Any sync on the inviting admin machine approves it for the member.
    let (code, synced) = run(&ana, &["sync"]);
    assert_eq!(code, 0, "{}", synced.raw);
    assert!(
        synced.raw.to_string().contains("invite_approved"),
        "{}",
        synced.raw
    );
    let fleet = machines(&ana);
    assert!(fleet.contains_key("beto-laptop"), "{fleet:?}");

    // The same link finishes the join: agents applied, secret readable.
    let done = ok(&beto, &["join", &link, "--wait", "0"]);
    assert_eq!(done["status"], "active", "{done}");
    assert_eq!(done["machine"], "beto-laptop");
    assert_eq!(done["member"], "beto");
    let secrets: Vec<&str> = done["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(secrets, ["equipo/openai_api_key"]);
    assert!(!done["agents"].as_array().unwrap().is_empty(), "{done}");
    assert!(!done.to_string().contains("sk-invite-test-value"));

    // The link worked once: a second machine with it is never approved.
    let carol = MusterEnv::new();
    let again = ok(
        &carol,
        &["join", &link, "--name", "carol-laptop", "--wait", "0"],
    );
    assert_eq!(again["status"], "pending");
    ok(&ana, &["sync"]);
    assert!(!machines(&ana).contains_key("carol-laptop"));
}

#[test]
fn a_damaged_link_is_refused_before_anything_is_written() {
    let (_dir, remote) = bare_remote();
    let ana = admin_with_team_secret(&remote);
    let invite = ok(&ana, &["invite", "beto", "--wait", "0"]);
    let mut link = invite["link"].as_str().unwrap().to_string();
    link.truncate(link.len() - 6);

    let beto = MusterEnv::new();
    let (code, envelope) = run(&beto, &["join", &link, "--wait", "0"]);
    assert_ne!(code, 0, "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("incomplete or damaged"));
    assert!(!beto.config_dir().join("muster.toml").exists());
}

#[test]
fn a_request_with_another_proof_is_not_approved() {
    let (_dir, remote) = bare_remote();
    let ana = admin_with_team_secret(&remote);
    ok(&ana, &["invite", "beto", "--wait", "0"]);
    // A second invitation's link, with the first one's id but a wrong code.
    let other = ok(&ana, &["invite", "carol", "--wait", "0"]);
    let token = muster::invite::Token::parse(other["link"].as_str().unwrap()).unwrap();
    let forged = muster::invite::Token {
        c: "00".repeat(16),
        ..token
    };
    let mallory = MusterEnv::new();
    let pending = ok(
        &mallory,
        &["join", &forged.encode(), "--name", "mallory", "--wait", "0"],
    );
    assert_eq!(pending["status"], "pending");
    ok(&ana, &["sync"]);
    assert!(!machines(&ana).contains_key("mallory"));
}
