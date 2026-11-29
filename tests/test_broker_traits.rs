//! `secret_fetch` logic against in-memory stores: no files, no network, no
//! `Context`. This is the seam Muster Cloud plugs PostgreSQL into.

use std::collections::BTreeMap;
use std::sync::Mutex;

use muster::broker::{
    Approval, ApprovalStore, AuditSink, Broker, BrokerError, CredentialResolver, FetchEvent,
    FetchRequest, IdentityStatus, IdentityStore, Inbound, Limits, Outbound, PolicyStore, Transport,
    TransportError,
};
use muster::errors::MusterError;
use muster::manifest::{Manifest, SecretPolicy};
use muster::secrets::{SecretRef, SecretValue};

const TOKEN: &str = "gho_FAKEinMemory/Token+0123456789";

struct Policies(BTreeMap<String, SecretPolicy>);
impl PolicyStore for Policies {
    fn policy(&self, reference: &str) -> Result<Option<SecretPolicy>, MusterError> {
        Ok(self.0.get(reference).cloned())
    }
}

struct Identities(Mutex<BTreeMap<String, IdentityStatus>>);
impl IdentityStore for Identities {
    fn status(&self, agent: &str) -> Result<IdentityStatus, MusterError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(agent)
            .copied()
            .unwrap_or(IdentityStatus::Unknown))
    }
}

#[derive(Default)]
struct Approvals {
    granted: Mutex<Vec<(String, String)>>,
    requests: Mutex<Vec<(String, String)>>,
}
impl ApprovalStore for Approvals {
    fn check(&self, reference: &str, agent: &str, _ttl: i64) -> Result<Approval, MusterError> {
        let key = (reference.to_owned(), agent.to_owned());
        if self.granted.lock().unwrap().contains(&key) {
            return Ok(Approval::Granted);
        }
        self.requests.lock().unwrap().push(key);
        Ok(Approval::Pending {
            request_id: "req-in-memory-1".into(),
        })
    }
}

#[derive(Default)]
struct Audit(Mutex<Vec<FetchEvent>>);
impl AuditSink for Audit {
    fn record(&self, event: &FetchEvent) -> Result<(), MusterError> {
        self.0.lock().unwrap().push(event.clone());
        Ok(())
    }
}

struct Vault;
impl CredentialResolver for Vault {
    fn resolve(&self, reference: &SecretRef) -> Result<Option<SecretValue>, MusterError> {
        Ok((reference.as_str() == "native://app/gh").then(|| SecretValue::new(TOKEN.into())))
    }
}

/// A connection-style resolver placed before the vault, like B's OAuth hook.
struct Connections;
impl CredentialResolver for Connections {
    fn resolve(&self, reference: &SecretRef) -> Result<Option<SecretValue>, MusterError> {
        Ok((reference.as_str() == "native://app/conn")
            .then(|| SecretValue::new("ya29.FAKE-oauth-access".into())))
    }
}

#[derive(Default)]
struct FakeNet(Mutex<Vec<Outbound>>);
impl Transport for FakeNet {
    fn send(&self, request: &Outbound, _limits: &Limits) -> Result<Inbound, TransportError> {
        self.0.lock().unwrap().push(request.clone());
        let auth = request
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        Ok(Inbound {
            status: 200,
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("Set-Cookie".into(), format!("t={auth}")),
            ],
            body: format!("{{\"you_sent\":\"{auth}\"}}").into_bytes(),
        })
    }
}

fn policies() -> Policies {
    let manifest = Manifest::parse(
        r#"version = 1
remote_agents = ["claude-web", "revoked-bot"]

[secrets."native://app/gh"]
allow = ["claude-web", "revoked-bot"]
service = "github"

[secrets."native://app/conn"]
allow = ["claude-web"]
service = "google"

[secrets."native://app/each"]
allow = ["claude-web"]
approval = "each"
service = "github"
"#,
        "memory",
    )
    .expect("manifest");
    Policies(manifest.secrets)
}

fn identities() -> Identities {
    Identities(Mutex::new(BTreeMap::from([
        ("claude-web".to_owned(), IdentityStatus::Active),
        ("revoked-bot".to_owned(), IdentityStatus::Revoked),
    ])))
}

fn request(reference: &str, url: &str) -> FetchRequest {
    FetchRequest {
        reference: reference.into(),
        method: "GET".into(),
        url: url.into(),
        headers: vec![("Accept".into(), "application/vnd.github+json".into())],
        body: None,
    }
}

#[test]
fn secret_fetch_runs_on_in_memory_stores() {
    let (policies, identities, approvals, audit, net) = (
        policies(),
        identities(),
        Approvals::default(),
        Audit::default(),
        FakeNet::default(),
    );
    let broker = Broker {
        policies: &policies,
        identities: &identities,
        approvals: &approvals,
        audit: &audit,
        credentials: &[&Connections, &Vault],
        transport: &net,
        limits: Limits::default(),
    };

    // The github catalog entry: api.github.com, bearer header, no hosts written.
    let response = broker
        .fetch(
            "claude-web",
            request("native://app/gh", "https://api.github.com/user"),
        )
        .expect("allowed");
    assert_eq!(response.status, 200);
    assert!(!response.body.contains(TOKEN), "{}", response.body);
    assert!(response.body.contains("redacted"));
    assert!(response.redacted);
    assert!(!response.headers.contains_key("set-cookie"));
    let sent = net.0.lock().unwrap().last().cloned().unwrap();
    assert_eq!(sent.host, "api.github.com");
    assert!(!sent.private_network);
    assert!(sent
        .headers
        .iter()
        .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {TOKEN}")));

    // The first resolver that knows a reference wins (connections before vault).
    broker
        .fetch(
            "claude-web",
            request(
                "native://app/conn",
                "https://www.googleapis.com/drive/v3/files",
            ),
        )
        .expect("connection credential");
    let sent = net.0.lock().unwrap().last().cloned().unwrap();
    assert!(sent
        .headers
        .iter()
        .any(|(k, v)| k == "Authorization" && v == "Bearer ya29.FAKE-oauth-access"));

    let denied = |agent: &str, reference: &str, url: &str| -> BrokerError {
        let before = net.0.lock().unwrap().len();
        let err = broker
            .fetch(agent, request(reference, url))
            .expect_err("denied");
        assert_eq!(
            net.0.lock().unwrap().len(),
            before,
            "nothing sent for {url}"
        );
        assert!(!err.message.contains(TOKEN));
        err
    };
    assert_eq!(
        denied("claude-web", "native://app/gh", "https://evil.example/user").code,
        "fetch_host_not_allowed"
    );
    assert_eq!(
        denied(
            "revoked-bot",
            "native://app/gh",
            "https://api.github.com/user"
        )
        .code,
        "identity_revoked"
    );
    assert_eq!(
        denied("stranger", "native://app/gh", "https://api.github.com/user").code,
        "identity_unknown"
    );
    assert_eq!(
        denied(
            "claude-web",
            "native://app/gh",
            "https://169.254.169.254/latest"
        )
        .code,
        "fetch_host_not_allowed"
    );
    let pending = denied(
        "claude-web",
        "native://app/each",
        "https://api.github.com/user",
    );
    assert_eq!(pending.code, "secret_approval_required");
    assert_eq!(pending.request_id.as_deref(), Some("req-in-memory-1"));
    approvals
        .granted
        .lock()
        .unwrap()
        .push(("native://app/each".into(), "claude-web".into()));
    // Approved: the vault has no value for it, which is a plain failure.
    let missing = broker
        .fetch(
            "claude-web",
            request("native://app/each", "https://api.github.com/user"),
        )
        .expect_err("no credential");
    assert_eq!(missing.code, "secret_not_found");

    // Every call, allowed or denied, is in the audit sink, without values.
    let events = audit.0.lock().unwrap();
    assert_eq!(events.len(), 8, "{events:?}");
    assert_eq!(events[0].outcome.as_str(), "allowed");
    assert_eq!(events[0].status, Some(200));
    assert_eq!(events[0].host, "api.github.com");
    assert_eq!(events[0].path, "/user");
    assert_eq!(events[2].reason.as_deref(), Some("fetch_host_not_allowed"));
    assert_eq!(events[3].reason.as_deref(), Some("identity_revoked"));
    assert!(format!("{events:?}").find(TOKEN).is_none());
}
