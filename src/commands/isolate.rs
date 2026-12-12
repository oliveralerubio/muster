//! One-way migration from the single-owner default to per-machine access.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::identity::Identity;
use crate::manifest::{Group, Manifest, Member, MemberStatus, Role};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::team;
use crate::vault::Vault;

pub const SPEC: CommandSpec = CommandSpec {
    name: "machine.isolate",
    about: "Make this machine the sole fleet admin and limit each peer to named vault groups",
    params: &[
        ParamSpec {
            name: "allow",
            about: "Repeat peer=group for each grant, or peer=- for no groups. Account for every peer",
            kind: ParamKind::List,
            required: true,
            positional: false,
        },
        ParamSpec {
            name: "current-groups-only",
            about: "Keep legacy defaults for future groups until every client supports explicit_readers",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let before = Manifest::load(&ctx.config_dir)?;
    let actor = team::admin(&before, &ctx.state_dir)?;
    if !before.members.is_empty() || !before.groups.is_empty() || before.team.is_some() {
        return Err(MusterError::Usage("isolation initializes a single-owner fleet only. Use member, machine assign and group commands for an existing team".into()));
    }
    let recovery = before.recovery.as_ref().ok_or_else(|| {
        MusterError::Security("isolation requires an independent recovery recipient".into())
    })?;
    let mut recipients = BTreeSet::from([&recovery.recipient]);
    let mut signers = BTreeSet::from_iter(recovery.signing_key.iter());
    let mut after = before.clone();
    after.explicit_readers = !params.get_bool("current-groups-only");
    let vault = Vault::open(&ctx.config_dir)?;
    let groups = vault.groups()?;
    for (name, machine) in &before.machines {
        if !recipients.insert(&machine.recipient)
            || !machine
                .signing_key
                .as_ref()
                .is_some_and(|s| signers.insert(s))
        {
            return Err(MusterError::Security(
                "isolation requires distinct identities and signing keys for all machines".into(),
            ));
        }
        after.members.insert(
            name.clone(),
            Member {
                role: if name == &actor.machine {
                    Role::Admin
                } else {
                    Role::Member
                },
                status: MemberStatus::Active,
                machines: vec![name.clone()],
                ..Member::default()
            },
        );
    }
    let mut grants = BTreeMap::<String, BTreeSet<String>>::new();
    for pair in params.get_list("allow") {
        let (name, group) = pair
            .split_once('=')
            .ok_or_else(|| MusterError::Usage("expected --allow peer=group or peer=-".into()))?;
        if name == actor.machine
            || !before.machines.contains_key(name)
            || (group != "-" && !groups.iter().any(|g| g == group))
        {
            return Err(MusterError::Usage(format!(
                "unknown peer or vault group in '{pair}'"
            )));
        }
        let items = grants.entry(name.into()).or_default();
        items.insert(group.into());
        if items.len() > 1 && items.contains("-") {
            return Err(MusterError::Usage(format!(
                "conflicting access for '{name}'"
            )));
        }
    }
    if grants.len() + 1 != before.machines.len() {
        return Err(MusterError::Usage(
            "specify --allow for every other machine, including peers without access".into(),
        ));
    }
    for name in &groups {
        let mut group = Group::default();
        group.readers.machines.push(actor.machine.clone());
        for (peer, allowed) in &grants {
            if allowed.contains(name) {
                group.readers.machines.push(peer.clone());
            }
        }
        after.groups.insert(name.clone(), group);
    }

    let identity = Identity::load(&ctx.state_dir)?;
    for group in &groups {
        vault.verify_readers(group, &identity)?;
        let current = vault.readers(group)?;
        if team::group_recipients(&after, group)
            .iter()
            .any(|r| !current.contains(r))
        {
            return Err(MusterError::Security(format!(
                "isolation cannot add readers to '{group}'. Reconcile group access first"
            )));
        }
    }
    let changes = team::pending_rekeys(ctx, &vault, &before, &after)?;
    let result = json!({
        "dry_run": ctx.dry_run,
        "admin": actor.machine,
        "allowed": grants,
        "explicit_readers": after.explicit_readers,
        "reencrypted_groups": changes.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        "rotation_advice": team::ROTATION_ADVICE,
    });
    if ctx.dry_run {
        return Ok(result);
    }
    ctx.confirm(&format!(
        "Make '{}' the only administrative machine and change access to {} vault groups?",
        actor.machine,
        changes.len()
    ))?;
    crate::trust::ensure_can_sign(ctx, Some(&after), &groups)?;
    let txn = crate::revocation_tx::Txn::begin(ctx)?;
    after.save(txn.dir())?;
    team::rekey(&mut Vault::open(txn.dir())?, &changes, &identity)?;
    txn.commit(
        ctx,
        &actor.message("feat(fleet): isolate machine permissions"),
    )?;
    team::publish(ctx);
    Ok(result)
}
