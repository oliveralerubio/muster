//! Glue between commands and [`crate::fleet_state`]: verify the repo before a
//! command consumes security state, and re-sign as part of every commit that
//! changes it. See `docs/adr/0005-signed-fleet-state.md`.

use std::io::BufRead;
use std::path::Path;

use crate::context::Context;
use crate::errors::MusterError;
use crate::fleet_state::{self, FleetState, TrustAnchor, Verification, VerifyOptions};
use crate::git;
use crate::identity::Identity;
use crate::manifest::Manifest;
use crate::output::{Diagnostic, Severity};
use crate::signing::{self, Signer};

/// Commands that consume security state (recipients, vault ciphertext,
/// roles, secret policies) and so verify the signed fleet state first.
/// Everything else only gets the one-time legacy migration below.
pub(crate) const SECURITY_CONSUMING: &[&str] = &[
    "sync",
    "status",
    "doctor",
    "approve",
    "reject",
    "revoke",
    "enroll",
    "machine.add",
    "machine.rm",
    "machine.assign",
    "machine.isolate",
    "agents.apply",
    "plan",
    "effective",
    "member.add",
    "member.approve",
    "member.reject",
    "member.rm",
    "member.role",
    "member.profile",
    "group.create",
    "group.rekey",
    "group.grant",
    "group.revoke",
    "secret.get",
    "secret.run",
    "secret.exec",
    "secret.fetch",
    "secret.approve",
    "secret.check",
    "secret.deny",
    "secret.revoke",
    "secret.requests",
    "secret.leases",
    "secret.add",
    "secret.prompt",
    "secret.rotate",
    "secret.rm",
    "import.bws",
];

/// [`guard`] for a read that runs while another command of this process does:
/// the same verification of the signed state against the pin, and nothing
/// else. It recovers, pins and migrates nothing, because a journal found now
/// can be the live one of that command. `false` when only the full guard can
/// answer: no pin yet (first use is a decision), or a revocation or Cloud pull
/// that is staged or was interrupted. The journal of an unsigned change needs
/// no such check: it only matters when the content does not verify, and that
/// is an error here.
#[cfg(feature = "native")]
pub(crate) fn guard_beside(ctx: &mut Context, command: &str) -> Result<bool, MusterError> {
    if TrustAnchor::load(&ctx.state_dir)?.is_none()
        || crate::revocation_tx::pending(&ctx.state_dir)
        || crate::sync_transport::pull_interrupted(&ctx.state_dir)
    {
        return Ok(false);
    }
    // What keeps `guard` from writing anything.
    ctx.dry_run = true;
    guard(ctx, command, false)?;
    Ok(true)
}

/// Pre-flight for a registry command: verify the fleet state when the config
/// repo has one (a pin or a `fleet.state.json`), and migrate a legacy repo
/// when a mutating command runs on an enrolled machine.
pub fn guard(ctx: &mut Context, command: &str, mutating: bool) -> Result<(), MusterError> {
    // Commands that diagnose or repair trust are never blocked by the
    // recoveries below.
    let exempt =
        matches!(command, "init" | "uninstall" | "doctor") || command.starts_with("trust.");
    // A revocation interrupted mid-publication is completed (or discarded)
    // before anything reads the repo: no user action needed.
    // Recovery shares the mutation lock: while another command runs, its
    // staged transaction is live, not debris, and is left alone.
    // It writes and commits in the config repo, so while the user has an
    // unfinished merge, rebase or cherry-pick there it waits, and commands
    // that change the fleet (a second revocation would replace its journal)
    // wait with it.
    if !ctx.dry_run && crate::revocation_tx::pending(&ctx.state_dir) {
        if let Some(pending) = crate::git::pending_operation(&ctx.config_dir)? {
            let message = format!(
                "an interrupted revocation waits to be completed: {}",
                pending.message(&ctx.config_dir)
            );
            if mutating && !exempt {
                return Err(MusterError::Operational(message));
            }
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "revocation_recovery_waiting",
                message,
            ));
        } else if let Some(_lock) = crate::lock::try_acquire(&ctx.state_dir)? {
            if crate::revocation_tx::recover(&ctx.config_dir, &ctx.state_dir)? {
                ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "revocation_recovered",
                    "an interrupted revocation was completed automatically",
                ));
            }
        }
    }
    // A command that died half-way through a change it never signed is
    // undone from its journal, under the same lock as live commands.
    if !ctx.dry_run && crate::platform::exists(&journal_file(&ctx.state_dir, &ctx.config_dir)) {
        if let Some(_lock) = crate::lock::try_acquire(&ctx.state_dir)? {
            recover_interrupted(ctx)?;
        }
    }
    // Likewise a Cloud pull interrupted while it changed local history is
    // rolled back to where it started; the next pull redoes it. When the
    // user has started a Git operation of their own since, the rollback is
    // dropped instead (see `recover_interrupted_pull`).
    if !ctx.dry_run && crate::sync_transport::pull_interrupted(&ctx.state_dir) {
        if let Some(_lock) = crate::lock::try_acquire(&ctx.state_dir)? {
            use crate::sync_transport::PullRecovery;
            match crate::sync_transport::recover_interrupted_pull(&ctx.state_dir) {
                Ok(PullRecovery::None) => {}
                Ok(PullRecovery::RolledBack(dir)) => ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "cloud_pull_recovered",
                    format!(
                        "an interrupted Cloud pull was rolled back to the previous history of \
                         {}; `muster sync --pull` redoes it",
                        dir.display()
                    ),
                )),
                Ok(PullRecovery::SetAside(name)) => ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "cloud_pull_journal_unusable",
                    format!(
                        "the journal of an interrupted Cloud pull could not be used and was \
                         kept as {name} in the Cloud state directory; the repository is \
                         verified as it is"
                    ),
                )),
                Ok(PullRecovery::LeftToUser { aside, operation }) => ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "cloud_pull_left_to_user",
                    format!(
                        "an interrupted Cloud pull was not rolled back, because the rollback \
                         would discard a Git operation started since; its journal was kept as \
                         {aside} in the Cloud state directory and the repository is verified \
                         as it is: {operation}"
                    ),
                )),
                Err(e) if exempt => ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "cloud_pull_journal_unusable",
                    format!("an interrupted Cloud pull could not be rolled back: {e}"),
                )),
                Err(e) => return Err(e),
            }
        }
    }
    // `sync` refuses while the user has an unfinished merge, rebase or
    // cherry-pick (or index conflicts) in the config repo, before the
    // manifest check below can stop on its conflicted files without naming
    // it.
    if command == "sync" {
        crate::git::ensure_no_pending_operation(&ctx.config_dir)?;
    }
    if command == "init" || command == "uninstall" || command.starts_with("trust.") {
        return Ok(());
    }
    // `join` runs only where there is no config, pin or signed state to verify
    // yet (anything else is refused here, before a pull); the fleet it pulls
    // is verified by `verify_pulled` exactly like `sync --remote --pull`. A
    // machine that already pinned a fleet is verified in full like any
    // mutating command: `join` then only resumes an invitation it was
    // waiting on, and refuses everything else itself.
    // (`join` runs `preflight` itself, except when it resumes a join through
    // a hub that already admitted this machine.)
    if command == "join" && TrustAnchor::load(&ctx.state_dir)?.is_none() {
        return Ok(());
    }
    // Every mutating command verifies in full, even one not listed as
    // security-consuming: otherwise `seal_if_changed` would sign (launder) an
    // attacker's edit to the working tree. A repo with neither a signed state
    // nor a pin verifies as `Legacy` and is migrated below.
    let consuming = SECURITY_CONSUMING.contains(&command) || mutating;
    if !consuming {
        return Ok(());
    }
    let manifest = match Manifest::load(&ctx.config_dir) {
        Ok(m) => m,
        Err(e) => {
            let pinned = TrustAnchor::load(&ctx.state_dir)?.is_some()
                || crate::platform::exists(&ctx.config_dir.join(fleet_state::STATE_FILE));
            if !pinned {
                return Ok(());
            }
            // A signed fleet without its governance is never "no policy".
            // Missing and unreadable are different situations: a missing file
            // is restored from a trusted copy, a present but broken one is
            // fixed in place (or restored) — never silently re-signed.
            let exists = crate::platform::exists(&ctx.config_dir.join(crate::manifest::FILE_NAME));
            let situation = if exists {
                format!(
                    "muster.toml cannot be read ({e}); fix the file, or restore it from a \
                     trusted copy"
                )
            } else {
                format!("muster.toml is missing ({e}); restore it from a trusted copy")
            };
            let message = format!(
                "{situation} but this fleet has a trust pin or signed state; muster refuses to \
                 run until the governance it can verify is back"
            );
            if command == "doctor" {
                ctx.fleet_state_invalid = true;
                ctx.diag(Diagnostic::new(
                    Severity::Error,
                    "fleet_state_invalid",
                    message,
                ));
                return Ok(());
            }
            return Err(MusterError::Security(message));
        }
    };
    // A Cloud pull that joins another history names the REMOTE fleet with
    // `--expect-signer` / `--expect-state`. The local scaffold this machine
    // generated for itself is signed by its own key and carries a different
    // state hash, so enforcing either expectation here would reject the join
    // before anything is downloaded. They keep being enforced where they
    // belong: against the staged incoming history
    // (`sync_transport::verify_and_checkout`) and at the post-checkout
    // pinning — both read `ctx.expect_signer` / `ctx.expect_state`, restored
    // below before the transport runs.
    let joining_cloud_pull = ctx.sync_cloud_pull
        && matches!(
            crate::cloud_client::CloudLink::load(&ctx.state_dir),
            Ok(Some(_))
        )
        && matches!(
            (
                crate::fleet_state::FleetState::load(&ctx.config_dir),
                crate::signing::Signer::load(&ctx.state_dir),
            ),
            (Ok(Some(state)), Ok(Some(signer))) if signer.public() == state.payload.signer
        );
    let (remote_signer, remote_state) = if joining_cloud_pull {
        (ctx.expect_signer.take(), ctx.expect_state.take())
    } else {
        (None, None)
    };
    // The scaffold is scaffolding: this join is about to replace it with the
    // remote fleet whose state the user named. Pinning the scaffold here
    // would only have to be dropped again (and a pin of the machine's own
    // genesis must never masquerade as an accepted fleet), so the local
    // verification does not persist one. Content checks are unchanged.
    // A read-only run (`doctor` without `--fix`) verifies without pinning.
    let persist = !ctx.dry_run && !joining_cloud_pull && !ctx.read_only;
    let verification = match verify(ctx, &manifest, persist) {
        // `doctor` reports a failed verification next to its other findings.
        Err(error)
            if command == "doctor" && matches!(error.unreported(), MusterError::Security(_)) =>
        {
            ctx.fleet_state_invalid = true;
            ctx.diag(Diagnostic::new(
                Severity::Error,
                "fleet_state_invalid",
                error.to_string(),
            ));
            return Ok(());
        }
        other => other?,
    };
    if remote_signer.is_some() {
        ctx.expect_signer = remote_signer;
    }
    if remote_state.is_some() {
        ctx.expect_state = remote_state;
    }
    if verification == Verification::Legacy && mutating && !ctx.dry_run {
        migrate_legacy(ctx, manifest)?;
    }
    if mutating && !ctx.dry_run && git::is_repo(&ctx.config_dir) {
        ctx.signed_snapshot = Some(Snapshot::take(ctx)?);
    }
    // A governance change short of its admin co-signatures is held: this
    // machine keeps its last accepted state, so a command that would consume
    // the repo's new recipients, roles or policies fails closed. `sync` still
    // pulls (to receive the co-signatures) and applies nothing; `doctor`
    // reports; `trust cosign` is how an admin completes the quorum.
    if ctx.governance_pending && !matches!(command, "sync" | "doctor") {
        return Err(MusterError::Security(format!(
            "`muster {}` refused: the repo holds a governance change that has not gathered \
             enough admin signatures, and this machine keeps using the last accepted state. \
             An admin reviews it with `muster trust cosign`; run `muster sync --pull` to \
             receive the co-signatures",
            command.replace('.', " ")
        )));
    }
    Ok(())
}

/// Whether [`guard`] would let `sync` through as things are, with nothing to
/// recover, pin, migrate or ask first. Changes and reports nothing, so it can
/// run without the mutation lock; the guard itself still decides under it.
#[cfg(feature = "native")]
pub(crate) fn would_pass(ctx: &Context) -> bool {
    let waiting = crate::revocation_tx::pending(&ctx.state_dir)
        || crate::platform::exists(&journal_file(&ctx.state_dir, &ctx.config_dir))
        || crate::sync_transport::pull_interrupted(&ctx.state_dir);
    if waiting || !has_pin(&ctx.state_dir) || Manifest::load(&ctx.config_dir).is_err() {
        return false;
    }
    let globals = crate::context::Globals {
        config: Some(ctx.config_dir.clone()),
        dry_run: true,
        quiet: true,
        ..Default::default()
    };
    Context::new(globals).is_ok_and(|mut trial| {
        trial.is_tty = false;
        trial.expect_signer = ctx.expect_signer.clone();
        trial.expect_state = ctx.expect_state.clone();
        guard(&mut trial, "sync", true).is_ok()
    })
}

/// Asks the user on a terminal to type `expected` back. Never satisfied by
/// `--yes`; without a terminal the `refusal` is returned as a Security error.
fn confirm_typed(
    ctx: &Context,
    intro: &str,
    expected: &str,
    guidance: Option<&str>,
    refusal: &str,
) -> Result<(), MusterError> {
    if !ctx.is_tty {
        return Err(MusterError::Security(refusal.to_string()));
    }
    eprintln!("{intro}");
    eprintln!("  {expected}");
    if let Some(guidance) = guidance {
        eprintln!("{guidance}");
    }
    eprint!("Type the fingerprint above to trust it: ");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|e| MusterError::Operational(format!("cannot read answer: {e}")))?;
    if answer.trim().eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(MusterError::Security(
            "the fingerprint typed does not match; nothing was pinned".into(),
        ))
    }
}

/// First use on this machine: there is no pin, the repo carries a signed
/// state, and nothing named its signer. The signer must come from
/// `--expect-signer`, a typed confirmation on a terminal, or be this
/// machine's own key.
fn confirm_first_use(ctx: &Context, has_pin: bool) -> Result<(), MusterError> {
    // `has_pin` reflects the EFFECTIVE anchor of this verification, not the
    // disk file: when a confirmed join replaces an old fleet, the pin being
    // replaced is not the fleet being confirmed, so first-use rules apply to
    // the incoming history exactly as on a machine that never pinned.
    if ctx.expect_signer.is_some() || ctx.expect_state.is_some() || has_pin {
        return Ok(());
    }
    let Some(state) = FleetState::load(&ctx.config_dir)? else {
        return Ok(());
    };
    let signer = &state.payload.signer;
    if Signer::load(&ctx.state_dir)?.is_some_and(|own| &own.public() == signer) {
        return Ok(());
    }
    let fingerprint = signing::fingerprint(signer);
    confirm_typed(
        ctx,
        "This machine has not pinned a fleet yet. The repository's state is signed by:",
        &fingerprint,
        Some(
            "Compare this fingerprint with `muster trust show` on a machine you already trust \
             (or pass `--expect-signer <fingerprint>`).",
        ),
        &format!(
            "first use: this machine has not pinned a fleet and the repo is signed by \
             {fingerprint}. Compare that with `muster trust show` on a machine you already \
             trust, then re-run with --expect-signer <fingerprint> (or run interactively to \
             confirm it)"
        ),
    )
}

/// Verifies the repo against the pin, reporting a first-use pin as an info diagnostic.
/// How the final verification obtains its trust anchor. `FromDisk` is the
/// normal path (load the pin from `state_dir`). `Explicit` evaluates against
/// the given pin — or against nothing (first-use rules) — WITHOUT touching
/// the pin on disk, so a refused verification can never leave the machine
/// unpinned and the accepted replacement is published atomically afterwards.
pub(crate) enum Anchor<'a> {
    FromDisk,
    Explicit(Option<&'a TrustAnchor>),
}

pub fn verify(
    ctx: &mut Context,
    manifest: &Manifest,
    persist: bool,
) -> Result<Verification, MusterError> {
    verify_anchored(ctx, manifest, persist, Anchor::FromDisk)
}

pub(crate) fn verify_anchored(
    ctx: &mut Context,
    manifest: &Manifest,
    persist: bool,
    anchor: Anchor<'_>,
) -> Result<Verification, MusterError> {
    // Whatever the entry point, creating a first pin from someone else's
    // signature needs `--expect-signer` or a typed confirmation.
    if persist {
        let has_pin = match anchor {
            Anchor::FromDisk => TrustAnchor::load(&ctx.state_dir)?.is_some(),
            Anchor::Explicit(explicit) => explicit.is_some(),
        };
        confirm_first_use(ctx, has_pin)?;
    }
    let loaded;
    let anchor = match anchor {
        Anchor::FromDisk => {
            loaded = TrustAnchor::load(&ctx.state_dir)?;
            loaded.as_ref()
        }
        Anchor::Explicit(explicit) => explicit,
    };
    // Pure verification: the pin on disk is never mutated here. The verdict
    // (and the anchor to adopt, if any) comes back without side effects.
    let (result, adopt) = fleet_state::verify_against(
        &ctx.config_dir,
        manifest,
        anchor,
        &VerifyOptions {
            expect_signer: ctx.expect_signer.as_deref(),
            expect_state: ctx.expect_state.as_deref(),
            persist,
            check_content: true,
        },
    )?;
    // Publication is the last step and the ONLY disk mutation: `save` is
    // atomic (write + rename), so the pin on disk always holds either the
    // previous boundary or the accepted replacement — never nothing.
    // Skip rewriting when the pin on disk is already identical.
    if persist {
        if let Some(pin) = adopt {
            if anchor != Some(&pin) {
                pin.save(&ctx.state_dir)?;
            }
        }
    }
    ctx.governance_pending = false;
    if let Verification::Pending {
        epoch,
        signer,
        received,
        required,
        diff,
    } = &result
    {
        ctx.governance_pending = true;
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "governance_pending",
            format!(
                "governance change at epoch {epoch} signed by {} has {received} of {required} \
                 required admin signatures and is NOT accepted; this machine keeps using the \
                 last accepted state. Change:\n{diff}",
                signing::fingerprint(signer)
            ),
        ));
    }
    if let Verification::Verified {
        epoch,
        signer,
        first_use: true,
    } = &result
    {
        // A signer named in advance (`--expect-signer` or an invitation link
        // from the admin) was already checked out of band: nothing to ask.
        let check = if ctx.expect_signer.is_some() {
            "it matches the signer you were given"
        } else {
            "check this fingerprint out of band with the admin who approved you (or pass \
             --expect-signer)"
        };
        ctx.diag(Diagnostic::new(
            Severity::Info,
            "fleet_signer_pinned",
            format!(
                "pinned fleet signer {} at epoch {epoch}; {check}",
                signing::fingerprint(signer)
            ),
        ));
    }
    Ok(result)
}

/// The machine name of this machine in `manifest`, matched by age recipient.
fn local_machine(ctx: &Context, manifest: &Manifest) -> Option<String> {
    let recipient = Identity::load(&ctx.state_dir).ok()?.recipient();
    let local = crate::machine::load_name(&ctx.state_dir);
    manifest
        .machines
        .iter()
        .filter(|(_, m)| m.recipient == recipient)
        .map(|(name, _)| name.clone())
        .max_by_key(|name| Some(name) == local.as_ref())
}

/// Whether the repo looks like one this machine alone created: no remote, only
/// this machine in the manifest, and no committed version of `muster.toml`
/// that ever listed another machine.
fn created_by_this_machine(ctx: &Context, manifest: &Manifest) -> bool {
    let Ok(identity) = Identity::load(&ctx.state_dir) else {
        return false;
    };
    let recipient = identity.recipient();
    let only_self = |m: &Manifest| m.machines.values().all(|e| e.recipient == recipient);
    if manifest.machines.len() != 1 || !only_self(manifest) {
        return false;
    }
    if !git::is_repo(&ctx.config_dir) {
        return true;
    }
    if git::has_remote(&ctx.config_dir) {
        return false;
    }
    let Ok(commits) =
        git::commits_touching_oldest_first(&ctx.config_dir, crate::manifest::FILE_NAME)
    else {
        return false;
    };
    commits.iter().all(|commit| {
        git::file_at(&ctx.config_dir, commit, crate::manifest::FILE_NAME)
            .and_then(|text| Manifest::parse(&text, crate::manifest::FILE_NAME).ok())
            .is_some_and(|past| only_self(&past))
    })
}

/// A repo from before signed state: the first mutating command on an
/// enrolled machine signs epoch 1 (no user step), publishing this machine's
/// signing key. In team mode only an admin's machine may be the root.
fn migrate_legacy(ctx: &mut Context, mut manifest: Manifest) -> Result<(), MusterError> {
    let Some(name) = local_machine(ctx, &manifest) else {
        return Ok(());
    };
    if !manifest.members.is_empty() && crate::team::admin(&manifest, &ctx.state_dir).is_err() {
        return Ok(());
    }
    let signer = Signer::load_or_create(&ctx.state_dir)?;
    // Signing epoch 1 makes this machine the root of trust. That is automatic
    // only for a repo this machine created and has never shared: someone must
    // otherwise confirm that this machine should be the root. A manifest
    // pruned down to one machine is not proof of that, so the history and the
    // remote decide, not the current machine count.
    if !created_by_this_machine(ctx, &manifest) {
        let fingerprint = signing::fingerprint(&signer.public());
        confirm_typed(
            ctx,
            "This repo has no signed fleet state. This machine would sign it and become the \
             root of trust, with signing key:",
            &fingerprint,
            None,
            &format!(
                "this repo has no signed fleet state and was not created by this machine alone \
                 (remote, other machines or a history with them); refusing to sign it from \
                 this machine ({fingerprint}) without confirmation. Run the command \
                 interactively, or on the machine that ran `muster init`"
            ),
        )?;
    }
    let entry = manifest
        .machines
        .get_mut(&name)
        .expect("machine found just above");
    match entry.signing_key.as_deref() {
        Some(published) if published != signer.public() => {
            return Err(MusterError::Security(format!(
                "machine '{name}' publishes a signing key that is not the one in {}; \
                 refusing to create the signed fleet state",
                ctx.state_dir.display()
            )))
        }
        Some(_) => {}
        None => {
            entry.signing_key = Some(signer.public());
            manifest.save(&ctx.config_dir)?;
        }
    }
    fleet_state::seal(&ctx.config_dir, &ctx.state_dir, &manifest, &signer, true)?;
    ctx.diag(Diagnostic::new(
        Severity::Warning,
        "fleet_state_initialized",
        format!(
            "this repo had no signed fleet state; machine '{name}' signed epoch 1 ({}). Other \
             machines pin it on their next sync; verify the fingerprint out of band",
            signing::fingerprint(&signer.public())
        ),
    ));
    Ok(())
}

/// Commit the working tree, re-signing the fleet state first when the
/// security fields or the vault changed. Replaces `git::commit_if_configured`
/// for every command that can change them.
///
pub fn commit(ctx: &mut Context, message: &str) -> Result<bool, MusterError> {
    sign(ctx)?;
    let committed = git::commit_if_configured(&ctx.config_dir, message)?;
    // A command may commit more than once: what it committed is kept even
    // when a later step fails (see [`settle`]).
    if ctx.signed_snapshot.is_some() {
        ctx.signed_snapshot = Some(Snapshot::take(ctx)?);
    }
    Ok(committed)
}

/// Whether the signed files verify against the fleet state as they are.
fn content_is_signed(config_dir: &Path) -> bool {
    let Ok(manifest) = Manifest::load(config_dir) else {
        return false;
    };
    match FleetState::load(config_dir) {
        Ok(Some(state)) => fleet_state::is_current(config_dir, &manifest, &state).unwrap_or(false),
        _ => false,
    }
}

/// Ends a mutating command: when it leaves signed files that no fleet
/// signature covers (it failed, or could not sign), they go back to how it
/// found them, so a refused or broken command never leaves behind content
/// that every later verification would reject. Signed leftovers (a failed
/// Git commit after a successful signature) stay: they verify as they are.
pub(crate) fn settle(ctx: &mut Context) -> Result<(), MusterError> {
    let Some(snapshot) = ctx.signed_snapshot.take() else {
        return Ok(());
    };
    undo_unsigned(ctx, &snapshot)?;
    remove_journal(&journal_file(&ctx.state_dir, &ctx.config_dir))
}

/// Restores `snapshot` when the signed files no longer verify. Returns
/// whether it did. A stale snapshot is never applied: the repo is left as it
/// is and the refusal names the repair.
fn undo_unsigned(ctx: &mut Context, snapshot: &Snapshot) -> Result<bool, MusterError> {
    if content_is_signed(&ctx.config_dir) {
        return Ok(false);
    }
    if !snapshot.is_current(ctx)? {
        ctx.diag(
            Diagnostic::new(
                Severity::Warning,
                "unsigned_change_left",
                "a muster command failed and left signed files that no fleet signature covers, \
                 after the repo had moved on (a pull or a commit), so they were not put back \
                 automatically",
            )
            .with_suggestion("muster doctor --fix --yes"),
        );
        return Ok(false);
    }
    snapshot.restore(ctx)?;
    Ok(true)
}

/// Undoes what a command that died half-way left in the signed files, from
/// its journal. Runs under the mutation lock, before verification.
fn recover_interrupted(ctx: &mut Context) -> Result<(), MusterError> {
    let journal = journal_file(&ctx.state_dir, &ctx.config_dir);
    let Some(snapshot) = Snapshot::load(&journal)? else {
        return Ok(());
    };
    if undo_unsigned(ctx, &snapshot)? {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "interrupted_change_restored",
            "a muster command stopped half-way through a change it never signed; the files it \
             had changed were put back as they were",
        ));
    }
    remove_journal(&journal)
}

fn remove_journal(path: &Path) -> Result<(), MusterError> {
    match crate::platform::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(MusterError::Operational(format!("{}: {e}", path.display())))
        }
        _ => Ok(()),
    }
}

fn sign(ctx: &mut Context) -> Result<(), MusterError> {
    if !ctx.dry_run {
        fleet_state::ensure_not_behind_pin(&ctx.config_dir, &ctx.state_dir, "commit on top of")?;
    }
    seal_if_changed(ctx)
}

fn seal_if_changed(ctx: &mut Context) -> Result<(), MusterError> {
    if ctx.dry_run || !git::is_repo(&ctx.config_dir) {
        return Ok(());
    }
    let dir = ctx.config_dir.clone();
    seal_in(ctx, &dir, true)?;
    Ok(())
}

/// The key that may sign the next fleet state: the recovery signer when the
/// command runs with recovery authority (so peers recognize the break-glass),
/// else this machine's key, provided `pin` lists it as a writer (vault-only
/// change) or an admin (governance change).
fn authorized_signer<'a>(
    recovery: Option<&'a Signer>,
    local: Option<&'a Signer>,
    pin: &TrustAnchor,
    vault_only: bool,
) -> Result<&'a Signer, MusterError> {
    let allowed = if vault_only {
        &pin.writers
    } else {
        &pin.admins
    };
    match (recovery, local) {
        (Some(r), _) if allowed.contains(&r.public()) => Ok(r),
        (_, Some(s)) if allowed.contains(&s.public()) => Ok(s),
        _ => Err(MusterError::Security(format!(
            "this machine cannot sign the fleet state: its signing key is not {} under the \
             last accepted state. {}",
            if vault_only {
                "an authorized writer"
            } else {
                "an admin key"
            },
            if local.is_some() {
                "Run the change on an admin machine, or have an admin approve this machine's \
                 key (`muster sync` here publishes it; `muster approve <machine>` there)."
            } else {
                "Run `muster sync` here to publish this machine's key, then `muster approve \
                 <machine>` on an admin machine."
            }
        ))
        .with_diagnostic(
            "cannot_sign_fleet_state",
            Some(
                "Nothing was written. Run this change on a machine that can sign the fleet, \
                 or approve this machine's key from one: `muster approve <machine>`."
                    .into(),
            ),
        )),
    }
}

/// Fails before a command writes anything when this machine could not sign
/// the result afterwards, so the user is told before being asked for input.
/// `after` is `muster.toml` as the change will leave it (`None`: unchanged);
/// `groups` are the vault groups it writes. A repo without a signed fleet
/// state needs no signature.
pub(crate) fn ensure_can_sign(
    ctx: &Context,
    after: Option<&Manifest>,
    groups: &[String],
) -> Result<(), MusterError> {
    if ctx.dry_run || !git::is_repo(&ctx.config_dir) {
        return Ok(());
    }
    let Ok(manifest) = Manifest::load(&ctx.config_dir) else {
        return Ok(());
    };
    if FleetState::load(&ctx.config_dir)?.is_none() {
        return Ok(());
    }
    let Some(pin) = TrustAnchor::load(&ctx.state_dir)? else {
        return Err(MusterError::Security(
            "no local trust pin; run `muster sync` to pin the fleet first".into(),
        ));
    };
    let target = after.unwrap_or(&manifest);
    let vault_only = fleet_state::governance_digest(target)? == pin.governance;
    let local = Signer::load(&ctx.state_dir)?;
    let signer = authorized_signer(
        ctx.recovery_signer.as_ref(),
        local.as_ref(),
        &pin,
        vault_only,
    )?;
    if vault_only && !pin.admins.contains(&signer.public()) {
        fleet_state::ensure_reads_groups(target, &signer.public(), groups)?;
    }
    Ok(())
}

/// Every file the fleet signature covers (`muster.toml`, `fleet.state.json`,
/// the vault ciphertexts and sidecars) as a mutating command found it, plus
/// the local pin. [`commit`] puts them back when the change cannot be signed,
/// so a refused command never leaves content that every later verification
/// would reject.
pub(crate) struct Snapshot {
    files: std::collections::BTreeMap<String, Vec<u8>>,
    pin: Option<Vec<u8>>,
    head: Option<String>,
}

/// Config-repo-relative paths of the signed files present now.
fn signed_files(config_dir: &Path) -> Result<Vec<String>, MusterError> {
    let mut paths = vec![
        crate::manifest::FILE_NAME.to_owned(),
        fleet_state::STATE_FILE.to_owned(),
    ];
    let dir = config_dir.join("vault");
    let entries = match crate::platform::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
        Err(e) => return Err(MusterError::Operational(format!("{}: {e}", dir.display()))),
    };
    for entry in entries {
        let entry =
            entry.map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?;
        let is_file = entry.file_type().is_ok_and(|t| t.is_file());
        if let (true, Some(name)) = (is_file, entry.file_name().to_str()) {
            if name.ends_with(".age") || name.ends_with(".meta.json") {
                paths.push(format!("vault/{name}"));
            }
        }
    }
    Ok(paths)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, MusterError> {
    match crate::platform::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(MusterError::Operational(format!("{}: {e}", path.display()))),
    }
}

/// Where the snapshot of a running command on `config_dir` is kept, so a
/// command that dies half-way is undone by the next one on the same repo
/// (one journal per repo: `--config` may name another).
fn journal_file(state_dir: &Path, config_dir: &Path) -> std::path::PathBuf {
    let repo = std::fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    let id = crate::hash::sha256_hex(repo.to_string_lossy().as_bytes());
    state_dir.join(format!("signed-files.{}.journal.json", &id[..16]))
}

impl Snapshot {
    /// Captures the signed files and writes them to the journal.
    pub(crate) fn take(ctx: &Context) -> Result<Self, MusterError> {
        let mut files = std::collections::BTreeMap::new();
        for rel in signed_files(&ctx.config_dir)? {
            if let Some(bytes) = read_optional(&ctx.config_dir.join(&rel))? {
                files.insert(rel, bytes);
            }
        }
        let snapshot = Self {
            files,
            pin: read_optional(&ctx.state_dir.join(fleet_state::TRUST_FILE))?,
            head: git::head_commit_opt(&ctx.config_dir),
        };
        let text = |bytes: &[u8]| signing::to_hex(bytes);
        let journal = serde_json::json!({
            "files": snapshot.files.iter().map(|(k, v)| (k.clone(), text(v))).collect::<std::collections::BTreeMap<_, _>>(),
            "pin": snapshot.pin.as_deref().map(text),
            "head": snapshot.head,
        });
        crate::vault::write_atomic(
            &journal_file(&ctx.state_dir, &ctx.config_dir),
            journal.to_string().as_bytes(),
        )?;
        Ok(snapshot)
    }

    /// The journal a command left behind, `None` when there is none.
    fn load(path: &Path) -> Result<Option<Self>, MusterError> {
        let Some(bytes) = read_optional(path)? else {
            return Ok(None);
        };
        let unreadable = |e: String| MusterError::Operational(format!("{}: {e}", path.display()));
        let journal: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| unreadable(e.to_string()))?;
        let bytes_of = |v: &serde_json::Value| {
            v.as_str()
                .and_then(signing::from_hex)
                .ok_or_else(|| unreadable("a damaged entry".into()))
        };
        let mut files = std::collections::BTreeMap::new();
        for (rel, v) in journal["files"]
            .as_object()
            .ok_or_else(|| unreadable("no files".into()))?
        {
            let signed = rel == crate::manifest::FILE_NAME
                || rel == fleet_state::STATE_FILE
                || rel
                    .strip_prefix("vault/")
                    .is_some_and(|n| !n.is_empty() && !n.contains(['/', '\\']) && n != "..");
            if !signed {
                return Err(unreadable(format!("unexpected path {rel}")));
            }
            files.insert(rel.clone(), bytes_of(v)?);
        }
        let pin = match &journal["pin"] {
            serde_json::Value::Null => None,
            v => Some(bytes_of(v)?),
        };
        let head = journal["head"].as_str().map(str::to_owned);
        Ok(Some(Self { files, pin, head }))
    }

    /// Whether the repo still stands where the snapshot was taken: same
    /// commit, same pin. Otherwise something accepted since (a pull, a
    /// commit) and the captured files would no longer match it.
    fn is_current(&self, ctx: &Context) -> Result<bool, MusterError> {
        Ok(git::head_commit_opt(&ctx.config_dir) == self.head
            && read_optional(&ctx.state_dir.join(fleet_state::TRUST_FILE))? == self.pin)
    }

    /// Puts every signed file back as captured and removes the vault files
    /// created since. Only for a snapshot that [`Self::is_current`].
    fn restore(&self, ctx: &Context) -> Result<(), MusterError> {
        let io = |path: &Path, e: std::io::Error| {
            MusterError::Operational(format!("{}: {e}", path.display()))
        };
        for rel in signed_files(&ctx.config_dir)? {
            if !self.files.contains_key(&rel) && rel.starts_with("vault/") {
                let path = ctx.config_dir.join(&rel);
                crate::platform::fs::remove_file(&path).map_err(|e| io(&path, e))?;
            }
        }
        for (rel, bytes) in &self.files {
            let path = ctx.config_dir.join(rel);
            // Never write through a link that appeared in the repo since.
            if crate::platform::fs::symlink_metadata(&path)
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                crate::platform::fs::remove_file(&path).map_err(|e| io(&path, e))?;
            }
            crate::platform::fs::write(&path, bytes).map_err(|e| io(&path, e))?;
        }
        Ok(())
    }
}

/// Re-signs the repository content under `dir` when it changed. With
/// `persist_pin` false the local pin is left alone (a staged transaction
/// advances it when it publishes).
pub(crate) fn seal_in(
    ctx: &mut Context,
    dir: &Path,
    persist_pin: bool,
) -> Result<Option<FleetState>, MusterError> {
    let Ok(manifest) = Manifest::load(dir) else {
        return Ok(None);
    };
    let Some(state) = FleetState::load(dir)? else {
        return Ok(None);
    };
    if fleet_state::is_current(dir, &manifest, &state)? {
        return Ok(None);
    }
    let pin = TrustAnchor::load(&ctx.state_dir)?.ok_or_else(|| {
        MusterError::Security("no local trust pin; run `muster sync` to pin the fleet first".into())
    })?;
    let vault_only = fleet_state::governance_digest(&manifest)? == pin.governance;
    let local = Signer::load(&ctx.state_dir)?;
    let signer = authorized_signer(
        ctx.recovery_signer.as_ref(),
        local.as_ref(),
        &pin,
        vault_only,
    )?;
    if vault_only && !pin.admins.contains(&signer.public()) {
        // A non-admin writer may only re-sign groups it can read.
        let changed = fleet_state::changed_groups(
            &state.payload.vault,
            &state.payload.vault_meta,
            &fleet_state::vault_hashes(dir)?,
            &fleet_state::vault_meta_hashes(dir)?,
        );
        fleet_state::ensure_reads_groups(&manifest, &signer.public(), &changed)?;
    }
    let enrollments = std::mem::take(&mut ctx.enrollments);
    let sealed = if persist_pin {
        fleet_state::seal_with(dir, &ctx.state_dir, &manifest, signer, false, enrollments)?
    } else {
        fleet_state::seal_unpinned(dir, &ctx.state_dir, &manifest, signer, enrollments)?
    };
    if let Some(state) = &sealed {
        if let Some(why) = fleet_state::refused_by_peers(&ctx.state_dir, state, &manifest)? {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "state_refused_by_peers",
                format!(
                    "the signed state other machines would refuse ({why}); this machine did not \
                     pin it and `muster sync --push` will not publish it"
                ),
            ));
        }
        if let Some((received, required)) =
            fleet_state::pending_quorum(&ctx.state_dir, state, &manifest)?
        {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "governance_pending",
                format!(
                    "this governance change has {received} of {required} required admin \
                     signatures and is pending: other machines keep the last accepted state \
                     until {} more admin(s) run `muster trust cosign`",
                    required - received
                ),
            ));
        }
    }
    Ok(sealed)
}

/// Runs [`verify`] after a pull. On refusal the pull is undone, so the repo
/// keeps its last good state and nothing is applied.
///
/// `joined` means the remote history is unrelated to the local one (the local
/// repo was replaced). That is accepted only with `rejoin` (the user passed
/// `--remote` on purpose); the old pin then belongs to the discarded fleet and
/// is dropped for a fresh first-use pin. Otherwise an unrelated history is
/// refused, so a rewritten remote cannot reset a pinned machine.
/// Whether the current trust pin covers the fleet state this machine signed
/// with its own key at GENESIS — the scaffold `init` created — with the local
/// history rooted in that same genesis. Only such a pin may be dropped on a
/// signer-confirmed join. A pin over any later state this machine
/// *legitimately signed* (epoch ≥ 2, `prev` chained) or over a fleet accepted
/// from elsewhere is the antirollback boundary: an unrelated or old-epoch
/// history must not replace it on a signer name alone — only `--expect-state`
/// confirms that deliberately.
pub(crate) fn pin_covers_own_scaffold(ctx: &Context) -> bool {
    let Ok(Some(pin)) = TrustAnchor::load(&ctx.state_dir) else {
        return false;
    };
    let Ok(Some(state)) = FleetState::load(&ctx.config_dir) else {
        return false;
    };
    let Ok(Some(signer)) = Signer::load(&ctx.state_dir) else {
        return false;
    };
    if state.payload.signer != signer.public()
        || pin.payload_hash != state.payload_hash().unwrap_or_default()
        || state.payload.epoch != 1
        || state.payload.prev.is_some()
    {
        return false;
    }
    // The local history must BE that genesis: its root commit already carries
    // a fleet state signed by this machine's own key. A machine that ever
    // accepted an external fleet has a foreign-signed root, so its pin — even
    // when the current state is own-signed — stays the antirollback boundary.
    let Some(root) = git_root_commit(&ctx.config_dir) else {
        return false;
    };
    let Some(root_state) = git_show_fleet_state(&ctx.config_dir, &root) else {
        return false;
    };
    root_state.payload.signer == signer.public()
}

fn git_root_commit(config_dir: &Path) -> Option<String> {
    let out = crate::platform::process::Command::new("git")
        .current_dir(config_dir)
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .lines()
        .next()
        .map(str::to_owned)
}

fn git_show_fleet_state(config_dir: &Path, rev: &str) -> Option<FleetState> {
    let out = crate::platform::process::Command::new("git")
        .current_dir(config_dir)
        .args(["show", &format!("{rev}:{}", fleet_state::STATE_FILE)])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

pub fn verify_pulled(
    ctx: &mut Context,
    previous: Option<&str>,
    joined: bool,
    rejoin: bool,
    own_scaffold_pin: bool,
) -> Result<(), MusterError> {
    verify_pulled_inner(ctx, previous, joined, rejoin, own_scaffold_pin)?;
    refresh_snapshot(ctx)
}

/// [`verify_pulled`] against an explicit anchor.
pub(crate) fn verify_pulled_from(
    ctx: &mut Context,
    previous: Option<&str>,
    anchor: &TrustAnchor,
    rolled_back: &str,
) -> Result<(), MusterError> {
    verify_pulled_from_inner(ctx, previous, anchor, rolled_back)?;
    refresh_snapshot(ctx)
}

/// A verified pull is the new starting point: a later failure of the same
/// command goes back to it, not to the files from before the pull.
fn refresh_snapshot(ctx: &mut Context) -> Result<(), MusterError> {
    if ctx.signed_snapshot.is_some() {
        ctx.signed_snapshot = Some(Snapshot::take(ctx)?);
    }
    Ok(())
}

fn verify_pulled_inner(
    ctx: &mut Context,
    previous: Option<&str>,
    joined: bool,
    rejoin: bool,
    own_scaffold_pin: bool,
) -> Result<(), MusterError> {
    // The pin is loaded, never pre-deleted: the substitution below is
    // evaluated against an explicit anchor by the pure verifier and only the
    // accepted replacement is published (atomically) inside the verification.
    let pin = TrustAnchor::load(&ctx.state_dir)?;
    let mut dropping = false;
    if joined && previous.is_some() {
        if !rejoin {
            let restored = git::restore_after_pull(&ctx.config_dir, previous);
            return Err(MusterError::Security(rollout_note(
                "the remote history is unrelated to this machine's pinned fleet (rewritten \
                 remote?); to join another fleet on purpose run `muster sync --remote <url> \
                 --pull`",
                restored,
            )));
        }
        if let Some(old) = &pin {
            // Erasing a pin is the antirollback boundary. A pin over the
            // machine's own scaffold (`init` genesis) may be replaced when the
            // join is signer-confirmed — that is the documented first join.
            // A pin over a fleet this machine ACCEPTED from elsewhere — or
            // any state it legitimately signed later (epoch ≥ 2) — keeps the
            // history anchored: neither an unrelated history nor a matching
            // `--expect-signer` may replace it; only the exact state hash
            // confirms the move deliberately.
            if ctx.expect_state.is_none() && !own_scaffold_pin {
                let restored = git::restore_after_pull(&ctx.config_dir, previous);
                return Err(MusterError::Security(rollout_note(
                    format!(
                        "the pulled history is unrelated to the fleet this machine pinned \
                         (epoch {}); a matching --expect-signer alone cannot replace the \
                         antirollback pin: confirm the other fleet's exact state with \
                         `muster sync --pull --expect-state <payload hash from `muster \
                         trust show` there>`",
                        old.epoch
                    ),
                    restored,
                )));
            }
            dropping = true;
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "fleet_rejoined",
                if own_scaffold_pin {
                    format!(
                        "replaced this machine's scaffold with the confirmed remote fleet; \
                         dropped the scaffold pin (epoch {})",
                        old.epoch
                    )
                } else {
                    format!(
                        "joined a different fleet confirmed by --expect-state; dropped the \
                         pin of the previous one (epoch {})",
                        old.epoch
                    )
                },
            ));
        }
    }
    // A confirmed unrelated join evaluates from genesis (first-use rules)
    // even though the previous pin is still on disk; the pure verifier never
    // sees the disk pin, so nothing to restore if it refuses. Every other
    // path keeps the loaded pin.
    let anchor = if dropping {
        Anchor::Explicit(None)
    } else {
        Anchor::Explicit(pin.as_ref())
    };
    let manifest = Manifest::load(&ctx.config_dir);
    let result = manifest.and_then(|m| verify_anchored(ctx, &m, true, anchor));
    if let Err(e) = result {
        let restored = git::restore_after_pull(&ctx.config_dir, previous);
        return Err(rollout_note_err(e, restored));
    }
    Ok(())
}

/// [`verify_pulled`] for a recovered signed fork: the checked-out accepted
/// state is verified against `anchor` (this machine's accepted state before
/// its own never-accepted seals, established by the caller's rollback rule)
/// instead of the pin on disk, and the accepted state becomes the pin. A
/// refusal restores `previous` and leaves the pin untouched.
fn verify_pulled_from_inner(
    ctx: &mut Context,
    previous: Option<&str>,
    anchor: &TrustAnchor,
    rolled_back: &str,
) -> Result<(), MusterError> {
    let result = Manifest::load(&ctx.config_dir)
        .and_then(|m| verify_anchored(ctx, &m, true, Anchor::Explicit(Some(anchor))));
    match result {
        Ok(Verification::Pending { .. }) => {
            // The accepted tip waits for co-signatures and no newer accepted
            // state was adopted: the pin falls back to the anchor, never
            // stays on the rolled-back own seal.
            let pinned = TrustAnchor::load(&ctx.state_dir)?;
            if pinned.is_none_or(|p| p.payload_hash == rolled_back) {
                anchor.save(&ctx.state_dir)?;
            }
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(e) => {
            let restored = git::restore_after_pull(&ctx.config_dir, previous);
            Err(rollout_note_err(e, restored))
        }
    }
}

/// Appends the outcome of the HEAD rollback to a refusal message: rollback
/// failures are reported, never silenced.
fn rollout_note(message: impl std::fmt::Display, restored: Result<(), MusterError>) -> String {
    match restored {
        Ok(()) => format!("{message}; the pulled changes were discarded and nothing was applied"),
        Err(re) => format!(
            "{message}; ROLLBACK INCOMPLETE: the pulled changes may still be in the \
             working repository ({re}); the previous pin was kept"
        ),
    }
}

/// Same, for an already-built error, preserving its kind (and with it the
/// exit code and diagnostic code).
fn rollout_note_err(e: MusterError, restored: Result<(), MusterError>) -> MusterError {
    let Ok(()) = restored else {
        let re = restored.unwrap_err();
        return MusterError::Operational(format!(
            "ROLLBACK INCOMPLETE after a refused pull: the pulled changes may still be in \
             the working repository ({re}); the previous pin was kept. Original error: {e}"
        ));
    };
    e.map_source(|source| match source {
        MusterError::Security(m) => MusterError::Security(format!(
            "{m}; the pulled changes were discarded and nothing was applied"
        )),
        MusterError::Operational(m) => MusterError::Operational(format!(
            "{m}; the pulled changes were discarded and nothing was applied"
        )),
        other => {
            // Rare kinds keep their code; the incomplete-rollback case is
            // impossible here (restore succeeded), so nothing is silenced.
            other
        }
    })
}

/// Whether `state_dir` already holds a pin (used by `doctor`).
pub fn has_pin(state_dir: &Path) -> bool {
    matches!(TrustAnchor::load(state_dir), Ok(Some(_)))
}

#[cfg(test)]
mod journal_tests {
    use super::journal_file;

    #[test]
    fn each_config_repo_has_its_own_journal() {
        let state = std::path::Path::new("/state");
        let a = journal_file(state, std::path::Path::new("/home/a/.config/muster"));
        let b = journal_file(state, std::path::Path::new("/srv/other-fleet"));
        assert_ne!(a, b);
        assert_eq!(
            a,
            journal_file(state, std::path::Path::new("/home/a/.config/muster"))
        );
        assert!(a.starts_with(state));
    }
}
