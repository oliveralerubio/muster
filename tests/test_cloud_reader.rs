//! Marking secrets as usable from Muster Cloud (`muster secret cloud-enable` /
//! `cloud-disable`): Cloud becomes a declared reader of the secret's group,
//! with its workspace public key fetched from Cloud's agent-key route.
//!
//! A local stub stands in for Cloud's `GET /v1/workspaces/{ws}/agent-key`; the
//! private half of its key is a real age identity, so decryption is checked
//! with the same vault code Cloud uses.
mod support;

use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};

use muster::identity::Identity;
use muster::vault::Vault;
use serde_json::Value;
use support::{Envelope, MusterEnv};

const WORKSPACE: &str = "6f1c2a52-8d0e-4b8a-9a43-2f1e8d5c7b10";
const ACCOUNT_TOKEN: &str = "mca_test_account_token";

fn on(env: &MusterEnv, config: &Path, args: &[&str]) -> (Output, Envelope) {
    let config = config.to_str().unwrap();
    let mut full = vec!["--format", "json", "--config", config];
    full.extend_from_slice(args);
    env.run_json(&full)
}

fn ok(env: &MusterEnv, config: &Path, args: &[&str]) -> Value {
    let (out, envelope) = on(env, config, args);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    assert!(envelope.ok(), "{args:?}: {}", envelope.raw);
    envelope.result().clone()
}

fn add_secret(env: &MusterEnv, config: &Path, path: &str, value: &str) {
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("muster"));
    let base = env.run(&[]);
    for (k, v) in base.get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut child = cmd
        .args(["--format", "json", "--config", config.to_str().unwrap()])
        .args(["secret", "add", path, "--value-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(value.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// `(path, Authorization header)` of each request the stub received.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Stub of Cloud's agent-key route. Serves `recipient` and records the
/// path and Authorization header of every request.
struct CloudStub {
    endpoint: String,
    recipient: Arc<Mutex<String>>,
    seen: Seen,
}

impl CloudStub {
    fn start(recipient: String) -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.server_addr().to_ip().unwrap());
        let recipient = Arc::new(Mutex::new(recipient));
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let (r, s) = (recipient.clone(), seen.clone());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let auth = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.to_string());
                let path = request.url().to_string();
                s.lock().unwrap().push((path.clone(), auth.clone()));
                let expected = format!("/v1/workspaces/{WORKSPACE}/agent-key");
                let authorized = auth.as_deref() == Some(&format!("Bearer {ACCOUNT_TOKEN}"));
                let response = if path == expected && authorized {
                    let body = serde_json::json!({
                        "workspace": WORKSPACE,
                        "recipient": *r.lock().unwrap(),
                    })
                    .to_string();
                    tiny_http::Response::from_string(body).with_header(
                        tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap(),
                    )
                } else {
                    tiny_http::Response::from_string("{}").with_status_code(404)
                };
                let _ = request.respond(response);
            }
        });
        Self {
            endpoint,
            recipient,
            seen,
        }
    }
}

/// Writes the local Cloud login and link (what `muster cloud login` and
/// `muster cloud link` leave behind) pointing at `endpoint`.
fn link_to(env: &MusterEnv, endpoint: &str) {
    let dir = env.path().join(".local/state/muster/cloud");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("account.json"),
        serde_json::json!({"endpoint": endpoint, "account_id": "acct", "token": ACCOUNT_TOKEN})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("link.json"),
        serde_json::json!({
            "endpoint": endpoint,
            "workspace": WORKSPACE,
            "device": "dev-1",
            "token": "mcd_test_device_token",
        })
        .to_string(),
    )
    .unwrap();
}

fn decrypts(config: &Path, id: &Identity, group: &str, name: &str) -> Option<String> {
    let vault = Vault::open(config).unwrap();
    vault
        .get(group, name, id)
        .ok()
        .map(|v| v.expose().to_owned())
}

fn init_with_secrets(env: &MusterEnv) -> std::path::PathBuf {
    let config = env.config_dir();
    ok(
        env,
        &config,
        &["init", "--yes", "--machine", "owner-laptop"],
    );
    add_secret(env, &config, "work/api", "WORK_SECRET_VALUE");
    add_secret(env, &config, "work/other", "WORK_OTHER_VALUE");
    add_secret(env, &config, "personal/bank", "PERSONAL_SECRET_VALUE");
    config
}

#[test]
fn cloud_enable_makes_only_the_marked_group_decryptable_and_disable_undoes_it() {
    let env = MusterEnv::new();
    let config = init_with_secrets(&env);
    let cloud = Identity::generate();
    let stub = CloudStub::start(cloud.recipient());
    link_to(&env, &stub.endpoint);

    // Before marking, Cloud can decrypt nothing.
    assert_eq!(decrypts(&config, &cloud, "work", "api"), None);

    let (out, envelope) = on(
        &env,
        &config,
        &["secret", "cloud-enable", "native://work/api"],
    );
    assert!(
        !out.status.success(),
        "enabling must ask for confirmation without --yes: {}",
        envelope.raw
    );
    assert!(
        envelope.raw.to_string().contains("confirmation required"),
        "{}",
        envelope.raw
    );

    let result = ok(
        &env,
        &config,
        &["secret", "cloud-enable", "native://work/api", "--yes"],
    );
    assert_eq!(result["group"], "work", "{result}");
    assert_eq!(result["workspace"], WORKSPACE, "{result}");
    assert_eq!(result["recipient"], cloud.recipient(), "{result}");
    let exposed: Vec<&str> = result["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(exposed, ["native://work/api", "native://work/other"]);

    // The stub saw the account bearer on the agent-key route.
    let seen = stub.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(
            |(path, auth)| path == &format!("/v1/workspaces/{WORKSPACE}/agent-key")
                && auth.as_deref() == Some(&format!("Bearer {ACCOUNT_TOKEN}"))
        ),
        "{seen:?}"
    );

    // The whole group (and only it) is decryptable by the Cloud identity.
    assert_eq!(
        decrypts(&config, &cloud, "work", "api").as_deref(),
        Some("WORK_SECRET_VALUE")
    );
    assert_eq!(
        decrypts(&config, &cloud, "work", "other").as_deref(),
        Some("WORK_OTHER_VALUE")
    );
    assert_eq!(decrypts(&config, &cloud, "personal", "bank"), None);

    // The manifest declares Cloud as a reader of `work`.
    let manifest = std::fs::read_to_string(config.join("muster.toml")).unwrap();
    let parsed: toml::Table = manifest.parse().unwrap();
    assert_eq!(parsed["cloud"]["workspace"].as_str(), Some(WORKSPACE));
    assert_eq!(
        parsed["cloud"]["recipient"].as_str(),
        Some(cloud.recipient().as_str())
    );
    assert_eq!(
        parsed["cloud"]["groups"].as_array().unwrap(),
        &vec![toml::Value::String("work".into())]
    );

    // `secret list` shows which secrets Cloud can use.
    let list = ok(&env, &config, &["secret", "list"]);
    let cloud_flag = |reference: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|s| s["reference"] == reference)
            .map(|s| s["cloud"].clone())
            .unwrap()
    };
    assert_eq!(cloud_flag("native://work/api"), Value::Bool(true));
    assert_eq!(cloud_flag("native://work/other"), Value::Bool(true));
    assert_eq!(cloud_flag("native://personal/bank"), Value::Bool(false));
    let text = env
        .run(&["--config", config.to_str().unwrap(), "secret", "list"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("usable from Muster Cloud"), "{text}");

    // Unmarking re-encrypts the group without Cloud: the new version is no
    // longer decryptable by it, and the result says to rotate.
    let result = ok(
        &env,
        &config,
        &["secret", "cloud-disable", "native://work/api", "--yes"],
    );
    assert_eq!(result["group"], "work", "{result}");
    assert!(
        result["advice"]
            .as_str()
            .unwrap_or_default()
            .contains("Rotate"),
        "{result}"
    );
    assert_eq!(decrypts(&config, &cloud, "work", "api"), None);
    assert_eq!(decrypts(&config, &cloud, "work", "other"), None);
    let manifest = std::fs::read_to_string(config.join("muster.toml")).unwrap();
    assert!(!manifest.contains("[cloud]"), "{manifest}");
    let list = ok(&env, &config, &["secret", "list"]);
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|s| s["cloud"] == Value::Bool(false)),
        "{list}"
    );
    // The owner still reads the secret.
    let value = ok(
        &env,
        &config,
        &["secret", "get", "native://work/api", "--reveal", "--yes"],
    );
    assert_eq!(value, "WORK_SECRET_VALUE");
}

#[test]
fn cloud_enable_refuses_a_different_key_for_the_declared_workspace() {
    let env = MusterEnv::new();
    let config = init_with_secrets(&env);
    let cloud = Identity::generate();
    let stub = CloudStub::start(cloud.recipient());
    link_to(&env, &stub.endpoint);
    ok(
        &env,
        &config,
        &["secret", "cloud-enable", "native://work/api", "--yes"],
    );
    let before = std::fs::read_to_string(config.join("muster.toml")).unwrap();

    // Cloud now answers with another key: the CLI never swaps it silently.
    let impostor = Identity::generate();
    *stub.recipient.lock().unwrap() = impostor.recipient();
    let (out, envelope) = on(
        &env,
        &config,
        &["secret", "cloud-enable", "native://personal/bank", "--yes"],
    );
    assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    assert!(
        envelope.raw.to_string().contains("recipient"),
        "{}",
        envelope.raw
    );
    assert_eq!(
        std::fs::read_to_string(config.join("muster.toml")).unwrap(),
        before
    );
    assert_eq!(decrypts(&config, &impostor, "personal", "bank"), None);
    assert_eq!(decrypts(&config, &cloud, "personal", "bank"), None);
}

#[test]
fn cloud_enable_only_accepts_native_references() {
    let env = MusterEnv::new();
    let config = init_with_secrets(&env);
    let stub = CloudStub::start(Identity::generate().recipient());
    link_to(&env, &stub.endpoint);
    let (out, envelope) = on(
        &env,
        &config,
        &["secret", "cloud-enable", "env://OPENAI_API_KEY", "--yes"],
    );
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(
        envelope.raw.to_string().contains("only native:// secrets"),
        "{}",
        envelope.raw
    );
    assert!(stub.seen.lock().unwrap().is_empty());
}

#[test]
fn cloud_enable_needs_a_team_admin() {
    let owner = MusterEnv::new();
    let alice = MusterEnv::new();
    let config = init_with_secrets(&owner);
    ok(
        &owner,
        &config,
        &["member", "add", "alice", "--role", "member"],
    );
    ok(&owner, &config, &["member", "approve", "alice", "--yes"]);
    ok(&alice, &config, &["enroll", "--name", "alice-laptop"]);
    ok(
        &owner,
        &config,
        &["approve", "alice-laptop", "--member", "alice", "--yes"],
    );
    let stub = CloudStub::start(Identity::generate().recipient());
    link_to(&alice, &stub.endpoint);
    let (out, envelope) = on(
        &alice,
        &config,
        &["secret", "cloud-enable", "native://work/api", "--yes"],
    );
    assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    assert!(
        envelope.raw.to_string().contains("admin"),
        "{}",
        envelope.raw
    );
    let manifest = std::fs::read_to_string(config.join("muster.toml")).unwrap();
    assert!(!manifest.contains("[cloud]"), "{manifest}");
}
