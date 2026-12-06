//! `muster enroll`: register this machine for enrollment into a fleet.

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::fleet::EnrollmentRequest;
use crate::git;
use crate::identity::Identity;
use crate::machine;
use crate::manifest::Manifest;
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::signing::{self, Signer};

pub const SPEC: CommandSpec = CommandSpec {
    name: "enroll",
    about: "Generate machine identity and create an enrollment request in the config repo",
    params: &[ParamSpec {
        name: "name",
        about: "Name of this machine in the fleet [default: hostname]",
        kind: ParamKind::String,
        required: false,
        positional: false,
    }],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let result = request(ctx, params.get_string("name"), None)?;
    let has_remote = git::has_remote(&ctx.config_dir);
    Ok(super::text::human(ctx, result, |r| {
        super::text::enroll(r, has_remote)
    }))
}

/// Whether `entry` is this machine, enrolled without a signing key.
pub(crate) fn needs_signing_key(ctx: &Context, entry: &crate::manifest::Machine) -> bool {
    entry.signing_key.is_none()
        && Identity::load(&ctx.state_dir).is_ok_and(|id| id.recipient() == entry.recipient)
}

/// A fresh enrollment request for this machine's keys, with a new nonce.
pub(crate) fn new_request(
    name: &str,
    identity: &Identity,
    signer: &Signer,
    agents: Vec<String>,
) -> Result<EnrollmentRequest, MusterError> {
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce)
        .map_err(|e| MusterError::Operational(format!("no randomness available: {e}")))?;
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("RFC 3339 formatting of current UTC time cannot fail");
    Ok(EnrollmentRequest {
        name: name.to_string(),
        recipient: identity.recipient(),
        signing_key: Some(signer.public()),
        nonce: signing::to_hex(&nonce),
        platform: machine::platform(),
        muster_version: env!("CARGO_PKG_VERSION").into(),
        agents,
        created_at: now,
        approvals: Vec::new(),
        host: None,
        role: None,
        profile: None,
        member: None,
        invite: None,
    })
}

/// Creates (or keeps) this machine's enrollment request as `name` (default:
/// the hostname), commits it and publishes it to the remote. Shared by
/// `enroll` and `join`; returns the JSON result. With `invite` (a `join`
/// from an invitation link) the request carries the invitation's claim and
/// is committed but not pushed: the caller publishes it.
pub(crate) fn request(
    ctx: &mut Context,
    name: Option<&str>,
    invite: Option<&crate::invite::Token>,
) -> Result<Value, MusterError> {
    let name = match name {
        Some(n) => machine::validate_name(n)?,
        None => machine::default_name(),
    };

    let manifest = Manifest::load(&ctx.config_dir)?;
    // A machine enrolled before the fleet was signed has no signing key and
    // cannot sign anything. Its request publishes the key it holds, for an
    // admin to bind with `muster approve`; any other member is refused.
    if let Some(entry) = manifest.machines.get(&name) {
        if !needs_signing_key(ctx, entry) {
            return Err(MusterError::Usage(format!(
                "machine '{name}' is already a member of the fleet"
            )));
        }
    }
    let existing = match EnrollmentRequest::load(&ctx.config_dir, &name) {
        Ok(existing) => {
            let local = Identity::load(&ctx.state_dir).ok().map(|id| id.recipient());
            if local.as_deref() != Some(existing.recipient.as_str()) {
                return Err(MusterError::Usage(format!(
                    "another machine already requested enrollment as '{name}'"
                )));
            }
            Some(existing)
        }
        Err(_) => None,
    };

    let agents = machine::detect_agents();

    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "machine": name,
            "config_path": ctx.config_dir,
            "detected_agents": agents,
        }));
    }

    let identity = match Identity::load(&ctx.state_dir) {
        Ok(id) => id,
        Err(_) => {
            let id = Identity::generate();
            id.save(&ctx.state_dir)?;
            id
        }
    };
    // A machine that is not yet a fleet member takes the requested name locally.
    if manifest.revoked_recipients.contains(&identity.recipient()) {
        return Err(MusterError::Security(format!(
            "recipient '{}' has been revoked and cannot be enrolled",
            identity.recipient()
        )));
    }
    let is_member = manifest
        .machines
        .values()
        .any(|m| m.recipient == identity.recipient());
    if !is_member {
        machine::save_name(&ctx.state_dir, &name)?;
    }

    let signer = Signer::load_or_create(&ctx.state_dir)?;
    let claim = |req: &EnrollmentRequest| {
        invite.and_then(|token| {
            crate::invite::proof(&token.c, &token.i, req).map(|proof| crate::invite::Claim {
                id: token.i.clone(),
                proof,
            })
        })
    };
    let (req, path) = match existing.filter(|e| {
        e.recipient == identity.recipient()
            && e.signing_key.as_deref() == Some(&signer.public())
            && !e.nonce.is_empty()
    }) {
        Some(mut prev) => {
            let path = if prev.approvals.is_empty() {
                if invite.is_some() {
                    prev.invite = claim(&prev);
                }
                prev.platform = machine::platform();
                prev.muster_version = env!("CARGO_PKG_VERSION").into();
                prev.agents = agents;
                prev.save(&ctx.config_dir)?
            } else {
                EnrollmentRequest::file_path(&ctx.config_dir, &name)
            };
            ctx.diag(Diagnostic::new(
                Severity::Info,
                "request_preserved",
                format!(
                    "existing enrollment request for '{name}' preserved ({} approval(s) kept); \
                     run `muster sync --push` to publish it without recreating the request",
                    prev.approvals.len()
                ),
            ));
            (prev, path)
        }
        None => {
            let mut req = new_request(&name, &identity, &signer, agents)?;
            req.invite = claim(&req);

            let path = req.save(&ctx.config_dir)?;
            (req, path)
        }
    };

    git::commit_if_configured(
        &ctx.config_dir,
        &format!("chore(fleet): enrollment request for {name}"),
    )?;
    // The request must reach the machines that can approve it. A `join` from
    // an invitation publishes it itself, pulling and retrying on a race.
    let pushed = if invite.is_none() && git::has_remote(&ctx.config_dir) {
        match git::push(&ctx.config_dir) {
            Ok(()) => true,
            Err(e) => {
                ctx.mark_failed();
                ctx.diag(
                    Diagnostic::new(
                        Severity::Error,
                        "push_failed",
                        format!(
                            "enrollment request committed locally at {} but push failed: {e}; \
                             your request and any approvals are preserved — run `muster sync --push` \
                             to publish it without recreating the request",
                            path.display()
                        ),
                    )
                    .with_path(path.display().to_string())
                    .with_suggestion(
                        "Run `muster sync --push` once the remote is reachable to publish the \
                         existing enrollment request without recreating it.",
                    ),
                );
                false
            }
        }
    } else {
        false
    };

    // Over the Cloud transport a non-member cannot push bundles, so the
    // signed request travels as an OPEN enrollment proposal on the linked
    // workspace; the approver fetches it with `approve`. Idempotent: the
    // service returns the existing open proposal for this device.
    let mut proposal: Option<String> = None;
    if let Some(link) = crate::cloud_client::CloudLink::load(&ctx.state_dir)? {
        let payload = serde_json::to_value(&req)
            .map_err(|_| MusterError::Operational("cannot encode the enrollment request".into()))?;
        let id = crate::cloud_client::submit_enrollment_proposal(
            &ctx.state_dir,
            &link,
            &payload,
            &req.nonce,
        )
        .inspect_err(|_| ctx.mark_failed())?;
        proposal = Some(id);
    }

    Ok(json!({
        "machine": name,
        "recipient": identity.recipient(),
        "platform": machine::platform(),
        "status": "pending",
        "request_path": path,
        "pushed": pushed,
        "proposal": proposal,
        "approvals_preserved": req.approvals.len(),
    }))
}
