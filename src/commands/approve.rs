//! `muster approve`: approve an enrollment request, add the machine to the fleet,
//! and re-encrypt vault groups for the new machine.

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::fleet::EnrollmentRequest;
use crate::git;
use crate::identity::Identity;
use crate::machine;
use crate::manifest::{Machine, Manifest};
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::team;
use crate::vault::Vault;

pub const SPEC: CommandSpec = CommandSpec {
    name: "approve",
    about: "Approve a machine's enrollment request and grant it vault access",
    params: &[
        ParamSpec {
            name: "name",
            about: "Name of the machine to approve",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        team::RECOVERY_KEY_PARAM,
        team::RECOVERY_KEY_STDIN_PARAM,
        ParamSpec {
            name: "role",
            about: "Role to assign to the approved machine",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "profile",
            about: "Configuration profile to assign to the approved machine",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "member",
            about: "Team member who owns the machine (team mode; admins only)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "host",
            about: "SSH host alias or user@host of the approved machine",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let name = params
        .get_string("name")
        .ok_or_else(|| MusterError::Usage("machine name is required".into()))?;
    machine::validate_name(name)?;

    ctx.confirm(&format!("Approve enrollment of machine '{name}'?"))?;

    let manifest = Manifest::load(&ctx.config_dir)?;
    let recovery = team::recovery_identity(ctx, params, &manifest)?;
    let result = approve_with_identity(ctx, params, recovery)?;
    let dry_run = ctx.dry_run;
    Ok(super::text::human(ctx, result, |r| {
        super::text::approve(r, dry_run)
    }))
}

/// Every recorded approver must be a distinct, active admin of the manifest;
/// anyone else (pending, revoked, non-admin, unknown, duplicate) is rejected.
pub fn validate_recorded_approvals(
    admins: &std::collections::BTreeSet<String>,
    approvals: &[String],
) -> Result<(), MusterError> {
    let mut seen = std::collections::BTreeSet::new();
    if approvals
        .iter()
        .any(|name| !admins.contains(name) || !seen.insert(name))
    {
        return Err(MusterError::Security(
            "enrollment request contains invalid or duplicate admin approvals".into(),
        ));
    }
    Ok(())
}

/// Shared approval after confirmation and recovery-key input have been handled.
pub(super) fn approve_with_identity(
    ctx: &mut Context,
    params: &Params,
    recovery: Option<Identity>,
) -> Result<Value, MusterError> {
    let name = params
        .get_string("name")
        .ok_or_else(|| MusterError::Usage("machine name is required".into()))?;
    machine::validate_name(name)?;
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    if has_signing_key(&manifest, name) {
        return Err(MusterError::Usage(format!(
            "machine '{name}' is already a member of the fleet"
        )));
    }
    // Over the Cloud transport the request travels as an OPEN enrollment
    // proposal: fetch it from the linked workspace when it has not reached
    // this repository yet. Over a Git remote it was pushed by `enroll` /
    // `join`: pull it (verified like `sync --pull`) when it is not here yet.
    let request_missing =
        !crate::platform::exists(&EnrollmentRequest::file_path(&ctx.config_dir, name));
    let mut git_fetch = None;
    if let Some(link) = crate::cloud_client::CloudLink::load(&ctx.state_dir)? {
        if EnrollmentRequest::load(&ctx.config_dir, name).is_err() {
            crate::cloud_client::fetch_open_enrollment_proposal(
                &ctx.state_dir,
                &ctx.config_dir,
                &link,
                name,
            )?;
        }
    } else if request_missing && git::has_remote(&ctx.config_dir) {
        let fetched = if ctx.dry_run {
            GitFetch::Skipped("--dry-run never pulls".into())
        } else {
            pull_verified(ctx)?
        };
        if fetched == GitFetch::Pulled {
            // The pull may have changed the fleet: decide on what it brought.
            manifest = Manifest::load(&ctx.config_dir)?;
            if has_signing_key(&manifest, name) {
                return Err(MusterError::Usage(format!(
                    "machine '{name}' is already a member of the fleet"
                )));
            }
        }
        git_fetch = Some(fetched);
    }
    let mut req = match (EnrollmentRequest::load(&ctx.config_dir, name), git_fetch) {
        (Ok(req), _) => req,
        (Err(e), None) => return Err(e),
        (Err(_), Some(fetched)) => {
            let why = match fetched {
                GitFetch::Pulled => "not even after pulling the fleet remote".to_string(),
                GitFetch::Skipped(reason) => format!("the remote was not pulled: {reason}"),
            };
            return Err(MusterError::Operational(format!(
                "no enrollment request found for '{name}' ({why}); run 'muster sync --pull' to \
                 fetch pending enrollment requests from the remote, and check that '{name}' ran \
                 `muster join` (or `muster enroll`) and pushed its request"
            )));
        }
    };
    // Approvals are given against, and only count for, the current fleet state.
    let state_hash = crate::fleet_state::current_hash(&ctx.config_dir)?;

    // Authorization: either via caller machine identity or via recovery key.
    let by_recovery = recovery.is_some();
    let approver_identity = match recovery {
        Some(recovery_id) => recovery_id,
        None => {
            let caller_id = Identity::load(&ctx.state_dir)?;
            if caller_id.recipient() == req.recipient {
                return Err(MusterError::Security(
                    "a machine cannot approve its own enrollment request (self-approval)".into(),
                ));
            }
            if machine::load_name(&ctx.state_dir).as_deref() == Some(name) {
                return Err(MusterError::Security(
                    "a machine cannot approve its own enrollment request (self-approval)".into(),
                ));
            }
            let is_member = manifest
                .machines
                .values()
                .any(|m| m.recipient == caller_id.recipient());
            if !is_member {
                return Err(MusterError::Security(
                    "this machine is not an approved fleet member; approve from another machine or with --recovery-key".into(),
                ));
            }
            caller_id
        }
    };

    // Team mode: only admins approve machines, and nobody for themselves.
    if manifest.revoked_recipients.contains(&req.recipient) {
        return Err(MusterError::Security(format!(
            "recipient '{}' has been revoked and cannot be approved",
            req.recipient
        )));
    }
    if manifest.machines.contains_key(name) {
        return bind_signing_key(ctx, name, &req, manifest, by_recovery);
    }
    let before = manifest;
    let host = proposal(params, "host", &mut req.host)?;
    if let Some(h) = &host {
        crate::commands::machine::validate_host(h)?;
    }
    let role = proposal(params, "role", &mut req.role)?;
    let profile = proposal(params, "profile", &mut req.profile)?;
    let member = proposal(params, "member", &mut req.member)?;
    let team_mode = !before.members.is_empty() || member.is_some();
    if team_mode && member.is_none() {
        return Err(MusterError::Usage(
            "in team mode a machine is approved for a member: pass --member <name> (an \
             approved machine enrolled under no member would outlive that member's removal)"
                .into(),
        ));
    }
    let actor = if team_mode && !by_recovery {
        Some(team::admin(&before, &ctx.state_dir)?)
    } else {
        None
    };
    let mut manifest = before.clone();
    manifest.machines.insert(
        name.to_string(),
        Machine {
            recipient: req.recipient.clone(),
            signing_key: req.signing_key.clone(),
            platform: req.platform.clone(),
            muster_version: req.muster_version.clone(),
            agents: req.agents.clone(),
            host: host.clone(),
            last_sync: None,
            role: role.clone(),
            profile: profile.clone(),
            applied_profile: None,
        },
    );
    if let Some(member) = &member {
        team::materialize(&mut manifest);
        let entry = manifest
            .members
            .get_mut(member)
            .ok_or_else(|| MusterError::Usage(format!("member '{member}' does not exist")))?;
        entry.machines.push(name.to_string());
    }
    if let Some(actor) = &actor {
        team::check_self_grant(ctx, &before, &manifest, actor)?;
    }

    // Quorum: each admin approval is recorded in the request; the machine is
    // only enrolled once `[team] required_approvals` distinct admins agreed.
    // The recovery key is break-glass and counts as a full approval.
    let quorum = match &actor {
        Some(actor) => {
            let check = req.check_approvals(&before, state_hash.as_deref());
            if check.legacy > 0 {
                ctx.diag(crate::output::Diagnostic::new(
                    crate::output::Severity::Warning,
                    "legacy_approval_ignored",
                    format!(
                        "ignoring {} unsigned legacy approval(s); approvals must be signed by an admin key",
                        check.legacy
                    ),
                ));
            }
            if check.invalid > 0 {
                ctx.diag(crate::output::Diagnostic::new(
                    crate::output::Severity::Warning,
                    "invalid_approval_ignored",
                    format!(
                        "ignoring {} invalid approval(s) (altered request, unknown signer, wrong key, duplicate, or given against an older fleet state)",
                        check.invalid
                    ),
                ));
            }
            if check.valid.iter().any(|a| a.member == actor.member) {
                ctx.diag(crate::output::Diagnostic::new(
                    crate::output::Severity::Error,
                    "already_approved_by_caller",
                    format!(
                        "'{}' already approved this request; another admin must approve it",
                        actor.member
                    ),
                ));
                return Err(MusterError::Security(format!(
                    "'{}' already approved this request; the same admin cannot count twice",
                    actor.member
                )));
            }

            let caller_machine = crate::machine::load_name(&ctx.state_dir)
                .or_else(|| {
                    let caller_id = Identity::load(&ctx.state_dir).ok()?;
                    before
                        .machines
                        .iter()
                        .find(|(_, m)| m.recipient == caller_id.recipient())
                        .map(|(n, _)| n.clone())
                })
                .ok_or_else(|| {
                    MusterError::Security(
                        "cannot identify local machine name to sign approval".into(),
                    )
                })?;
            let signer = crate::signing::Signer::load_or_create(&ctx.state_dir)?;
            let published = before
                .machines
                .get(&caller_machine)
                .and_then(|m| m.signing_key.as_deref());
            if published != Some(signer.public().as_str()) {
                return Err(MusterError::Security(format!(
                    "machine '{caller_machine}' does not publish this signing key in the fleet \
                     manifest, so its approval cannot be verified; run a mutating muster command \
                     on it as an admin to publish it"
                )));
            }
            req.sign_approval(
                &actor.member,
                &caller_machine,
                &signer,
                state_hash.as_deref(),
            )?;

            let final_check = req.check_approvals(&before, state_hash.as_deref());
            req.approvals = final_check
                .valid
                .into_iter()
                .map(crate::fleet::ApprovalEntry::Signed)
                .collect();
            let quorum = team::Quorum {
                received: req.approvals.len(),
                required: before.required_approvals() as usize,
            };
            if !quorum.reached() {
                ctx.diag(crate::output::Diagnostic::new(
                    crate::output::Severity::Info,
                    "approval_pending",
                    format!(
                        "{} of {} required approvals; waiting for another admin",
                        quorum.received, quorum.required
                    ),
                ));
            }
            quorum
        }
        None => team::Quorum {
            received: before.required_approvals() as usize,
            required: before.required_approvals() as usize,
        },
    };
    if let (Some(actor), false) = (&actor, quorum.reached()) {
        let result = json!({
            "machine": name,
            "status": "pending",
            "approvals": req.approval_members(),
            "approvals_received": quorum.received,
            "approvals_required": quorum.required,
        });
        if ctx.dry_run {
            return Ok(result);
        }
        req.save(&ctx.config_dir)?;
        team::commit(
            ctx,
            actor,
            &format!(
                "chore(fleet): approval {}/{} for machine {name}",
                quorum.received, quorum.required
            ),
        )?;
        return Ok(result);
    }

    // Check every changed group can be re-encrypted before writing anything.
    let mut vault = Vault::open(&ctx.config_dir)?;
    let changes = team::pending_rekeys(ctx, &vault, &before, &manifest)?;
    for (group, _) in &changes {
        if !vault
            .readers(group)?
            .contains(&approver_identity.recipient())
        {
            return Err(MusterError::Security(format!(
                "the approver is not a reader of secret group '{group}'; approve with --recovery-key"
            )));
        }
    }
    let groups: Vec<String> = changes.iter().map(|(g, _)| g.clone()).collect();

    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "machine": name,
            "recipient": req.recipient,
            "groups": groups,
            "status": "active",
            "approvals_received": quorum.received,
            "approvals_required": quorum.required,
        }));
    }

    manifest.save(&ctx.config_dir)?;
    let reencrypted_groups = team::rekey(&mut vault, &changes, &approver_identity)?;

    ctx.enrollments
        .push(crate::fleet_state::EnrollmentEvidence {
            name: name.to_string(),
            recipient: req.recipient.clone(),
            signing_key: req.signing_key.clone(),
            member: req.member.clone(),
            role: req.role.clone(),
            profile: req.profile.clone(),
            created_at: req.created_at.clone(),
            nonce: req.nonce.clone(),
            approvals: req
                .approvals
                .iter()
                .filter_map(|a| match a {
                    crate::fleet::ApprovalEntry::Signed(s) => Some(s.clone()),
                    crate::fleet::ApprovalEntry::Legacy(_) => None,
                })
                .collect(),
        });
    EnrollmentRequest::remove(&ctx.config_dir, name)?;

    let summary = format!("feat(fleet): approve machine {name}");
    match &actor {
        Some(actor) => {
            team::commit(ctx, actor, &summary)?;
            return Ok(json!({
                "approved": name,
                "status": "active",
                "recipient": req.recipient,
                "member": member,
                "reencrypted_groups": reencrypted_groups,
                "approvals": req.approval_members(),
                "approvals_received": quorum.received,
                "approvals_required": quorum.required,
            }));
        }
        None => crate::trust::commit(ctx, &summary)?,
    };

    if git::has_remote(&ctx.config_dir) {
        if let Err(e) = git::push(&ctx.config_dir) {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "push_failed",
                format!("approval committed but not pushed: {e}; run `muster sync --push`"),
            ));
        }
    }

    Ok(json!({
        "approved": name,
        "status": "active",
        "recipient": req.recipient,
        "reencrypted_groups": reencrypted_groups,
        "approvals_received": quorum.received,
        "approvals_required": quorum.required,
        "break_glass": by_recovery,
    }))
}

/// Whether `name` is an enrolled machine that already has a signing key.
fn has_signing_key(manifest: &Manifest, name: &str) -> bool {
    manifest
        .machines
        .get(name)
        .is_some_and(|m| m.signing_key.is_some())
}

/// Approves the signing key of a machine enrolled before the fleet was
/// signed: same machine (the request comes from its age key), a key nobody
/// else holds, signed by an admin like any governance change. Nothing else
/// about the machine changes and no group is re-encrypted.
fn bind_signing_key(
    ctx: &mut Context,
    name: &str,
    req: &EnrollmentRequest,
    mut manifest: Manifest,
    by_recovery: bool,
) -> Result<Value, MusterError> {
    let key = req.signing_key.clone().ok_or_else(|| {
        MusterError::Security(format!("the request for '{name}' carries no signing key"))
    })?;
    let entry = manifest.machines.get(name).expect("checked by the caller");
    if req.recipient != entry.recipient {
        return Err(MusterError::Security(format!(
            "the request for '{name}' was not made by the enrolled machine (another age key); \
             refusing to give it '{name}'s place"
        )));
    }
    if manifest
        .machines
        .values()
        .any(|m| m.signing_key.as_deref() == Some(key.as_str()))
    {
        return Err(MusterError::Security(format!(
            "the signing key requested for '{name}' already belongs to another machine"
        )));
    }
    if !manifest.members.is_empty() && !by_recovery {
        team::admin(&manifest, &ctx.state_dir)?;
    }
    manifest
        .machines
        .get_mut(name)
        .expect("checked by the caller")
        .signing_key = Some(key.clone());
    let fingerprint = crate::signing::fingerprint(&key);
    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "machine": name,
            "signing_key_fingerprint": fingerprint,
            "groups": [],
            "status": "active",
        }));
    }
    crate::trust::ensure_can_sign(ctx, Some(&manifest), &[])?;
    manifest.save(&ctx.config_dir)?;
    EnrollmentRequest::remove(&ctx.config_dir, name)?;
    crate::trust::commit(
        ctx,
        &format!("feat(fleet): approve the signing key of {name}"),
    )?;
    if git::has_remote(&ctx.config_dir) {
        if let Err(e) = git::push(&ctx.config_dir) {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "push_failed",
                format!("approval committed but not pushed: {e}; run `muster sync --push`"),
            ));
        }
    }
    Ok(json!({
        "approved": name,
        "status": "active",
        "recipient": req.recipient,
        "signing_key_fingerprint": fingerprint,
        "reencrypted_groups": [],
        "approvals_received": 1,
        "approvals_required": 1,
        "break_glass": by_recovery,
    }))
}

/// What `approve` did to bring a missing enrollment request from the Git remote.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GitFetch {
    Pulled,
    Skipped(String),
}

/// Pulls `origin` into a clean config repo and verifies the pulled fleet
/// state with the same rules as `muster sync --pull` (ADR-0005): a rollback,
/// a forged vault, an unrelated history or an unsigned governance change is
/// refused and the pull undone (Security error). A dirty repo or a failed
/// fetch is not pulled and reported as the reason.
pub(crate) fn pull_verified(ctx: &mut Context) -> Result<GitFetch, MusterError> {
    if git::status(&ctx.config_dir)?.changed != 0 {
        return Ok(GitFetch::Skipped(
            "the config repo has uncommitted changes".into(),
        ));
    }
    ctx.progress("Pulling config repo for enrollment requests…");
    let previous = git::head_commit_opt(&ctx.config_dir);
    let own_scaffold_pin = crate::trust::pin_covers_own_scaffold(ctx);
    let pulled = match git::pull(&ctx.config_dir) {
        Ok(pulled) => pulled,
        Err(e) => return Ok(GitFetch::Skipped(e.to_string())),
    };
    let joined = matches!(pulled, git::Pulled::Joined { .. });
    crate::trust::verify_pulled(ctx, previous.as_deref(), joined, false, own_scaffold_pin)?;
    if ctx.governance_pending {
        return Err(MusterError::Security(
            "`muster approve` refused: the pulled repo holds a governance change that has not \
             gathered enough admin signatures, and this machine keeps using the last accepted \
             state. An admin reviews it with `muster trust cosign`"
                .into(),
        ));
    }
    Ok(GitFetch::Pulled)
}

/// The value of an assignment flag (`--role`, `--profile`, `--member`). The
/// first approval fixes it in the request; later approvals may omit it but
/// cannot change it (every admin approves the same change).
fn proposal(
    params: &Params,
    flag: &str,
    recorded: &mut Option<String>,
) -> Result<Option<String>, MusterError> {
    match (params.get_string(flag), recorded.as_deref()) {
        (Some(given), Some(prev)) if given != prev => Err(MusterError::Usage(format!(
            "--{flag} '{given}' differs from '{prev}' proposed by an earlier approval"
        ))),
        (Some(given), _) => {
            *recorded = Some(given.to_string());
            Ok(recorded.clone())
        }
        (None, _) => Ok(recorded.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::validate_recorded_approvals;
    use std::collections::BTreeSet;

    fn admins() -> BTreeSet<String> {
        ["alice", "bob"].iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rejects_non_admin_pending_revoked_and_duplicate_approvers() {
        let a = admins();
        for bad in [
            vec!["mallory".to_string()],
            vec!["alice".into(), "mallory".into()],
            vec!["alice".into(), "alice".into()],
            vec![String::new()],
        ] {
            assert!(validate_recorded_approvals(&a, &bad).is_err(), "{bad:?}");
        }
        assert!(validate_recorded_approvals(&a, &["alice".into(), "bob".into()]).is_ok());
        assert!(validate_recorded_approvals(&a, &[]).is_ok());
    }
}
