//! `muster invite <member>`: one link (and its QR code) that brings a person's
//! empty machine into the fleet. Makes `<member>` an active member with
//! access to `--group`, keeps a one-time invitation code in this machine's
//! state, prints the link, and (on a terminal) waits to approve the machine
//! that answers it. Any later `muster sync` here approves it too.

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::fleet::EnrollmentRequest;
use crate::fleet_state::FleetState;
use crate::invite::{self, Pending, Token};
use crate::manifest::{Manifest, MemberStatus};
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::vault::Vault;

pub const SPEC: CommandSpec = CommandSpec {
    name: "invite",
    about: "Invite a person with one link or QR code: their new machine joins with your groups' \
            secrets and configured agents",
    params: &[
        ParamSpec {
            name: "name",
            about: "Member name of the person you invite (created if new)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "group",
            about: "Secret group the member gets (repeatable)",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "role",
            about: "Team role for a new member: admin or member [default: member]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "remote",
            about: "Git URL the new machine uses for the fleet repo [default: this repo's \
                    remote]; give one with a token when the new machine has no Git credentials",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "expires",
            about: "How long the link works: e.g. 30m, 24h, 7d [default: 24h]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "wait",
            about: "Seconds to wait here and approve the new machine [default: 900 on a \
                    terminal, 0 otherwise]",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let member = crate::machine::validate_name(
        params
            .get_string("name")
            .ok_or_else(|| MusterError::Usage("the member name is required".into()))?,
    )?;
    let groups = params.get_list("group");
    let ttl = invite::parse_ttl(params.get_string("expires").unwrap_or("24h"))?;
    let manifest = Manifest::load(&ctx.config_dir)?;
    crate::team::admin(&manifest, &ctx.state_dir)?;
    let vault_groups = Vault::open(&ctx.config_dir)?.groups()?;
    for group in &groups {
        if !manifest.groups.contains_key(group) && !vault_groups.contains(group) {
            return Err(MusterError::Usage(format!(
                "secret group '{group}' does not exist; add a secret to it first with `muster \
                 secret add {group}/<name>`"
            )));
        }
    }
    let remote = match params.get_string("remote") {
        Some(url) => url.to_string(),
        None => crate::git::remote_url(&ctx.config_dir).map_err(|_| {
            MusterError::Usage(
                "this fleet has no Git remote yet, so a new machine has nowhere to join from; \
                 publish it first with `muster sync --remote <git-url>`"
                    .into(),
            )
        })?,
    };
    if needs_credentials(&remote) {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "invite_remote_needs_credentials",
            format!(
                "the new machine joins through {}, which needs SSH keys or Git credentials an \
                 empty machine does not have; pass --remote with an HTTPS URL that carries a \
                 token with read and write access to the fleet repo",
                super::text::display_url(&remote)
            ),
        ));
    }
    // An undeclared group is read by every machine, so the new one too.
    let open_to_all: Vec<String> = vault_groups
        .iter()
        .filter(|g| !manifest.groups.contains_key(*g) && !groups.contains(g))
        .cloned()
        .collect();
    if !open_to_all.is_empty() {
        ctx.diag(
            Diagnostic::new(
                Severity::Warning,
                "invite_reads_open_groups",
                format!(
                    "{member} will also read secret group(s) {} (no declared readers, so every \
                 machine reads them); to keep one for some people only, run `muster group \
                 create <group> --reader <member>` before they join",
                    open_to_all.join(", ")
                ),
            )
            .with_fix(format!(
                "muster group create {} --reader {member}",
                open_to_all[0]
            )),
        );
    }
    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "member": member,
            "groups": groups,
            "remote": super::text::display_url(&remote),
        }));
    }

    // Membership and group access first, as ordinary signed admin changes: a
    // member with no machine reads nothing yet, so nothing is re-encrypted
    // until their machine is approved.
    let yes = std::mem::replace(&mut ctx.yes, true);
    let prepared = prepare_member(ctx, params, &member, &groups);
    ctx.yes = yes;
    prepared?;

    let state = FleetState::load(&ctx.config_dir)?.ok_or_else(|| {
        MusterError::Operational(
            "this fleet has no signed state yet; run `muster sync` once and try again".into(),
        )
    })?;
    if crate::git::has_remote(&ctx.config_dir) && crate::git::push(&ctx.config_dir).is_err() {
        return Err(MusterError::Operational(
            "the fleet repo could not be pushed, so the new machine would not see the new \
             member; fix the remote and run `muster sync --push`, then invite again"
                .into(),
        ));
    }
    let pending = Pending::new(&member, groups.clone(), ttl)?;
    pending.save(&ctx.state_dir)?;
    let token = Token {
        r: remote,
        s: crate::signing::fingerprint(&state.payload.signer),
        i: pending.id.clone(),
        c: pending.code.clone(),
        m: member.clone(),
    };
    let wait = params
        .get_int("wait")
        .unwrap_or(if ctx.is_tty { 900 } else { 0 })
        .max(0) as u64;
    let share = share_text(&token, &pending, wait > 0);
    let mut approved = Vec::new();
    if wait > 0 {
        ctx.progress(&share);
        let deadline = crate::platform::time::Instant::now() + std::time::Duration::from_secs(wait);
        while approved.is_empty() && crate::platform::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let quiet = std::mem::replace(&mut ctx.quiet, true);
            let fetched = super::approve::pull_verified(ctx);
            ctx.quiet = quiet;
            fetched?;
            approved = approve_invited(ctx)?
                .into_iter()
                .filter(|(id, _)| *id == pending.id)
                .map(|(_, machine)| machine)
                .collect();
        }
    }
    let result = json!({
        "member": member,
        "groups": groups,
        "invite_id": pending.id,
        "link": token.link(),
        "command": token.command(),
        "expires_at": pending.expires_at,
        "approved": approved,
        "waited": wait > 0,
    });
    Ok(super::text::human(ctx, result, |r| {
        if r["waited"] == true {
            super::text::invite(r)
        } else {
            format!("{share}\n{}", super::text::invite(r))
        }
    }))
}

/// Makes `member` an active member reading `groups` (creating, approving and
/// granting only what is missing).
fn prepare_member(
    ctx: &mut Context,
    params: &Params,
    member: &str,
    groups: &[String],
) -> Result<(), MusterError> {
    let mut named = Params::default();
    named.set("name", Value::from(member));
    let status = Manifest::load(&ctx.config_dir)?
        .members
        .get(member)
        .map(|m| m.status);
    if status.is_none() {
        let mut add = named.clone();
        if let Some(role) = params.get_string("role") {
            add.set("role", Value::from(role));
        }
        (super::member::ADD.handler)(ctx, &add)?;
    }
    if status != Some(MemberStatus::Active) {
        (super::member::APPROVE.handler)(ctx, &named)?;
    }
    let manifest = Manifest::load(&ctx.config_dir)?;
    for group in groups {
        let reads = manifest
            .groups
            .get(group)
            .map(|g| g.readers.members.iter().any(|m| m == member));
        // An undeclared group is read by every machine of the fleet.
        if reads == Some(false) {
            let mut grant = Params::default();
            grant.set("group", Value::from(group.as_str()));
            grant.set("reader", Value::from(member));
            (super::group::GRANT.handler)(ctx, &grant)?;
        }
    }
    Ok(())
}

/// Approves every pending enrollment request that proves one of this
/// machine's open invitations, assigning it to the invited member. Each
/// invitation works once. Returns `(invitation id, machine)` per approval;
/// a request that cannot be approved is reported and left pending.
pub(crate) fn approve_invited(ctx: &mut Context) -> Result<Vec<(String, String)>, MusterError> {
    let open = Pending::all(&ctx.state_dir);
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let mut approved = Vec::new();
    for req in EnrollmentRequest::pending(&ctx.config_dir)? {
        let Some(pending) = open.iter().find(|p| invite::verify(p, &req)) else {
            continue;
        };
        // The invitation decides who the machine belongs to; a request that
        // proposes its own owner, role, profile or host is left to an admin.
        let proposes = req.member.as_ref().is_some_and(|m| *m != pending.member)
            || req.role.is_some()
            || req.profile.is_some()
            || req.host.is_some();
        if proposes {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "invite_request_proposes_assignment",
                    format!(
                        "machine '{}' used {}'s invitation but its request proposes its own \
                     assignment; review it and approve by hand with `muster approve {} --member \
                     {}`",
                        req.name, pending.member, req.name, pending.member
                    ),
                )
                .with_fix(format!(
                    "muster approve {} --member {}",
                    req.name, pending.member
                )),
            );
            continue;
        }
        let mut params = Params::default();
        params.set("name", Value::from(req.name.as_str()));
        params.set("member", Value::from(pending.member.as_str()));
        match super::approve::approve_with_identity(ctx, &params, None) {
            Ok(_) => {
                Pending::remove(&ctx.state_dir, &pending.id)?;
                approved.push((pending.id.clone(), req.name.clone()));
            }
            Err(e) => ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "invite_approval_failed",
                    format!(
                        "machine '{}' used {}'s invitation but could not be approved: {e}",
                        req.name, pending.member
                    ),
                )
                .with_fix(format!(
                    "muster approve {} --member {}",
                    req.name, pending.member
                )),
            ),
        }
    }
    Ok(approved)
}

/// Whether an empty machine is unlikely to reach `remote` (SSH or a local path).
fn needs_credentials(remote: &str) -> bool {
    remote.starts_with("git@") || remote.starts_with("ssh://") || remote.contains("@github.com:")
}

fn share_text(token: &Token, pending: &Pending, waiting: bool) -> String {
    let member = &pending.member;
    let groups = if pending.groups.is_empty() {
        String::new()
    } else {
        format!(" (groups: {})", pending.groups.join(", "))
    };
    let link = token.link();
    let mut t = format!(
        "Invitation for '{member}'{groups}, valid until {} UTC and only once.\n\n\
         Send {member} this link, or let them scan the QR code:\n\n  {link}\n\n",
        pending
            .expires_at
            .get(..16)
            .unwrap_or(&pending.expires_at)
            .replace('T', " ")
    );
    if let Some(qr) = invite::qr_terminal(&link) {
        t.push_str(&qr);
        t.push('\n');
    }
    t.push_str(&format!(
        "The link shows {member} one command to paste into a terminal on the new computer:\n  {}\n",
        token.command()
    ));
    if waiting {
        t.push_str(&format!(
            "\nWaiting for {member} to join… (Ctrl-C stops waiting; the link keeps working and \
             `muster sync` here approves it)\n"
        ));
    }
    t
}
