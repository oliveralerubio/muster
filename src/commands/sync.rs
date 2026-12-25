//! `muster sync`: git transport of the config repo (when it has a remote),
//! then plan + apply through the engine. `--dry-run` = plan only.

use serde_json::{json, Value};

use crate::commands::plan::{target, PROJECT_PARAM};
use crate::context::Context;
use crate::engine::{self, Options};
use crate::errors::MusterError;
use crate::git::{self, Pulled};
use crate::manifest::Manifest;
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

pub const SPEC: CommandSpec = CommandSpec {
    name: "sync",
    about: "Pull/push the config repo, then apply the desired state (backup, generation)",
    params: &[
        ParamSpec {
            name: "expect-state",
            about: "Payload SHA-256 (from `muster trust show` on a trusted machine) of the one fleet state this machine may take as its origin when it pins a fleet for the first time",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "expect-signer",
            about: "Full public key (musterpk1...) or full 256-bit fingerprint (SHA256:<64 hex>) the fleet signer must have when this machine pins the fleet for the first time",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "remote",
            about: "Set the git remote URL of the config repo (joins an existing fleet)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "pull",
            about: "Only pull from the remote (no push)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "push",
            about: "Only push to the remote (no pull)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        PROJECT_PARAM,
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let _lock = if ctx.dry_run {
        None
    } else {
        let held = match ctx.sync_lock.take() {
            Some(file) => Some(file),
            None => try_lock_sync(&ctx.state_dir)?,
        };
        let Some(file) = held else {
            ctx.diag(Diagnostic::new(
                Severity::Info,
                "sync_skipped_locked",
                "another sync is running",
            ));
            return Ok(json!({"skipped": "locked", "applied": false}));
        };
        Some(file)
    };
    // A machine that serves its fleet to invited machines keeps serving it.
    #[cfg(feature = "native")]
    if !ctx.dry_run && crate::hub::is_hub(&ctx.state_dir) {
        if let Err(e) = crate::hub::ensure_running(&ctx.config_dir, &ctx.state_dir) {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "hub_not_running",
                e.to_string(),
            ));
        }
    }
    let mut result = sync(ctx, params);
    #[cfg(feature = "native")]
    if !ctx.dry_run
        && !params.get_bool("pull")
        && result.is_ok()
        && !ctx.failed()
        && !ctx.diagnostics().iter().any(|d| d.code == "push_failed")
    {
        crate::commands::revoke::process_rotations(ctx);
    }
    if !ctx.dry_run {
        let outcome = match &result {
            Ok(_) if !ctx.failed() => "ok",
            Err(MusterError::Conflict(_)) => "conflict",
            Err(e) if e.to_string().contains("conflict with") => "conflict",
            _ => "error",
        };
        let pending_approvals = result
            .as_ref()
            .ok()
            .map(|r| r["approvals"].clone())
            .filter(|value| value.is_array())
            .unwrap_or_else(|| json!([]));
        let approval_needed = !ctx.yes
            && !ctx.is_tty
            && pending_approvals
                .as_array()
                .is_some_and(|items| !items.is_empty());
        if let Ok(r) = result.as_mut() {
            // Unattended agent installs are skipped, not approved.
            r["approval_needed"] = json!(approval_needed);
        }
        let status = json!({
            "ts": time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
            "result": outcome,
            "approval_needed": approval_needed,
            "pending_approvals": if approval_needed { pending_approvals } else { json!([]) },
            "applied": result.as_ref().ok().and_then(|r| r["applied"].as_bool()).unwrap_or(false),
        });
        let pending = ctx.state_dir.join("sync-status.json.partial");
        crate::platform::fs::write(&pending, status.to_string()).map_err(sync_io)?;
        crate::platform::fs::rename(pending, ctx.state_dir.join("sync-status.json"))
            .map_err(sync_io)?;
    }
    // Text mode summarizes; sync-status.json above still records the full JSON
    // result (including `applied`), so the panel and `status` stay accurate.
    result.map(|r| {
        if ctx.format == crate::output::Format::Text {
            Value::String(format_text(&r))
        } else {
            r
        }
    })
}

fn sync_io(e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("sync state: {e}"))
}

/// Whether this machine's identity is enrolled in the manifest on disk
/// (after a join pull, that manifest is the fleet's).
fn enrolled(ctx: &Context) -> bool {
    let Ok(manifest) = Manifest::load(&ctx.config_dir) else {
        return false;
    };
    crate::identity::Identity::load(&ctx.state_dir)
        .map(|identity| {
            manifest
                .machines
                .values()
                .any(|m| m.recipient == identity.recipient())
        })
        .unwrap_or(false)
}

/// First pull of a fleet into a machine with no config yet (`sync --remote
/// <url> --pull` and `join`): creates the repo, pulls `--remote` and verifies
/// the pulled fleet state like any pull (ADR-0005: the signer must be named
/// with `--expect-signer` / `--expect-state` or confirmed on a terminal; a
/// refusal discards what was pulled). Returns the transport report.
pub(crate) fn join_pull(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    git::init_repo(&ctx.config_dir)?;
    let (joined, _) = transport(ctx, params, false)?;
    if !crate::platform::exists(&ctx.config_dir.join(crate::manifest::FILE_NAME)) {
        return Err(MusterError::Operational(
            "the remote has no Muster config yet; run `muster init` on the first machine and `muster sync --push`".into(),
        ));
    }
    Ok(joined)
}

/// Pulls the config repo (verified exactly like `sync --pull`) without
/// applying or pushing anything.
pub(crate) fn pull_verified(ctx: &mut Context) -> Result<Value, MusterError> {
    let mut params = Params::default();
    params.set("pull", Value::Bool(true));
    Ok(transport(ctx, &params, false)?.0)
}

/// Pushes the config repo after this run pulled. When another machine pushed
/// in between (a hub syncs itself right after every push it receives), its
/// commits are pulled with the usual verification and the push is retried.
fn push_after_pull(ctx: &mut Context) -> Result<(), MusterError> {
    for _ in 0..2 {
        match git::push(&ctx.config_dir) {
            Err(e) if git::push_was_behind(&e) => {
                ctx.progress("Remote changed meanwhile; pulling again…");
                pull_verified(ctx)?;
            }
            pushed => return pushed,
        }
    }
    git::push(&ctx.config_dir)
}

/// The lock file remains in place: unlinking it would allow a second inode
/// to be locked while a waiting process still owns the first one.
fn try_lock_sync(
    state_dir: &std::path::Path,
) -> Result<Option<crate::platform::fs::File>, MusterError> {
    crate::lock::create_private_dir(state_dir)?;
    let mut options = crate::platform::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(state_dir.join("sync.lock")).map_err(sync_io)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(crate::platform::fs::TryLockError::WouldBlock) => Ok(None),
        Err(crate::platform::fs::TryLockError::Error(e)) => Err(sync_io(e)),
    }
}

/// Takes the mutation lock for a sync that pulls, downloading what the remote
/// serves first: a slow or silent remote then never blocks the other commands.
/// Nothing is verified or integrated here; `transport` does both under the
/// lock. An error means another command or sync is running: this one yields.
///
/// `sync.lock` is held while downloading and handed to [`run`], but never
/// while waiting: commands that need both take the mutation lock first.
#[cfg(feature = "native")]
pub(crate) fn fetch_then_lock(ctx: &mut Context) -> Result<crate::lock::MutationLock, MusterError> {
    use crate::lock;
    let at_once = |ctx: &Context| lock::acquire_for(&ctx.state_dir, std::time::Duration::ZERO);
    let linked = crate::cloud_client::CloudLink::load(&ctx.state_dir);
    if !matches!(linked, Ok(None)) || !git::has_remote(&ctx.config_dir) {
        return at_once(ctx);
    }
    // Yields to a running command before connecting to anything.
    drop(at_once(ctx)?);
    let syncing = match try_lock_sync(&ctx.state_dir) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(MusterError::Operational("another sync is running".into()));
        }
        // `run` reports it.
        Err(_) => return at_once(ctx),
    };
    ctx.progress("Pulling config repo…");
    ctx.prefetched = git::prefetch(&ctx.config_dir);
    if let Some(lock) = lock::try_acquire(&ctx.state_dir)? {
        ctx.sync_lock = Some(syncing);
        return Ok(lock);
    }
    // A command started meanwhile: the download is worth a short wait.
    drop(syncing);
    lock::acquire(&ctx.state_dir)
}

fn sync(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    // A merge, rebase or cherry-pick the user left unfinished in the config
    // repo (or an index with conflicts) stops the sync before it commits,
    // changes the remote, pulls, pushes or applies anything: committing would
    // conclude the operation and applying would install conflicted files.
    git::ensure_no_pending_operation(&ctx.config_dir)?;
    // A machine with no config yet can join a fleet with `--remote <url> --pull`:
    // it only fetches the repo. Nothing is applied until it is enrolled, since
    // it cannot read the fleet's secrets before that.
    let joining = !ctx.dry_run
        && params.get_string("remote").is_some()
        && params.get_bool("pull")
        && !crate::platform::exists(&ctx.config_dir.join(crate::manifest::FILE_NAME));
    if joining {
        let joined = join_pull(ctx, params)?;
        return Ok(json!({"joined": true, "applied": false, "transport": joined}));
    }
    Manifest::load(&ctx.config_dir)?;
    let target = target(params)?;
    // Before the transport publishes them, while "made here" can still be
    // told apart from "arrived from the remote".
    if !ctx.dry_run {
        let pinned = crate::commands::skill::pin_local_edits(ctx)?;
        if !pinned.is_empty() {
            ctx.diag(Diagnostic::new(
                Severity::Info,
                "skills_pinned",
                format!(
                    "pinned own skill edits made on this machine: {}",
                    pinned.join(", ")
                ),
            ));
        }
    }
    let (transport, skills_updated) = if ctx.dry_run {
        (Value::Null, Vec::new())
    } else {
        transport(ctx, params, true)?
    };
    // A machine that just joined a fleet it is not enrolled in downloads the
    // history but applies nothing (same rule as the Git remote join path):
    // it proposes its enrollment first.
    if transport.get("pulled").and_then(Value::as_str) == Some("joined") && !enrolled(ctx) {
        return Ok(json!({
            "joined": true,
            "applied": false,
            "transport": transport,
            "skills_updated": skills_updated,
        }));
    }
    // Machines that answered one of this admin machine's invitation links
    // are approved as soon as their requests arrive.
    if !ctx.dry_run && !ctx.governance_pending {
        let invited = crate::commands::invite::approve_invited(ctx)?;
        if !invited.is_empty() {
            ctx.diag(Diagnostic::new(
                Severity::Info,
                "invite_approved",
                format!(
                    "approved invited machine(s): {}",
                    invited
                        .into_iter()
                        .map(|(_, m)| m)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }
    if !ctx.dry_run && !ctx.governance_pending {
        signing_keys(ctx)?;
    }
    // A governance change is waiting for admin co-signatures: the pull above
    // may bring them, but nothing is applied from the unaccepted state.
    if ctx.governance_pending {
        return Ok(json!({
            "applied": false,
            "governance_pending": true,
            "transport": transport,
            "skills_updated": skills_updated,
        }));
    }
    let global = target == engine::Target::Global;
    // Apply-receipt provenance is established BEFORE the plan, from the
    // exact accepted revision's verified signed fleet state (read from that
    // commit and covered by the pin): a receipt attests the applied accepted
    // revision with clean configuration — never the worktree's latest state
    // or a later HEAD.
    let receipt_provenance = if global
        && !ctx.dry_run
        && crate::cloud_client::CloudLink::load(&ctx.state_dir)?.is_some()
    {
        crate::receipts::accepted_provenance(ctx)?
    } else {
        None
    };
    // Agents change their configuration formats between Muster releases:
    // new signed adapter definitions are picked up here, before the plan.
    let adapter_definitions = if ctx.dry_run {
        None
    } else {
        let (outcome, diagnostic) = crate::adapters::definitions::refresh_if_due(&ctx.state_dir);
        if let Some(diagnostic) = diagnostic {
            ctx.diag(diagnostic);
        }
        outcome
    };
    engine::recover(ctx)?;
    let options = Options {
        target,
        agent: None,
    };
    let mut result = if ctx.vouched.is_none() {
        if let Some(cached) = engine::try_converged_fast_path(ctx, &options, ctx.dry_run) {
            cached
        } else {
            let plan = engine::plan(ctx, &options)?;
            engine::apply_following_layouts(ctx, plan, &options)?
        }
    } else {
        let plan = engine::plan(ctx, &options)?;
        // A hub that admitted this machine vouched for the code it approved
        // itself: checked on this exact plan, after the pull above.
        let vouched = ctx
            .vouched
            .take()
            .map(|approved| plan.covered_by(&approved));
        let asked_yes = ctx.yes;
        ctx.yes = asked_yes || vouched == Some(true);
        let applied = engine::apply_following_layouts(ctx, plan, &options);
        ctx.yes = asked_yes;
        let mut result = applied?;
        if let Some(vouched) = vouched {
            result["vouched"] = Value::Bool(vouched);
        }
        result
    };
    if global {
        // Freeze the signed receipt BEFORE `team::record_applied` commits
        // bookkeeping: the receipt attests the applied accepted revision,
        // never the bookkeeping commit.
        if let Some(provenance) = &receipt_provenance {
            crate::receipts::freeze_applied_receipt(ctx, provenance, &result)?;
        }
        let recorded = crate::team::record_applied(ctx, &result)?;
        if recorded && transport["pushed"] == true {
            if let Some(link) = crate::cloud_client::CloudLink::load(&ctx.state_dir)? {
                crate::sync_transport::push(ctx, &link)?;
            } else if params.get_bool("push") {
                git::push(&ctx.config_dir)?;
            } else {
                push_after_pull(ctx)?;
            }
        }
        if !ctx.dry_run && !params.get_bool("pull") && !params.get_bool("push") {
            let fleet = crate::commands::machine::sync_fleet_after_local_sync(ctx)?;
            if !fleet.is_null() {
                result["fleet"] = fleet;
            }
        }
    }
    result["transport"] = transport;
    result["skills_updated"] = Value::Array(skills_updated);
    if let Some(outcome) = adapter_definitions {
        result["adapter_definitions"] = outcome;
    }
    Ok(result)
}

/// Machines enrolled before the fleet was signed have no signing key, so
/// they cannot change secrets or governance. Such a machine publishes the key
/// it holds as a request (once); a machine that can approve it is told so on
/// every sync until it does.
fn signing_keys(ctx: &mut Context) -> Result<(), MusterError> {
    use crate::fleet::EnrollmentRequest;
    let manifest = Manifest::load(&ctx.config_dir)?;
    let own = manifest
        .machines
        .iter()
        .find(|(_, m)| crate::commands::enroll::needs_signing_key(ctx, m))
        .map(|(name, _)| name.clone());
    if let Some(name) = own {
        let key = crate::signing::Signer::load_or_create(&ctx.state_dir)?.public();
        let published = EnrollmentRequest::load(&ctx.config_dir, &name)
            .is_ok_and(|r| r.signing_key.as_deref() == Some(key.as_str()));
        if !published {
            crate::commands::enroll::request(ctx, Some(&name), None)?;
        }
        ctx.diag(
            Diagnostic::new(
                Severity::Warning,
                "signing_key_pending",
                format!(
                    "machine '{name}' joined before the fleet was signed and has no signing key \
                     yet, so it cannot change secrets or governance. It asked for key {}",
                    crate::signing::fingerprint(&key)
                ),
            )
            .with_suggestion(format!("On an admin machine: muster approve {name}")),
        );
        return Ok(());
    }
    for req in EnrollmentRequest::pending(&ctx.config_dir)? {
        let keyless = manifest
            .machines
            .get(&req.name)
            .is_some_and(|m| m.signing_key.is_none() && m.recipient == req.recipient);
        if let (true, Some(key)) = (keyless, &req.signing_key) {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "signing_key_approval_needed",
                    format!(
                        "machine '{}' has no signing key and asks for {}; until it is approved it \
                         cannot change secrets or governance. Check that `muster trust show` on \
                         it shows the same fingerprint",
                        req.name,
                        crate::signing::fingerprint(key)
                    ),
                )
                .with_suggestion(format!("muster approve {}", req.name)),
            );
        }
    }
    Ok(())
}

/// `muster sync --format text`: a concise summary. The full per-file diffs
/// stay in the JSON result; text mode reports what happened, not every hunk.
fn format_text(result: &Value) -> String {
    let mut text = String::new();
    if result["joined"] == Value::Bool(true) {
        text.push_str("Joined the fleet's config repo; nothing applied yet. Run `muster enroll` to request joining.\n");
        return text;
    }
    if let Some(transport) = result["transport"].as_object() {
        let pulled = transport.get("pulled").and_then(Value::as_str);
        let pushed = transport.get("pushed").and_then(Value::as_bool);
        match (pulled, pushed) {
            (Some(p), Some(true)) => text.push_str(&format!("Transport: pulled {p}, pushed.\n")),
            (Some(p), _) => text.push_str(&format!("Transport: pulled {p}.\n")),
            (None, Some(true)) => text.push_str("Transport: pushed.\n"),
            (None, Some(false)) if transport.contains_key("held") => text.push_str(&format!(
                "Transport: held by Cloud as proposal {}.\n",
                transport["held"]["proposal_id"].as_str().unwrap_or("?")
            )),
            _ => {}
        }
    }
    if result["adapter_definitions"]["updated"] == Value::Bool(true) {
        text.push_str(&format!(
            "Adapter definitions updated to serial {}.\n",
            result["adapter_definitions"]["serial"]
                .as_u64()
                .unwrap_or_default()
        ));
    }
    if result["governance_pending"] == Value::Bool(true) {
        text.push_str(
            "A governance change is waiting for admin co-signatures; nothing was applied. An \
             admin completes it with `muster trust cosign`.\n",
        );
        return text;
    }
    if result["applied"] == Value::Bool(true) {
        text.push_str(&format!(
            "Applied generation {}: {} change(s).\n",
            result["generation"].as_u64().unwrap_or_default(),
            result["changes"].as_u64().unwrap_or_default()
        ));
        if let Some(agents) = result["agents"].as_array() {
            let mut lines = Vec::new();
            for agent in agents {
                let changed_files = agent["files"]
                    .as_array()
                    .map(|files| {
                        files
                            .iter()
                            .filter(|f| f["changed"] == Value::Bool(true))
                            .count()
                    })
                    .unwrap_or_default();
                if changed_files > 0 {
                    lines.push(format!(
                        "{}: {} file(s) {}",
                        agent["id"].as_str().unwrap_or("?"),
                        changed_files,
                        agent["status"].as_str().unwrap_or("?"),
                    ));
                }
            }
            if !lines.is_empty() {
                text.push_str(&format!("  {}\n", lines.join(", ")));
            }
        }
    } else {
        text.push_str("Nothing to apply; already converged.\n");
    }
    if let Some(approvals) = result["approvals"].as_array().filter(|a| !a.is_empty()) {
        if result["applied"] == Value::Bool(true) && result["approval_needed"] != Value::Bool(true)
        {
            text.push_str(&format!(
                "Approved: {} new or changed item(s).\n",
                approvals.len()
            ));
        } else {
            text.push_str(&format!(
                "Approvals pending: {} (run `muster sync` in a terminal to review them).\n",
                approvals.len()
            ));
        }
    }
    if let Some(updated) = result["skills_updated"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        let names = updated.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        text.push_str(&format!("Skills updated: {}.\n", names.join(", ")));
    }
    text
}

/// Commit local config changes and exchange them with the remote. Skipped
/// when the repo has no remote and no transport flag was given. With
/// `auto_update`, subscribed skills are updated unattended (when the manifest
/// opts in) after pulling and before pushing, so the same run publishes and
/// applies them. Returns the transport report and the updated skill names.
pub(crate) fn transport(
    ctx: &mut Context,
    params: &Params,
    auto_update: bool,
) -> Result<(Value, Vec<Value>), MusterError> {
    let (only_pull, only_push) = (params.get_bool("pull"), params.get_bool("push"));
    let remote = params.get_string("remote");
    let cloud = crate::cloud_client::CloudLink::load(&ctx.state_dir)?;
    if let Some(link) = cloud {
        if remote.is_some() {
            return Err(MusterError::Usage(
                "--remote cannot be combined with a Cloud link; unlink first".into(),
            ));
        }
        if !only_pull && !only_push {
            return Err(MusterError::Operational(
                "Cloud sync needs an explicit --pull (download) or --push (publish)".into(),
            ));
        }
        // Drain queued apply receipts FIRST, while nothing has failed: their
        // delivery must not depend on pull/push steps that can fail later.
        // Receipts that cannot be delivered stay queued and visible without
        // failing this sync.
        crate::receipts::drain(ctx, &link);
        let committed = git::commit_if_configured(&ctx.config_dir, "chore(muster): sync")?;
        if only_push {
            let mut report = crate::sync_transport::push(ctx, &link)?.report();
            report["committed"] = json!(committed);
            return Ok((report, Vec::new()));
        }
        let outcome = crate::sync_transport::pull(ctx, &link)?;
        return Ok((
            json!({"committed": committed, "pulled": outcome.label(), "pushed": false}),
            Vec::new(),
        ));
    }
    if let Some(url) = remote {
        git::set_remote(&ctx.config_dir, url)?;
    }
    if !(git::has_remote(&ctx.config_dir) || only_pull || only_push) {
        let updated = if auto_update {
            crate::commands::skill::auto_update_in_sync(ctx)
        } else {
            Vec::new()
        };
        return Ok((Value::Null, updated));
    }
    let (do_pull, do_push) = match (only_pull, only_push) {
        (false, false) => (true, true),
        flags => flags,
    };
    let committed = git::commit_if_configured(&ctx.config_dir, "chore(muster): sync")?;
    let mut pulled = Value::Null;
    let prefetched = ctx.prefetched.take().filter(|_| do_pull);
    let fetched_first = prefetched.is_some();
    if do_pull {
        if prefetched.is_none() {
            ctx.progress("Pulling config repo…");
        }
        let previous = git::head_commit_opt(&ctx.config_dir);
        // Snapshot BEFORE the pull: whether the pre-pull pin covered this
        // machine's own scaffold (documented first join) or a fleet accepted
        // from elsewhere (antirollback boundary).
        let own_scaffold_pin = crate::trust::pin_covers_own_scaffold(ctx);
        let pull_result = git::pull_with(&ctx.config_dir, prefetched)?;
        // Refuse (and undo) a pull that rolls the fleet back, forges its vault or
        // changes its governance without a valid signature from an authorized signer.
        let joined = matches!(pull_result, Pulled::Joined { .. });
        crate::trust::verify_pulled(
            ctx,
            previous.as_deref(),
            joined,
            params.get_string("remote").is_some(),
            own_scaffold_pin,
        )?;
        pulled = match pull_result {
            Pulled::Empty => json!("remote_empty"),
            Pulled::Updated => json!("updated"),
            // A repo with no commits had no history to replace or back up.
            Pulled::Joined { .. } if previous.is_none() => json!("joined"),
            Pulled::Joined { backup } => {
                ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "joined_fleet",
                    format!(
                        "local config history was unrelated to the remote and was replaced by it (backup: {backup}); run `muster enroll` to join the fleet"
                    ),
                ));
                json!("joined")
            }
        };
    }
    let skills_updated = if auto_update {
        crate::commands::skill::auto_update_in_sync(ctx)
    } else {
        Vec::new()
    };
    let nothing_to_push = fetched_first && git::already_published(&ctx.config_dir);
    if do_push && !nothing_to_push {
        ctx.progress("Pushing config repo…");
        if do_pull {
            push_after_pull(ctx)?;
        } else {
            git::push(&ctx.config_dir)?;
        }
    }
    Ok((
        json!({
            "config_path": ctx.config_dir,
            "committed": committed,
            "pulled": pulled,
            "pushed": do_push,
        }),
        skills_updated,
    ))
}
