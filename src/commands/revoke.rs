//! `muster revoke`: remove a machine from the fleet, re-encrypt secret groups
//! without its recipient, and report exposed secrets for rotation.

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
use crate::vault::{self, Vault};

pub const SPEC: CommandSpec = CommandSpec {
    name: "revoke",
    about: "Remove a machine from the fleet and re-encrypt secrets to exclude it",
    params: &[
        ParamSpec {
            name: "name",
            about: "Name of the machine to revoke",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        crate::team::RECOVERY_KEY_PARAM,
        crate::team::RECOVERY_KEY_STDIN_PARAM,
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let name = params
        .get_string("name")
        .ok_or_else(|| MusterError::Usage("machine name is required".into()))?;
    machine::validate_name(name)?;

    let mut manifest = Manifest::load(&ctx.config_dir)?;

    // Safely re-runnable: if the machine is already gone from manifest, check
    // an enrollment request or the revoked_recipients list.
    let target_recipient = match manifest.machines.get(name) {
        Some(m) => m.recipient.clone(),
        None => {
            if let Ok(req) = EnrollmentRequest::load(&ctx.config_dir, name) {
                req.recipient
            } else {
                let vault = Vault::open(&ctx.config_dir)?;
                let mut found = None;
                for group in vault.groups()? {
                    if let Ok(readers) = vault.readers(&group) {
                        for r in &manifest.revoked_recipients {
                            if readers.contains(r) {
                                found = Some(r.clone());
                                break;
                            }
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                match found {
                    Some(r) => r,
                    None => {
                        return Err(MusterError::Usage(format!(
                            "machine '{name}' is not enrolled in the fleet"
                        )))
                    }
                }
            }
        }
    };

    ctx.confirm(&format!(
        "Revoke machine '{name}'? Its access will be removed and exposed secrets must be rotated."
    ))?;

    // Team mode: only admins revoke machines (the recovery key always can).
    let recovery = crate::team::recovery_identity(ctx, params, &manifest)?;
    if !manifest.members.is_empty() && recovery.is_none() {
        crate::team::admin(&manifest, &ctx.state_dir)?;
    }

    // Authorization: either recovery key or caller's identity
    let authorizer_identity = match recovery {
        Some(recovery_id) => recovery_id,
        None => {
            let caller_id = Identity::load(&ctx.state_dir)?;
            let is_member = manifest
                .machines
                .values()
                .any(|m| m.recipient == caller_id.recipient());
            if !is_member {
                return Err(MusterError::Security(
                    "this machine is not an approved fleet member; revoke from an approved machine or with --recovery-key-stdin".into(),
                ));
            }
            caller_id
        }
    };

    // Another remaining machine with the same key keeps vault access.
    let shared_key = manifest
        .machines
        .iter()
        .any(|(n, m)| n != name && m.recipient == target_recipient);

    let vault = Vault::open(&ctx.config_dir)?;
    let mut affected_groups = Vec::new();
    let mut exposed_secrets = Vec::new();

    // Determine affected groups from authentic decrypted ciphertext. Preflight
    // every group so any failure aborts before durable mutation.
    for group in vault.groups()? {
        vault.ensure_pair(&group)?;
        let view = match vault.group_view(&group, &authorizer_identity) {
            Ok(view) => view,
            Err(ref err) if vault::is_not_a_recipient(err) => {
                if shared_key {
                    continue;
                }
                return Err(MusterError::Security(format!(
                    "the authorizer is not a reader of secret group '{group}'; revoke with --recovery-key-stdin"
                )));
            }
            Err(err) => return Err(err),
        };
        if view.readers.contains(&target_recipient) {
            for secret_name in view.secrets {
                exposed_secrets.push(json!({
                    "group": group,
                    "name": secret_name,
                    "reference": format!("native://{group}/{secret_name}"),
                }));
            }
            affected_groups.push(group);
        }
    }

    let advice = crate::team::ROTATION_ADVICE;

    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "revoked": name,
            "recipient": target_recipient,
            "affected_groups": affected_groups,
            "exposed_secrets": exposed_secrets,
            "rotation_advice": advice,
        }));
    }

    // Rekey every affected group BEFORE modifying or saving the manifest.
    // Everything below is staged in a shadow copy and published as one
    // recoverable transaction (see `revocation_tx`).
    crate::fleet_state::ensure_not_behind_pin(&ctx.config_dir, &ctx.state_dir, "commit on top of")?;
    let txn = crate::revocation_tx::Txn::begin(ctx)?;
    let shadow = txn.dir().to_path_buf();
    drop(vault);
    let mut vault = Vault::open(&shadow)?.with_revoked([target_recipient.clone()]);
    let mut reencrypted_groups = Vec::new();
    if shared_key {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "shared_key",
            format!(
                "another machine uses the same key as '{name}'; vault groups were not re-encrypted"
            ),
        ));
    } else {
        for group in &affected_groups {
            let view = vault.group_view(group, &authorizer_identity)?;
            // If the sidecar was tampered to drop the target, restore it to the authentic
            // ciphertext recipients so read_verified_readers validates the authentic state.
            let meta_path = shadow.join("vault").join(format!("{group}.meta.json"));
            if let Ok(text) = crate::platform::fs::read_to_string(&meta_path) {
                if let Ok(mut meta) = serde_json::from_str::<serde_json::Value>(&text) {
                    let sidecar_recs: std::collections::BTreeSet<_> = meta["recipients"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str())
                        .collect();
                    let authentic_recs: std::collections::BTreeSet<_> =
                        view.readers.iter().map(String::as_str).collect();
                    if sidecar_recs != authentic_recs {
                        meta["recipients"] = serde_json::json!(view.readers);
                        if let Ok(fixed) = serde_json::to_string_pretty(&meta) {
                            let _ = crate::vault::write_atomic(&meta_path, fixed.as_bytes());
                        }
                    }
                }
            }
            let mut readers: Vec<String> = view
                .readers
                .into_iter()
                .filter(|r| r != &target_recipient && !manifest.revoked_recipients.contains(r))
                .collect();
            if let Some(recovery) = &manifest.recovery {
                if !readers.contains(&recovery.recipient) {
                    readers.push(recovery.recipient.clone());
                }
            }
            vault.reencrypt(group, &readers, &authorizer_identity)?;
            reencrypted_groups.push(group.clone());
        }
    }

    // Rekeying succeeded: now update and persist the manifest.
    if !manifest.revoked_recipients.contains(&target_recipient) {
        manifest.revoked_recipients.push(target_recipient.clone());
    }
    if let Some(key) = manifest.machines.remove(name).and_then(|m| m.signing_key) {
        if !manifest.revoked_signing_keys.contains(&key) {
            manifest.revoked_signing_keys.push(key);
        }
    }
    crate::team::forget_machine(&mut manifest, name);
    manifest.save(&shadow)?;

    let _ = EnrollmentRequest::remove(&shadow, name);

    txn.commit_revocation(
        ctx,
        &format!("feat(fleet): revoke machine {name}"),
        (!shared_key).then_some((target_recipient.as_str(), exposed_secrets.as_slice())),
    )?;
    if git::has_remote(&ctx.config_dir) {
        if let Err(e) = git::push(&ctx.config_dir) {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "push_failed",
                format!("revocation committed but not pushed: {e}; run `muster sync --push`"),
            ));
        }
    }
    #[cfg(feature = "native")]
    if !shared_key && !ctx.diagnostics().iter().any(|d| d.code == "push_failed") {
        process_rotations(ctx);
    }
    if !exposed_secrets.is_empty() {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "rotate_exposed_secrets",
            format!(
                "{} secret(s) were readable by '{name}'; confirm provider rotation for every exposed credential",
                exposed_secrets.len()
            ),
        ));
    }

    Ok(json!({
        "revoked": name,
        "recipient": target_recipient,
        "reencrypted_groups": reencrypted_groups,
        "exposed_secrets": exposed_secrets,
        "rotation_advice": advice,
    }))
}

#[cfg(feature = "native")]
pub(crate) fn process_rotations(ctx: &mut Context) {
    use crate::rotation::{process_pending, RotationAction};
    let report = process_pending(&ctx.state_dir.clone(), &ctx.config_dir.clone(), |action| {
        let (reference, hash, revoked, value) = match action {
            RotationAction::Check {
                reference,
                accepted_payload_hash,
                revoked_recipient,
            } => (reference, accepted_payload_hash, revoked_recipient, None),
            RotationAction::Store {
                reference,
                accepted_payload_hash,
                revoked_recipient,
                value,
            } => (
                reference,
                accepted_payload_hash,
                revoked_recipient,
                Some(value),
            ),
        };
        rotation_preflight(ctx, reference, hash, revoked)?;
        if let Some(value) = value {
            let current = Vault::open(&ctx.config_dir)?
                .resolve(reference, &Identity::load(&ctx.state_dir)?)?;
            if current.expose() == value.expose() {
                return Ok(());
            }
            let mut params = Params::default();
            params.set("path", json!(reference));
            crate::commands::secret::rotate_with_value(ctx, &params, value)?;
            if git::has_remote(&ctx.config_dir) {
                git::push(&ctx.config_dir)?;
            }
        }
        Ok(())
    });
    match report {
        Ok(report) => {
            for issue in report.issues {
                ctx.diag(Diagnostic::new(Severity::Warning, "rotation_pending",
                    format!("{}: {}", issue.reference, issue.reason)));
            }
            if report.completed + report.pending > 0 {
                ctx.diag(Diagnostic::new(Severity::Info, "rotation_status",
                    format!("Provider rotations completed: {}. Pending: {}.", report.completed, report.pending)));
            }
        }
        Err(_) => ctx.diag(Diagnostic::new(Severity::Warning, "rotation_unavailable",
            "Check the local rotation policy, provider and queue. Verify exposed credentials at the provider.")),
    }
}

#[cfg(feature = "native")]
fn rotation_preflight(
    ctx: &Context,
    reference: &str,
    event: &str,
    revoked: &str,
) -> Result<(), MusterError> {
    use crate::fleet_state::{self, FleetState, TrustAnchor};
    let refuse = || {
        MusterError::Security(
            "rotation requires an accepted, published revocation and an authorized local admin"
                .into(),
        )
    };
    let dir = &ctx.config_dir;
    let manifest = Manifest::load(dir)?;
    crate::team::admin(&manifest, &ctx.state_dir)?;
    let pin = TrustAnchor::load(&ctx.state_dir)?.ok_or_else(refuse)?;
    let state = FleetState::load(dir)?.ok_or_else(refuse)?;
    if ctx.dry_run
        || pin.payload_hash != state.payload_hash()?
        || !fleet_state::is_current(dir, &manifest, &state)?
        || !manifest.revoked_recipients.iter().any(|r| r == revoked)
        || manifest.machines.values().any(|m| m.recipient == revoked)
        || git::status(dir)?.changed != 0
        || (git::has_remote(dir)
            && git::differs_from_upstream(dir, fleet_state::STATE_FILE)? != Some(false))
    {
        return Err(refuse());
    }
    // Follow content hashes, never just a matching commit on a merged branch.
    if pin.payload_hash != event
        && !fleet_state::history_chain(dir, 1, &state, &manifest)?
            .values()
            .any(|(past, _)| past.payload_hash().is_ok_and(|hash| hash == event))
    {
        return Err(refuse());
    }
    let (group, name) = reference
        .strip_prefix("native://")
        .and_then(|s| s.split_once('/'))
        .ok_or_else(refuse)?;
    let vault = Vault::open(dir)?;
    let identity = Identity::load(&ctx.state_dir)?;
    let view = vault.group_view(group, &identity)?;
    let allowed = crate::team::group_recipients(&manifest, group);
    if !view.secrets.iter().any(|s| s == name)
        || view
            .readers
            .iter()
            .any(|r| r == revoked || !allowed.contains(r))
    {
        return Err(refuse());
    }
    vault.verify_readers(group, &identity)?;
    crate::trust::ensure_can_sign(ctx, None, &[group.to_owned()])
}
