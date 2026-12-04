//! The credential broker behind `secret_fetch`: an agent names a secret and
//! an HTTP request, Muster checks the policy, attaches the credential itself,
//! makes the call and returns the response with the value removed. The agent
//! never receives the value.
//!
//! The logic talks only to the traits below, never to `Context` or the file
//! system, so the self-hosted server ([`local`]) and Muster Cloud (PostgreSQL)
//! plug in their own stores:
//!
//! - [`PolicyStore`]: allow, approval and usage rule of a secret.
//! - [`IdentityStore`]: whether an agent identity is active.
//! - [`ApprovalStore`]: approvals and leases for `approval = "each"`.
//! - [`AuditSink`]: one [`FetchEvent`] per call, accepted or refused.
//! - [`CredentialResolver`]: the value of a reference; a chain, so OAuth
//!   connections can answer before the vault.
//! - [`Transport`]: the HTTP call ([`net::HttpTransport`] in production).
//!
//! Checks run in the order of the shared contract: identity, `allow`,
//! `approval`, then the destination against the usage rule.

pub mod local;
pub mod net;
pub mod rule;
pub mod scrub;
pub mod services;

use std::collections::BTreeMap;
use std::time::Duration;

use crate::errors::MusterError;
use crate::manifest::{SecretApproval, SecretPolicy};
use crate::secrets::{SecretRef, SecretValue};

use rule::{Injection, Rule, Target};

/// Resolves the policy of a secret reference.
pub trait PolicyStore {
    /// `None` when the reference has no `[secrets."<ref>"]` entry.
    fn policy(&self, reference: &str) -> Result<Option<SecretPolicy>, MusterError>;
}

/// State of an agent identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityStatus {
    Active,
    Revoked,
    Unknown,
}

/// Agent identities: remote identities and, in self-host, local adapter ids.
pub trait IdentityStore {
    fn status(&self, agent: &str) -> Result<IdentityStatus, MusterError>;
}

/// Outcome of an approval check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Granted,
    /// A human must approve this request id first.
    Pending {
        request_id: String,
    },
    /// A human rejected this agent's use of the secret (stores that keep
    /// rejections, such as Muster Cloud's).
    Rejected,
}

/// Approvals and leases for `approval = "each"`.
pub trait ApprovalStore {
    /// `Granted` when a live lease exists; otherwise the pending request
    /// (created if none is pending). `ttl_seconds` is the policy TTL.
    fn check(
        &self,
        reference: &str,
        agent: &str,
        ttl_seconds: i64,
    ) -> Result<Approval, MusterError>;
}

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The upstream answered (any status).
    Allowed,
    /// A policy check refused it; nothing was sent with the credential.
    Denied,
    /// Allowed, but the request failed (timeout, DNS, size limit).
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Denied => "denied",
            Self::Failed => "failed",
        }
    }
}

/// One audit event. It never holds a value or a query string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchEvent {
    pub agent: String,
    pub reference: String,
    pub method: String,
    /// `host` or `host:port`, empty when the URL did not parse.
    pub host: String,
    /// The path without the query.
    pub path: String,
    pub status: Option<u16>,
    pub outcome: Outcome,
    /// The refusal or failure code.
    pub reason: Option<String>,
}

pub trait AuditSink {
    fn record(&self, event: &FetchEvent) -> Result<(), MusterError>;
}

/// One link of the credential chain.
pub trait CredentialResolver {
    /// `None` when this resolver does not handle the reference.
    fn resolve(&self, reference: &SecretRef) -> Result<Option<SecretValue>, MusterError>;
}

/// A request ready for the network, credential attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outbound {
    pub method: String,
    pub url: String,
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// The rule permits loopback and private addresses.
    pub private_network: bool,
}

/// What the upstream answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A network failure, with a stable code (`fetch_timeout`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub code: &'static str,
    pub message: String,
}

pub trait Transport {
    /// Send one request without following redirects. Implementations check
    /// the resolved addresses (see [`net::checked_addresses`]).
    fn send(&self, request: &Outbound, limits: &Limits) -> Result<Inbound, TransportError>;
}

/// Limits of one fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Total time for the whole exchange: DNS, every redirect and the body.
    pub timeout: Duration,
    pub max_response_bytes: usize,
    pub max_request_bytes: usize,
    pub max_redirects: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_response_bytes: 1024 * 1024,
            max_request_bytes: 1024 * 1024,
            max_redirects: 5,
        }
    }
}

/// What the agent asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub reference: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// What the agent receives. Never holds the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResponse {
    pub status: u16,
    /// Final URL after same-origin redirects, without its query.
    pub url: String,
    /// Filtered, lowercase names.
    pub headers: BTreeMap<String, String>,
    pub body: String,
    /// `utf-8`, or `base64` for a binary body.
    pub body_encoding: &'static str,
    /// Some form of the value was removed from the response.
    pub redacted: bool,
}

impl FetchResponse {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "status": self.status,
            "url": self.url,
            "headers": self.headers,
            "body": self.body,
            "body_encoding": self.body_encoding,
            "redacted": self.redacted,
        })
    }
}

/// A refusal or failure, with a stable code and the next step for a human.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerError {
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
    /// The pending approval request, for `secret_approval_required`.
    pub request_id: Option<String>,
    /// A policy refusal (exit 5), as opposed to a failed request (exit 1).
    pub denied: bool,
}

impl BrokerError {
    pub fn denied(code: &'static str, message: String, hint: Option<String>) -> Self {
        Self {
            code,
            message,
            hint,
            request_id: None,
            denied: true,
        }
    }

    fn failed(code: &'static str, message: String) -> Self {
        Self {
            code,
            message,
            hint: None,
            request_id: None,
            denied: false,
        }
    }

    pub(crate) fn with_code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }

    fn from_error(err: &MusterError) -> Self {
        let code = match err.code() {
            "secret_not_found" | "not_found" => "secret_not_found",
            _ => "fetch_failed",
        };
        Self::failed(code, err.to_string())
    }
}

impl From<BrokerError> for MusterError {
    fn from(err: BrokerError) -> Self {
        let base = if err.denied {
            MusterError::Security(err.message)
        } else {
            MusterError::Operational(err.message)
        };
        base.with_diagnostic(err.code, err.hint)
    }
}

/// Response headers an agent may see. Everything else is dropped: cookies,
/// hop-by-hop headers and anything that could echo a credential.
fn keep_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "content-type"
            | "content-language"
            | "content-disposition"
            | "content-range"
            | "accept-ranges"
            | "cache-control"
            | "etag"
            | "last-modified"
            | "expires"
            | "date"
            | "link"
            | "location"
            | "retry-after"
            | "request-id"
            | "x-request-id"
            | "x-github-request-id"
            | "x-total-count"
            | "www-authenticate"
    ) || name.starts_with("x-ratelimit-")
        || name.starts_with("ratelimit")
}

/// The broker for one call, over borrowed stores.
pub struct Broker<'a> {
    pub policies: &'a dyn PolicyStore,
    pub identities: &'a dyn IdentityStore,
    pub approvals: &'a dyn ApprovalStore,
    pub audit: &'a dyn AuditSink,
    /// Tried in order; the first `Some` wins.
    pub credentials: &'a [&'a dyn CredentialResolver],
    pub transport: &'a dyn Transport,
    pub limits: Limits,
}

impl Broker<'_> {
    /// Run one `secret_fetch` call for `agent` and record it.
    pub fn fetch(&self, agent: &str, request: FetchRequest) -> Result<FetchResponse, BrokerError> {
        let target = rule::parse_url(&request.url).ok();
        let mut event = FetchEvent {
            agent: agent.to_owned(),
            reference: request.reference.clone(),
            method: request.method.to_ascii_uppercase(),
            host: target.as_ref().map(Target::authority).unwrap_or_default(),
            path: target.as_ref().map(|t| t.path.clone()).unwrap_or_default(),
            status: None,
            outcome: Outcome::Denied,
            reason: None,
        };
        let result = self.run(agent, &request);
        match &result {
            Ok(response) => {
                event.outcome = Outcome::Allowed;
                event.status = Some(response.status);
            }
            Err(err) => {
                event.outcome = if err.denied {
                    Outcome::Denied
                } else {
                    Outcome::Failed
                };
                event.reason = Some(err.code.to_owned());
            }
        }
        // A call that cannot be recorded is not returned.
        self.audit.record(&event).map_err(|e| {
            BrokerError::failed("audit_failed", format!("cannot record the fetch: {e}"))
        })?;
        result
    }

    fn run(&self, agent: &str, request: &FetchRequest) -> Result<FetchResponse, BrokerError> {
        let reference = &request.reference;
        // 1. The identity is active.
        match self
            .identities
            .status(agent)
            .map_err(|e| BrokerError::from_error(&e))?
        {
            IdentityStatus::Active => {}
            IdentityStatus::Revoked => {
                return Err(BrokerError::denied(
                    "identity_revoked",
                    format!("the agent identity `{agent}` has been revoked"),
                    Some(format!(
                        "Ask the user to issue a new token: `muster remote-agent add {agent}`."
                    )),
                ))
            }
            IdentityStatus::Unknown => {
                return Err(BrokerError::denied(
                    "identity_unknown",
                    format!("`{agent}` is not a known agent identity"),
                    Some(format!(
                        "Ask the user to create it: `muster remote-agent add {agent}`."
                    )),
                ))
            }
        }
        let parsed = SecretRef::parse(reference)
            .map_err(|e| BrokerError::denied("invalid_reference", e.to_string(), None))?;
        // 2. The secret's allow list grants the agent.
        let policy = self
            .policies
            .policy(parsed.as_str())
            .map_err(|e| BrokerError::from_error(&e))?;
        let Some(policy) = policy.filter(|p| p.allows(agent, None)) else {
            let allowed = self
                .policies
                .policy(parsed.as_str())
                .ok()
                .flatten()
                .map_or_else(|| "none".to_owned(), |p| p.allowed_text());
            return Err(BrokerError::denied(
                "secret_not_allowed_for_agent",
                format!("{reference} is not allowed for {agent}; allowed: {allowed}"),
                Some(format!(
                    "Ask the user to run `muster secret allow {reference} --entry {agent}`."
                )),
            ));
        };
        // 3. Approval each: a live lease, or a pending request.
        if policy.approval == SecretApproval::Each {
            let ttl =
                crate::secret_leases::parse_ttl(policy.approval_ttl.as_deref().unwrap_or("15m"))
                    .map_err(|e| BrokerError::from_error(&e))?;
            match self
                .approvals
                .check(parsed.as_str(), agent, ttl)
                .map_err(|e| BrokerError::from_error(&e))?
            {
                Approval::Granted => {}
                Approval::Rejected => {
                    return Err(BrokerError::denied(
                        "secret_approval_rejected",
                        format!("a human rejected {agent}'s use of {reference}"),
                        None,
                    ))
                }
                Approval::Pending { request_id } => {
                    return Err(BrokerError {
                        code: "secret_approval_required",
                        message: format!(
                            "human approval required for {agent} to use {reference}; pending \
                             request {request_id}. Retry after the user approves it."
                        ),
                        hint: Some(format!("muster secret approve {request_id}")),
                        request_id: Some(request_id),
                        denied: true,
                    })
                }
            }
        }
        // 4. The destination matches the usage rule.
        let Some(rule) = rule::resolve(&policy) else {
            return Err(BrokerError::denied(
                "fetch_rule_missing",
                format!("{reference} has no usage rule, so secret_fetch cannot send it anywhere"),
                Some(format!(
                    "Ask the user to add `service = \"<id>\"` (see `muster secret services`) or \
                     a [secrets.\"{reference}\".fetch] rule with its hosts to muster.toml."
                )),
            ));
        };
        let method = request.method.to_ascii_uppercase();
        if !rule::METHODS.contains(&method.as_str()) {
            return Err(BrokerError::denied(
                "fetch_method_not_allowed",
                format!(
                    "method `{}` is not supported (use one of {})",
                    request.method,
                    rule::METHODS.join(", ")
                ),
                None,
            ));
        }
        let target = rule::parse_url(&request.url)?;
        check_destination(&rule, &target, &method, reference)?;
        let headers = agent_headers(&rule, &request.headers)?;
        if let (Injection::Query(name), Some(query)) = (&rule.injection, &target.query) {
            if query
                .split('&')
                .any(|pair| pair.split('=').next() == Some(name.as_str()))
            {
                return Err(BrokerError::denied(
                    "fetch_header_reserved",
                    format!(
                        "the query parameter `{name}` carries the credential and is set by Muster"
                    ),
                    None,
                ));
            }
        }
        let body = request.body.as_ref().map(|b| b.as_bytes().to_vec());
        if body
            .as_ref()
            .is_some_and(|b| b.len() > self.limits.max_request_bytes)
        {
            return Err(BrokerError::denied(
                "fetch_request_too_large",
                format!(
                    "the request body is larger than {} bytes",
                    self.limits.max_request_bytes
                ),
                None,
            ));
        }
        // The credential, from the first resolver that knows the reference.
        let mut value = None;
        for resolver in self.credentials {
            if let Some(found) = resolver
                .resolve(&parsed)
                .map_err(|e| BrokerError::from_error(&e))?
            {
                value = Some(found);
                break;
            }
        }
        let Some(value) = value else {
            return Err(BrokerError::failed(
                "secret_not_found",
                format!("{reference} has no value on this server"),
            ));
        };
        let scrubber = scrub::Scrubber::new(
            reference,
            &value,
            &injected_materials(&rule.injection, &value),
        );
        self.send(
            &rule, target, method, headers, body, &value, &scrubber, reference,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        rule: &Rule,
        mut target: Target,
        mut method: String,
        headers: Vec<(String, String)>,
        mut body: Option<Vec<u8>>,
        value: &SecretValue,
        scrubber: &scrub::Scrubber,
        reference: &str,
    ) -> Result<FetchResponse, BrokerError> {
        let mut hops = 0;
        let deadline = crate::platform::time::Instant::now() + self.limits.timeout;
        loop {
            // One budget for the whole call, not a fresh one per redirect.
            let remaining =
                deadline.saturating_duration_since(crate::platform::time::Instant::now());
            if remaining.is_zero() {
                return Err(BrokerError::failed(
                    "fetch_timeout",
                    format!(
                        "the request took longer than {} seconds",
                        self.limits.timeout.as_secs()
                    ),
                ));
            }
            let limits = Limits {
                timeout: remaining,
                ..self.limits
            };
            let outbound = outbound(rule, &target, &method, &headers, body.clone(), value);
            let inbound = self.transport.send(&outbound, &limits).map_err(|e| {
                let (message, _) = scrubber.text(&e.message);
                let mut err = BrokerError::failed(e.code, message);
                // Address refusals are policy decisions, not failures.
                err.denied = matches!(
                    e.code,
                    "fetch_destination_private"
                        | "fetch_destination_blocked"
                        | "fetch_https_required"
                );
                err
            })?;
            // A transport that answers after the budget is spent does not
            // count: the call has already timed out.
            if crate::platform::time::Instant::now() > deadline {
                return Err(BrokerError::failed(
                    "fetch_timeout",
                    format!(
                        "the request took longer than {} seconds",
                        self.limits.timeout.as_secs()
                    ),
                ));
            }
            let location = inbound
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .map(|(_, v)| v.clone());
            let redirect = matches!(inbound.status, 301 | 302 | 303 | 307 | 308);
            if let (true, Some(location)) = (redirect, location) {
                let (shown, _) = scrubber.text(&location);
                let next = rule::join(&target, &location).map_err(|_| {
                    BrokerError::denied(
                        "fetch_redirect_refused",
                        format!(
                            "the upstream redirected to `{}`, which is not a valid URL",
                            short(&shown)
                        ),
                        None,
                    )
                })?;
                if next.origin() != target.origin() {
                    return Err(BrokerError::denied(
                        "fetch_redirect_refused",
                        format!(
                            "the upstream redirected to another origin ({}); Muster does not \
                             follow it with the credential",
                            short(&strip_query(&shown))
                        ),
                        Some(
                            "If that URL needs no credential (for example a signed download \
                             link), fetch it directly without secret_fetch."
                                .into(),
                        ),
                    ));
                }
                hops += 1;
                if hops > self.limits.max_redirects {
                    return Err(BrokerError::failed(
                        "fetch_too_many_redirects",
                        format!("more than {} redirects", self.limits.max_redirects),
                    ));
                }
                if inbound.status == 303
                    || (matches!(inbound.status, 301 | 302) && method != "GET" && method != "HEAD")
                {
                    method = "GET".into();
                    body = None;
                }
                // The Location came from the upstream: scrub what the
                // refusal quotes from it.
                check_destination(rule, &next, &method, reference).map_err(|mut err| {
                    err.message = scrubber.text(&err.message).0;
                    err
                })?;
                target = next;
                continue;
            }
            return Ok(response(&target, inbound, scrubber));
        }
    }
}

fn short(text: &str) -> String {
    text.chars().take(300).collect()
}

fn strip_query(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or("").to_owned()
}

fn check_destination(
    rule: &Rule,
    target: &Target,
    method: &str,
    reference: &str,
) -> Result<(), BrokerError> {
    if !rule.allows_host(target) {
        return Err(BrokerError::denied(
            "fetch_host_not_allowed",
            format!(
                "{reference} may only be sent to {}; `{}` is not allowed",
                rule.hosts.join(", "),
                target.authority()
            ),
            Some(format!(
                "If this host is right, ask the user to add it to the rule of {reference} in \
                 muster.toml."
            )),
        ));
    }
    if !rule.allows_method(method) {
        return Err(BrokerError::denied(
            "fetch_method_not_allowed",
            format!(
                "{reference} may only be used with {}; `{method}` is not allowed",
                rule.methods.join(", ")
            ),
            None,
        ));
    }
    if !rule.allows_path(&target.path) {
        return Err(BrokerError::denied(
            "fetch_path_not_allowed",
            format!(
                "{reference} may only be used on paths {}; `{}` is not allowed",
                rule.paths.join(", "),
                target.path
            ),
            None,
        ));
    }
    if let Some(ip) = target.ip() {
        match net::classify(ip) {
            net::IpClass::Blocked => {
                return Err(BrokerError::denied(
                    "fetch_destination_blocked",
                    format!(
                        "{ip} is a link-local, metadata or reserved address and is never fetched"
                    ),
                    None,
                ))
            }
            net::IpClass::Private if !rule.private_network => {
                return Err(BrokerError::denied(
                    "fetch_destination_private",
                    format!(
                        "{ip} is a loopback or private address; the rule of {reference} needs \
                         `private_network = true` for that"
                    ),
                    None,
                ))
            }
            net::IpClass::Public if !target.https => {
                return Err(https_required(target));
            }
            _ => {}
        }
    } else if !target.https && !rule.private_network {
        return Err(https_required(target));
    }
    Ok(())
}

fn https_required(target: &Target) -> BrokerError {
    BrokerError::denied(
        "fetch_https_required",
        format!(
            "credentials only travel over https://; use https://{}{}",
            target.authority(),
            target.path
        ),
        None,
    )
}

/// Validate the agent's headers: well formed, and never the credential
/// header or a connection-management header.
fn agent_headers(
    rule: &Rule,
    headers: &[(String, String)],
) -> Result<Vec<(String, String)>, BrokerError> {
    let reserved = rule.injection.header_name().map(str::to_ascii_lowercase);
    let mut out = Vec::new();
    for (name, value) in headers {
        let name = name.trim();
        if !rule::is_token(name) || value.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
            return Err(BrokerError::denied(
                "fetch_invalid_header",
                format!("the header `{}` is not valid", short(name)),
                None,
            ));
        }
        let lower = name.to_ascii_lowercase();
        if reserved.as_deref() == Some(lower.as_str())
            || lower == "authorization"
            || lower == "cookie"
            || rule::is_hop_or_reserved(name)
        {
            return Err(BrokerError::denied(
                "fetch_header_reserved",
                format!(
                    "the header `{name}` is set by Muster (credential or connection header); \
                     do not pass it"
                ),
                None,
            ));
        }
        out.push((name.to_owned(), value.trim().to_owned()));
    }
    Ok(out)
}

fn header_value(injection: &Injection, value: &SecretValue) -> Option<(String, String)> {
    match injection {
        Injection::Header { name, format } => {
            Some((name.clone(), format.replace("{value}", value.expose())))
        }
        Injection::BearerUnlessPrefixed { raw_prefixes } => {
            let raw = raw_prefixes
                .iter()
                .any(|p| value.expose().starts_with(p.as_str()));
            Some((
                "Authorization".into(),
                if raw {
                    value.expose().to_owned()
                } else {
                    format!("Bearer {}", value.expose())
                },
            ))
        }
        Injection::Basic(user) => Some((
            "Authorization".into(),
            format!(
                "Basic {}",
                scrub::base64_std(format!("{user}:{}", value.expose()).as_bytes())
            ),
        )),
        Injection::Query(_) => None,
    }
}

/// The strings that actually leave with the request, scrubbed in all forms.
fn injected_materials(injection: &Injection, value: &SecretValue) -> Vec<String> {
    let mut out: Vec<String> = header_value(injection, value)
        .map(|(_, v)| v)
        .into_iter()
        .collect();
    if let Injection::Basic(user) = injection {
        out.push(format!("{user}:{}", value.expose()));
    }
    out
}

fn outbound(
    rule: &Rule,
    target: &Target,
    method: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    value: &SecretValue,
) -> Outbound {
    let mut url = target.url();
    if let Injection::Query(name) = &rule.injection {
        let encoded: String = value
            .expose()
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        url.push(if target.query.is_some() { '&' } else { '?' });
        url.push_str(&format!("{name}={encoded}"));
    }
    let mut all = headers.to_vec();
    if let Some(header) = header_value(&rule.injection, value) {
        all.push(header);
    }
    Outbound {
        method: method.to_owned(),
        url,
        https: target.https,
        host: target.host.clone(),
        port: target.port,
        headers: all,
        body,
        private_network: rule.private_network,
    }
}

fn response(target: &Target, inbound: Inbound, scrubber: &scrub::Scrubber) -> FetchResponse {
    let mut redacted = false;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in &inbound.headers {
        if !keep_header(name) {
            continue;
        }
        // A header whose NAME carries the value is dropped whole.
        if scrubber.carries_ignoring_case(name) {
            redacted = true;
            continue;
        }
        let (clean, hit) = scrubber.text(value);
        redacted |= hit;
        headers
            .entry(name.to_ascii_lowercase())
            .and_modify(|v| {
                v.push_str(", ");
                v.push_str(&clean);
            })
            .or_insert(clean);
    }
    let (body, body_encoding) = match String::from_utf8(inbound.body) {
        Ok(text) => {
            let (clean, hit) = scrubber.text(&text);
            redacted |= hit;
            (clean, "utf-8")
        }
        Err(e) => {
            let (clean, hit) = scrubber.bytes(e.as_bytes());
            redacted |= hit;
            (scrub::base64_std(&clean), "base64")
        }
    };
    // After a redirect the path came from the upstream, which may have
    // echoed the credential into it.
    let (url, hit) = scrubber.text(&format!("{}{}", target.origin(), target.path));
    redacted |= hit;
    FetchResponse {
        status: inbound.status,
        url,
        headers,
        body,
        body_encoding,
        redacted,
    }
}
