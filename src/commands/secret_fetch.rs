//! `muster secret fetch` (the `secret_fetch` MCP tool) and `muster secret
//! services`. The agent names a secret and an HTTP request; Muster attaches
//! the credential, calls the upstream and returns the response without the
//! value. See `crate::broker`.

use std::time::Duration;

use serde_json::{json, Value};

use crate::broker::local::{
    LocalApprovals, LocalAudit, LocalIdentities, ManifestPolicies, ProviderCredentials,
};
use crate::broker::{self, AuditSink, Broker, FetchEvent, FetchRequest, Limits, Outcome};
use crate::context::Context;
use crate::errors::MusterError;
use crate::manifest::Manifest;
use crate::output::{Diagnostic, Format, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::secrets::SecretRef;

/// Upper bounds for the per-call limits.
const MAX_TIMEOUT_SECS: i64 = 300;
const MAX_RESPONSE_BYTES: i64 = 16 * 1024 * 1024;

pub const FETCH: CommandSpec = CommandSpec {
    name: "secret.fetch",
    about: "Make an HTTP request with a secret attached by Muster; the response never contains the value",
    params: &[
        ParamSpec {
            name: "reference",
            about: "Secret reference, e.g. native://app/github",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "url",
            about: "Absolute https:// URL allowed by the secret's usage rule",
            kind: ParamKind::String,
            required: true,
            positional: false,
        },
        ParamSpec {
            name: "method",
            about: "HTTP method (default GET)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "header",
            about: "Extra request header as \"Name: value\" (repeatable; never the credential header)",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "body",
            about: "Request body text",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "agent",
            about: "Agent identity the policy is checked for (adapter id or declared remote agent)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "timeout",
            about: "Seconds before the request is abandoned (default 30, at most 300)",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "max-response-bytes",
            about: "Largest response body accepted (default 1048576)",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
    ],
    mutating: false,
    handler: fetch,
};

pub const SERVICES: CommandSpec = CommandSpec {
    name: "secret.services",
    about: "List the known services a secret can name with `service = \"<id>\"`",
    params: &[],
    mutating: false,
    handler: services,
};

/// The limits a call asks for, bounded.
pub fn limits(params: &Params) -> Result<Limits, MusterError> {
    let mut limits = Limits::default();
    if let Some(seconds) = params.get_int("timeout") {
        if !(1..=MAX_TIMEOUT_SECS).contains(&seconds) {
            return Err(MusterError::Usage(format!(
                "--timeout must be 1 to {MAX_TIMEOUT_SECS} seconds"
            )));
        }
        limits.timeout = Duration::from_secs(seconds.unsigned_abs());
    }
    if let Some(bytes) = params.get_int("max-response-bytes") {
        if !(1..=MAX_RESPONSE_BYTES).contains(&bytes) {
            return Err(MusterError::Usage(format!(
                "--max-response-bytes must be 1 to {MAX_RESPONSE_BYTES}"
            )));
        }
        limits.max_response_bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
    }
    Ok(limits)
}

fn agent(ctx: &mut Context, params: &Params, reference: &SecretRef) -> Result<String, MusterError> {
    if let Some(raw) = params.get_string("agent") {
        let declared = Manifest::load(&ctx.config_dir)
            .map(|m| m.remote_agents)
            .unwrap_or_default();
        if declared.iter().any(|id| id == raw) {
            return Ok(raw.to_owned());
        }
    }
    crate::commands::secret::declared_actor(ctx, params, &[reference])?.ok_or_else(|| {
        MusterError::Usage(
            "secret fetch checks a secret's policy for an agent; pass --agent <id>".into(),
        )
        .with_diagnostic(
            "secret_policy_requires_agent",
            Some(format!(
                "muster secret fetch {} --agent <id> --url <url>",
                crate::commands::secret::shell_quote(reference.as_str())
            )),
        )
    })
}

fn fetch(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let raw = params
        .get_string("reference")
        .ok_or_else(|| MusterError::Usage("reference is required".into()))?;
    let reference = SecretRef::parse(raw)?;
    let url = params
        .get_string("url")
        .ok_or_else(|| MusterError::Usage("url is required".into()))?;
    let limits = limits(params)?;
    let agent = agent(ctx, params, &reference)?;
    let mut headers = Vec::new();
    for entry in params.get_list("header") {
        let Some((name, value)) = entry.split_once(':') else {
            // Refused before the broker runs, so record it here: every
            // fetch attempt leaves an audit event.
            if !ctx.dry_run {
                let target = crate::broker::rule::parse_url(url).ok();
                LocalAudit {
                    state_dir: ctx.state_dir.clone(),
                }
                .record(&FetchEvent {
                    agent: agent.clone(),
                    reference: reference.as_str().to_owned(),
                    method: params
                        .get_string("method")
                        .unwrap_or("GET")
                        .to_ascii_uppercase(),
                    host: target.as_ref().map(|t| t.authority()).unwrap_or_default(),
                    path: target.map(|t| t.path).unwrap_or_default(),
                    status: None,
                    outcome: Outcome::Denied,
                    reason: Some("fetch_invalid_header".into()),
                })?;
            }
            return Err(MusterError::Usage(format!(
                "invalid header `{entry}`: expected \"Name: value\""
            ))
            .with_diagnostic("fetch_invalid_header", None));
        };
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    let request = FetchRequest {
        reference: reference.as_str().to_owned(),
        method: params.get_string("method").unwrap_or("GET").to_owned(),
        url: url.to_owned(),
        headers,
        body: params.get_string("body").map(str::to_owned),
    };
    if ctx.dry_run {
        return Ok(json!({ "dry_run": true, "reference": request.reference, "url": url }));
    }
    let policies = ManifestPolicies {
        config_dir: ctx.config_dir.clone(),
    };
    let identities = LocalIdentities::new(&ctx.state_dir);
    let approvals = LocalApprovals {
        state_dir: ctx.state_dir.clone(),
        source: if ctx.audit_actor.is_some() {
            "mcp"
        } else {
            "cli"
        },
    };
    let audit = LocalAudit {
        state_dir: ctx.state_dir.clone(),
    };
    // Connections answer first: the vault's provider refuses to reveal a token.
    let connections = crate::connections::LocalCredentials {
        config_dir: ctx.config_dir.clone(),
        state_dir: ctx.state_dir.clone(),
    };
    let vault = ProviderCredentials::new(&ctx.config_dir, &ctx.state_dir);
    let transport = broker::net::HttpTransport;
    let broker = Broker {
        policies: &policies,
        identities: &identities,
        approvals: &approvals,
        audit: &audit,
        credentials: &[&connections, &vault],
        transport: &transport,
        limits,
    };
    let response = broker.fetch(&agent, request).map_err(MusterError::from)?;
    if response.redacted {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "secret_output_redacted",
            "the upstream echoed the credential; it was removed from the response",
        ));
    }
    if ctx.format == Format::Text {
        return Ok(Value::String(format!(
            "HTTP {} {}\n\n{}",
            response.status, response.url, response.body
        )));
    }
    Ok(response.to_json())
}

fn services(ctx: &mut Context, _: &Params) -> Result<Value, MusterError> {
    let list: Vec<Value> = broker::services::SERVICES
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "hosts": s.hosts,
                "paths": s.paths,
            })
        })
        .collect();
    if ctx.format == Format::Text {
        let mut text = String::new();
        for s in broker::services::SERVICES {
            text.push_str(&format!(
                "{:<11} {}  ({})\n",
                s.id,
                s.name,
                s.hosts.join(", ")
            ));
        }
        text.push_str("\nUse one with `service = \"<id>\"` under [secrets.\"<reference>\"].\n");
        return Ok(Value::String(text));
    }
    Ok(json!({ "services": list }))
}
