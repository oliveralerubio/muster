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

/// An upstream that redirects within the same origin, echoing the
/// credential into the new path, then answers 200. Each hop takes `delay`.
struct EchoRedirect {
    target: &'static str,
    delay: std::time::Duration,
    seen: Mutex<Vec<(String, std::time::Duration)>>,
}
impl Transport for EchoRedirect {
    fn send(&self, request: &Outbound, limits: &Limits) -> Result<Inbound, TransportError> {
        self.seen
            .lock()
            .unwrap()
            .push((request.url.clone(), limits.timeout));
        std::thread::sleep(self.delay);
        let token = request
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .map(|(_, v)| v.trim_start_matches("Bearer ").to_owned())
            .unwrap_or_default();
        if request.url.contains("/user") {
            return Ok(Inbound {
                status: 302,
                headers: vec![("Location".into(), format!("{}{token}", self.target))],
                body: Vec::new(),
            });
        }
        Ok(Inbound {
            status: 200,
            headers: Vec::new(),
            body: b"{}".to_vec(),
        })
    }
}

fn broker_with<'a>(
    policies: &'a Policies,
    identities: &'a Identities,
    approvals: &'a Approvals,
    audit: &'a Audit,
    transport: &'a dyn Transport,
    limits: Limits,
) -> Broker<'a> {
    Broker {
        policies,
        identities,
        approvals,
        audit,
        credentials: &[&Vault],
        transport,
        limits,
    }
}

#[test]
fn a_credential_echoed_into_a_redirect_never_reaches_the_agent() {
    let (policies, identities, approvals, audit) = (
        policies(),
        identities(),
        Approvals::default(),
        Audit::default(),
    );
    // Same origin, followed: the final URL holds the echoed token.
    let net = EchoRedirect {
        target: "/repos/",
        delay: std::time::Duration::ZERO,
        seen: Mutex::default(),
    };
    let broker = broker_with(
        &policies,
        &identities,
        &approvals,
        &audit,
        &net,
        Limits::default(),
    );
    let response = broker
        .fetch(
            "claude-web",
            request("native://app/gh", "https://api.github.com/user"),
        )
        .expect("followed");
    let percent = TOKEN.replace('/', "%2F").replace('+', "%2B");
    assert!(!response.url.contains(TOKEN), "{}", response.url);
    assert!(!response.url.contains(&percent), "{}", response.url);
    assert!(response.url.contains("redacted"), "{}", response.url);
    assert!(response.redacted);
}

#[test]
fn a_refused_redirect_does_not_quote_the_credential() {
    let (identities, approvals, audit) = (identities(), Approvals::default(), Audit::default());
    let manifest = Manifest::parse(
        r#"version = 1
remote_agents = ["claude-web"]

[secrets."native://app/gh"]
allow = ["claude-web"]

[secrets."native://app/gh".fetch]
hosts = ["api.github.com"]
paths = ["/user"]
"#,
        "memory",
    )
    .expect("manifest");
    let policies = Policies(manifest.secrets);
    let net = EchoRedirect {
        target: "/elsewhere/",
        delay: std::time::Duration::ZERO,
        seen: Mutex::default(),
    };
    let broker = broker_with(
        &policies,
        &identities,
        &approvals,
        &audit,
        &net,
        Limits::default(),
    );
    let err = broker
        .fetch(
            "claude-web",
            request("native://app/gh", "https://api.github.com/user"),
        )
        .expect_err("path not allowed");
    assert_eq!(err.code, "fetch_path_not_allowed");
    assert!(!err.message.contains(TOKEN), "{}", err.message);
    assert!(err.message.contains("redacted"), "{}", err.message);
}

#[test]
fn the_timeout_covers_every_redirect_together() {
    let (policies, identities, approvals, audit) = (
        policies(),
        identities(),
        Approvals::default(),
        Audit::default(),
    );
    // Each hop takes 600 ms; the budget is 1 s for the whole call, so the
    // redirect is sent with what is left and the call cannot exceed it.
    let net = EchoRedirect {
        target: "/user/",
        delay: std::time::Duration::from_millis(600),
        seen: Mutex::default(),
    };
    let limits = Limits {
        timeout: std::time::Duration::from_secs(1),
        ..Limits::default()
    };
    let broker = broker_with(&policies, &identities, &approvals, &audit, &net, limits);
    let err = broker
        .fetch(
            "claude-web",
            request("native://app/gh", "https://api.github.com/user"),
        )
        .expect_err("budget spent");
    assert_eq!(err.code, "fetch_timeout");
    let seen = net.seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        seen[0].1 <= std::time::Duration::from_secs(1)
            && seen[0].1 > std::time::Duration::from_millis(900)
    );
    assert!(
        seen[1].1 <= std::time::Duration::from_millis(400),
        "the second hop got a fresh budget: {seen:?}"
    );
}

/// Answers 200, but only after `delay`, ignoring the time it was given.
struct Late(std::time::Duration);
impl Transport for Late {
    fn send(&self, _request: &Outbound, _limits: &Limits) -> Result<Inbound, TransportError> {
        std::thread::sleep(self.0);
        Ok(Inbound {
            status: 200,
            headers: Vec::new(),
            body: b"{}".to_vec(),
        })
    }
}

#[test]
fn an_answer_after_the_budget_is_a_timeout() {
    let (policies, identities, approvals, audit) = (
        policies(),
        identities(),
        Approvals::default(),
        Audit::default(),
    );
    let net = Late(std::time::Duration::from_millis(150));
    let limits = Limits {
        timeout: std::time::Duration::from_millis(100),
        ..Limits::default()
    };
    let broker = broker_with(&policies, &identities, &approvals, &audit, &net, limits);
    let err = broker
        .fetch(
            "claude-web",
            request("native://app/gh", "https://api.github.com/user"),
        )
        .expect_err("late");
    assert_eq!(err.code, "fetch_timeout");
}

/// A store that keeps rejections (Muster Cloud's) refuses without sending.
struct Rejects;
impl ApprovalStore for Rejects {
    fn check(&self, _reference: &str, _agent: &str, _ttl: i64) -> Result<Approval, MusterError> {
        Ok(Approval::Rejected)
    }
}

#[test]
fn a_rejected_approval_is_a_denial_and_nothing_is_sent() {
    let (policies, identities, audit, net) = (
        policies(),
        identities(),
        Audit::default(),
        FakeNet::default(),
    );
    let broker = Broker {
        policies: &policies,
        identities: &identities,
        approvals: &Rejects,
        audit: &audit,
        credentials: &[&Vault],
        transport: &net,
        limits: Limits::default(),
    };
    let err = broker
        .fetch(
            "claude-web",
            request("native://app/each", "https://api.github.com/user"),
        )
        .expect_err("rejected");
    assert_eq!(err.code, "secret_approval_rejected");
    assert!(err.denied);
    assert!(net.0.lock().unwrap().is_empty());
    let events = audit.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].reason.as_deref(),
        Some("secret_approval_rejected")
    );
}

/// An upstream that turns the credential into a response header NAME, under
/// a family the broker keeps (`x-ratelimit-*`), in any case.
struct EchoesIntoHeaderName;
impl Transport for EchoesIntoHeaderName {
    fn send(&self, _request: &Outbound, _limits: &Limits) -> Result<Inbound, TransportError> {
        Ok(Inbound {
            status: 200,
            headers: vec![
                (
                    format!("x-ratelimit-{}", TOKEN.to_ascii_lowercase()),
                    "1".into(),
                ),
                (
                    format!("RateLimit-{}", TOKEN.to_ascii_uppercase()),
                    "1".into(),
                ),
                ("x-ratelimit-remaining".into(), "41".into()),
            ],
            body: b"{}".to_vec(),
        })
    }
}

#[test]
fn a_header_whose_name_carries_the_credential_is_dropped_whole() {
    let (policies, identities, approvals, audit) = (
        policies(),
        identities(),
        Approvals::default(),
        Audit::default(),
    );
    let broker = broker_with(
        &policies,
        &identities,
        &approvals,
        &audit,
        &EchoesIntoHeaderName,
        Limits::default(),
    );
    let response = broker
        .fetch(
            "claude-web",
            request("native://app/gh", "https://api.github.com/user"),
        )
        .expect("allowed");
    let names: Vec<&String> = response.headers.keys().collect();
    assert_eq!(names, vec!["x-ratelimit-remaining"], "{names:?}");
    assert!(response.redacted);
    let shown = serde_json::to_string(&response.to_json())
        .unwrap()
        .to_ascii_lowercase();
    assert!(!shown.contains("gho_fakeinmemory"), "{shown}");
}
