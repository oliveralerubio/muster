//! `muster doctor`: independent health checks, each reporting diagnostics
//! with `code`, `message`, `severity`, optional `path`, a `cause` (why it
//! happened) and a `fix` (the exact command that repairs it).
//!
//! Checks (in result order): `git`, `config`, `permissions`, `agents`,
//! `repo`, `vault`, `adapters` (render health + drift, via the engine),
//! `keys` (secret references through `Provider::check`/`resolve`) and
//! `api_keys` (opt-in provider metadata, skipped with `--offline`). A check
//! whose prerequisites are missing is `skipped`.
//!
//! A diagnostic whose problem doctor can repair carries a [`Repair`].
//! `--fix` applies them in passes (git first, then files, then installs,
//! then commits and agent files), re-examining between passes, so a repair
//! that unblocks another check lets that check's repair run in the next pass.
//! Non-destructive repairs run right away. Destructive ones (overwriting or
//! moving a file, cancelling a git operation, re-applying managed
//! configuration over drifted files) need confirmation first; when it is
//! refused nothing at all is changed. Every overwritten or moved file is kept
//! under `<state_dir>/doctor-backups/<time>/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::adapters;
use crate::context::Context;
use crate::engine::{self, Options, Plan, Target};
use crate::errors::MusterError;
use crate::fleet_state::Verification;
use crate::git;
use crate::identity::Identity;
use crate::machine;
use crate::manifest::{self, Manifest};
use crate::output::{Diagnostic, Severity};
use crate::providers::Providers;
use crate::remedy::DOCTOR_YES;
use crate::secrets::{self, Scheme, SecretRef};
use crate::vault::Vault;

mod api_keys;

/// Diagnostic codes owned by the `keys` check; the engine reports the same
/// failures while planning, so they are dropped from `adapters`.
const KEY_CODES: &[&str] = &[
    "provider_unavailable",
    "provider_unauthorized",
    "secret_not_found",
    "provider_rate_limited",
    "invalid_secret_reference",
    "secret_reference_unresolved",
];

/// Codes `muster doctor --fix` can repair on its own. Their remedy in the
/// catalog is [`DOCTOR`] or [`DOCTOR_YES`]; a test keeps both lists equal.
pub const AUTO_REPAIRED: &[&str] = &[
    "insecure_permissions",
    "config_invalid",
    "config_deleted",
    "invalid_agent_lock",
    "adapter_unavailable",
    "agent_unknown",
    "missing_binary",
    "outdated_binary",
    "version_unknown",
    "repo_invalid",
    "repo_dirty",
    "repo_unpushed",
    "repo_unpulled",
    "git_operation_pending",
    "git_index_locked",
    "repo_detached",
    "vault_corrupt",
    "vault_revoked_reader",
    "drift",
    "sync_pending",
    "apply_interrupted",
    "adapter_failed",
    "instructions_missing",
    "secret_leases_corrupt",
    "fleet_state_invalid",
    "vault_unsigned",
    "unsigned_change_left",
    "operational",
    "invalid_config",
    "interrupted",
];

/// A pass that changes nothing ends the repairs; this bounds the rest.
const MAX_PASSES: usize = 6;

/// Run every check, optionally repair, and return the doctor result:
///
/// ```json
/// {"healthy": true,
///  "summary": {"errors": 0, "warnings": 1, "info": 0},
///  "checks": [{"name": "git", "status": "ok|warning|error|skipped"}, ...],
///  "fixes": [{"code", "path", "action", "destructive", "applied", "error"?}]}
/// ```
/// Diagnostics go to the envelope. Any error diagnostic marks the run failed
/// (`ok: false`, exit 1) while keeping this result.
pub fn run(
    ctx: &mut Context,
    fix: bool,
    check_keys: bool,
    offline: bool,
) -> Result<Value, MusterError> {
    // Governance waiting for admin co-signatures, or a signed state that failed
    // verification, is not accepted: doctor only reports, and never plans,
    // renders, decrypts or resolves secrets from it.
    // Governed files damaged or edited without a signature: put back the
    // newest version in the history that the fleet's signature covers.
    *RUN_BACKUPS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let mut signed_restore: Vec<Value> = Vec::new();
    let mut restored_signed = false;
    let mut asked_once = false;
    if fix && !ctx.dry_run && ctx.fleet_state_invalid && !ctx.governance_pending {
        // One question for the whole run: the restore and whatever repairs
        // the checks it unblocks then find.
        ctx.confirm(&format!(
            "restore muster.toml, fleet.state.json and vault files to the last version the \
             fleet's signature covers (cancelling an unfinished git operation first), then \
             repair what else doctor finds by overwriting or moving files? Current copies \
             are kept under {}",
            backups_root(ctx).display()
        ))
        .map_err(|e| match e.code() {
            "confirmation_required" => {
                e.with_diagnostic("confirmation_required", Some(DOCTOR_YES.to_string()))
            }
            _ => e,
        })?;
        asked_once = true;
        (signed_restore, restored_signed) = restore_signed(ctx)?;
    }
    if fix && (ctx.governance_pending || ctx.fleet_state_invalid) {
        return Err(MusterError::Security(
            "`muster doctor --fix` refused: the repo's signed fleet state is invalid or holds a \
             governance change that has not gathered enough admin signatures. Doctor only \
             reports until an admin completes it (`muster trust cosign`) or the repo is restored"
                .into(),
        ));
    }
    // What earlier steps (trust recovery) reported stays in the envelope,
    // except a failed verification the restore above resolved.
    let earlier: Vec<Diagnostic> = ctx
        .take_diagnostics()
        .into_iter()
        .filter(|d| !restored_signed || d.code != "fleet_state_invalid")
        .collect();
    let mut checkup = examine(ctx);
    let mut fixes: Vec<Value> = checkup
        .repairs
        .iter()
        .map(|r| r.to_json(false, None))
        .collect();

    if fix && !ctx.dry_run && !checkup.repairs.is_empty() {
        fixes.clear();
        let mut confirmed = asked_once;
        let mut failed: Vec<String> = Vec::new();
        for _ in 0..MAX_PASSES {
            checkup.repairs.retain(|r| !failed.contains(&r.action()));
            if checkup.repairs.is_empty() {
                break;
            }
            let destructive = checkup.repairs.iter().filter(|r| r.destructive()).count();
            if destructive > 0 && !confirmed {
                // Report what was found even if the confirmation is refused.
                for d in checkup.diagnostics() {
                    ctx.diag(d);
                }
                let asked = ctx.confirm(&format!(
                    "repair {destructive} problem(s) by overwriting or moving files, cancelling \
                     an unfinished git operation or re-applying managed configuration over \
                     manual edits? Previous versions are kept under {}",
                    backups_root(ctx).display()
                ));
                ctx.take_diagnostics();
                if let Err(e) = asked {
                    for d in earlier {
                        ctx.diag(d);
                    }
                    return Err(match e.code() {
                        "confirmation_required" => {
                            e.with_diagnostic("confirmation_required", Some(DOCTOR_YES.to_string()))
                        }
                        _ => e,
                    });
                }
                confirmed = true;
            }
            let (records, progressed) = repair(ctx, &mut checkup);
            for record in records {
                let action = record["action"].as_str().unwrap_or_default().to_string();
                if record.get("error").is_some() {
                    failed.push(action.clone());
                }
                fixes.retain(|f| f["action"] != record["action"]);
                fixes.push(record);
            }
            checkup = examine(ctx);
            if !progressed {
                break;
            }
        }
        for (at, record) in std::mem::take(&mut signed_restore).into_iter().enumerate() {
            fixes.insert(at, record);
        }
        // Repairs still on offer after the last pass were not reached.
        for r in &checkup.repairs {
            if !fixes.iter().any(|f| f["action"] == r.action()) {
                fixes.push(r.to_json(false, None));
            }
        }
    }
    for (at, record) in signed_restore.into_iter().enumerate() {
        fixes.insert(at, record);
    }
    for d in earlier {
        ctx.diag(d);
    }

    // Run the optional network check once, even when repairs re-examine local state.
    checkup.checks.push(api_keys::check(check_keys, offline));
    checkup
        .checks
        .push(if ctx.governance_pending || ctx.fleet_state_invalid {
            Check::skipped("provider_api_keys")
        } else {
            api_keys::check_declared(ctx, check_keys, offline)
        });
    let pre_errors = ctx
        .diagnostics()
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    let mut diagnostics = checkup.diagnostics();
    let count = |list: &[Diagnostic], s: Severity| list.iter().filter(|d| d.severity == s).count();
    let errors = count(&diagnostics, Severity::Error) + pre_errors;
    let warnings = count(&diagnostics, Severity::Warning);
    if fix && !ctx.dry_run {
        let applied_actions: Vec<String> = fixes
            .iter()
            .filter(|f| f["applied"] == true)
            .filter_map(|f| {
                let action = f["action"].as_str()?;
                let consequence = f["consequence"].as_str().unwrap_or("");
                if consequence.is_empty() {
                    Some(action.to_string())
                } else {
                    Some(format!("{action} ({consequence})"))
                }
            })
            .collect();
        if !applied_actions.is_empty() {
            diagnostics.push(
                Diagnostic::new(
                    Severity::Info,
                    "fixes_applied",
                    format!(
                        "applied {} repair(s): {}",
                        applied_actions.len(),
                        applied_actions.join("; ")
                    ),
                )
                .with_suggestion("run `muster doctor` to verify remaining checks"),
            );
        } else if errors > 0 || warnings > 0 {
            diagnostics.push(
                Diagnostic::new(
                    Severity::Info,
                    "no_automatic_fixes",
                    "doctor could not repair the remaining issues on its own",
                )
                .with_suggestion("run the `fix` command shown under each diagnostic above"),
            );
        }
    }
    let info = count(&diagnostics, Severity::Info);
    let status = if errors > 0 {
        "error"
    } else if warnings > 0 {
        "warning"
    } else {
        "ok"
    };
    let result = json!({
        "healthy": errors == 0,
        "status": status,
        "summary": {
            "errors": errors,
            "warnings": warnings,
            "info": info,
        },
        "checks": checkup
            .checks
            .iter()
            .map(|c| json!({ "name": c.name, "status": c.status() }))
            .collect::<Vec<_>>(),
        "fixes": fixes,
    });
    for d in diagnostics {
        ctx.diag(d);
    }
    if errors > 0 {
        ctx.mark_failed();
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Checkup
// ---------------------------------------------------------------------------

struct Check {
    name: &'static str,
    /// `None`: skipped (a prerequisite failed).
    diagnostics: Option<Vec<Diagnostic>>,
}

impl Check {
    fn new(name: &'static str, diagnostics: Vec<Diagnostic>) -> Self {
        Self {
            name,
            diagnostics: Some(diagnostics),
        }
    }

    fn skipped(name: &'static str) -> Self {
        Self {
            name,
            diagnostics: None,
        }
    }

    fn status(&self) -> &'static str {
        let Some(diags) = &self.diagnostics else {
            return "skipped";
        };
        if diags.iter().any(|d| d.severity == Severity::Error) {
            "error"
        } else if diags.iter().any(|d| d.severity == Severity::Warning) {
            "warning"
        } else {
            "ok"
        }
    }
}

/// One repair doctor can apply on its own.
enum Repair {
    Chmod {
        path: PathBuf,
        mode: u32,
    },
    /// Remove a stale `.git/index.lock` left by a killed git process.
    RemoveIndexLock {
        path: PathBuf,
    },
    /// Cancel an unfinished merge, rebase, cherry-pick or conflicted index.
    AbortGitOperation {
        pending: git::PendingOperation,
    },
    /// Put a detached HEAD back on the fleet branch.
    AttachHead,
    /// Create the missing git repository and commit the files in it.
    InitRepo,
    /// Move a damaged `.git` aside and fetch the history again from `url`.
    RebuildRepo {
        url: String,
    },
    /// Make `rel` (relative to the config dir) match `commit`.
    Restore {
        code: &'static str,
        rel: Vec<String>,
        commit: String,
    },
    /// Move broken files into the backup directory.
    SetAside {
        code: &'static str,
        paths: Vec<PathBuf>,
    },
    /// Install the agent CLI pinned in muster.lock.
    InstallAgent {
        code: &'static str,
        id: String,
    },
    /// Install an agent CLI nothing pins with its official npm package.
    NpmInstall {
        npm: PathBuf,
        package: &'static str,
    },
    /// Link an agent CLI installed outside PATH into Muster's bin directory.
    LinkAgent {
        from: PathBuf,
        to: PathBuf,
    },
    /// Change `[agents] enabled`: drop `remove` (an adapter this build
    /// cannot use, or an unknown id) and put `add` in its place.
    EditEnabled {
        code: &'static str,
        remove: String,
        add: Option<String>,
    },
    /// Re-encrypt a vault group without its revoked readers.
    Reencrypt {
        group: String,
        readers: Vec<String>,
    },
    /// Commit local changes, then pull and push (`muster sync` transport).
    SyncRepo,
    /// Finish an application that stopped half-way.
    RecoverApply,
    /// Apply the plan computed by the `adapters` check.
    Apply {
        drift: bool,
    },
}

impl Repair {
    fn destructive(&self) -> bool {
        match self {
            Self::AbortGitOperation { .. }
            | Self::RemoveIndexLock { .. }
            | Self::InstallAgent { .. }
            | Self::RebuildRepo { .. }
            | Self::Restore { .. }
            | Self::SetAside { .. }
            | Self::EditEnabled { .. }
            | Self::NpmInstall { .. } => true,
            Self::Apply { drift } => *drift,
            _ => false,
        }
    }

    /// Execution order inside a pass: git state first, then files, then
    /// installs, then commits and agent files.
    fn phase(&self) -> u8 {
        match self {
            Self::RemoveIndexLock { .. } | Self::InitRepo | Self::RebuildRepo { .. } => 0,
            Self::AbortGitOperation { .. } | Self::AttachHead => 1,
            Self::Restore { .. }
            | Self::SetAside { .. }
            | Self::EditEnabled { .. }
            | Self::Chmod { .. } => 2,
            Self::Reencrypt { .. }
            | Self::InstallAgent { .. }
            | Self::NpmInstall { .. }
            | Self::LinkAgent { .. } => 3,
            Self::RecoverApply => 4,
            Self::SyncRepo => 5,
            Self::Apply { .. } => 6,
        }
    }

    /// Repairs that must see the state left by every other repair: they wait
    /// for a pass in which nothing else changed.
    fn needs_settled_state(&self) -> bool {
        matches!(self, Self::SyncRepo | Self::Apply { .. })
    }

    fn code(&self) -> &'static str {
        match self {
            Self::Chmod { .. } => "insecure_permissions",
            Self::RemoveIndexLock { .. } => "git_index_locked",
            Self::AbortGitOperation { .. } => "git_operation_pending",
            Self::AttachHead => "repo_detached",
            Self::InitRepo | Self::RebuildRepo { .. } => "repo_invalid",
            Self::Restore { code, .. }
            | Self::SetAside { code, .. }
            | Self::InstallAgent { code, .. }
            | Self::EditEnabled { code, .. } => code,
            Self::LinkAgent { .. } | Self::NpmInstall { .. } => "missing_binary",
            Self::Reencrypt { .. } => "vault_revoked_reader",
            Self::SyncRepo => "repo_dirty",
            Self::RecoverApply => "apply_interrupted",
            Self::Apply { drift: true } => "drift",
            Self::Apply { drift: false } => "sync_pending",
        }
    }

    fn path(&self) -> Option<String> {
        match self {
            Self::Chmod { path, .. } | Self::RemoveIndexLock { path } => {
                Some(path.display().to_string())
            }
            Self::Restore { rel, .. } => Some(rel.join(", ")),
            Self::SetAside { paths, .. } => Some(
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Self::LinkAgent { to, .. } => Some(to.display().to_string()),
            _ => None,
        }
    }

    /// What doctor runs, as a command or a short description; also the key
    /// that identifies the repair across passes.
    fn action(&self) -> String {
        match self {
            Self::Chmod { path, mode } => format!("chmod {mode:04o} {}", path.display()),
            Self::RemoveIndexLock { path } => format!("rm {}", path.display()),
            Self::AbortGitOperation { pending } => match pending.operation {
                Some(op) => format!("cancel {op} in the config repo (git … --abort)"),
                None => "discard the unresolved conflicts in the config repo".into(),
            },
            Self::AttachHead => format!("git checkout {}", git::MAIN_BRANCH),
            Self::InitRepo => "git init the config repo and commit its files".into(),
            Self::RebuildRepo { url } => {
                format!("move the damaged .git aside and fetch the history again from {url}")
            }
            Self::Restore { rel, commit, .. } => format!(
                "restore {} from commit {}",
                rel.join(" and "),
                &commit[..commit.len().min(12)]
            ),
            Self::SetAside { paths, .. } => format!(
                "move {} to the doctor backups",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
            Self::InstallAgent { id, .. } => format!("muster agents install --agent {id}"),
            Self::LinkAgent { from, to } => {
                format!("ln -s {} {}", from.display(), to.display())
            }
            Self::NpmInstall { package, .. } => format!("npm install -g {package}"),
            Self::EditEnabled {
                remove, add: None, ..
            } => {
                format!("remove `{remove}` from [agents] enabled in muster.toml")
            }
            Self::EditEnabled {
                remove,
                add: Some(add),
                ..
            } => format!("replace `{remove}` with `{add}` in [agents] enabled in muster.toml"),
            Self::Reencrypt { group, .. } => {
                format!("re-encrypt vault group `{group}` without its revoked readers")
            }
            Self::SyncRepo => "commit local changes, pull and push (muster sync)".into(),
            Self::RecoverApply => "finish the interrupted application of agent files".into(),
            Self::Apply { .. } => "re-apply the managed configuration (muster sync)".into(),
        }
    }

    fn consequence(&self) -> &'static str {
        match self {
            Self::Chmod { .. } => {
                "restricts file access to the current OS user only (non-destructive)"
            }
            Self::RemoveIndexLock { .. } => {
                "git can write the index again; the lock was left by a process that is gone"
            }
            Self::AbortGitOperation { .. } => {
                "the repo goes back to its state before the operation; conflicted files are kept in the doctor backups (destructive)"
            }
            Self::AttachHead => "no commit is lost (non-destructive)",
            Self::InitRepo => "the config files are committed as they are (non-destructive)",
            Self::RebuildRepo { .. } => {
                "local files are kept as uncommitted changes on top of the remote; the old .git is kept in the doctor backups (destructive)"
            }
            Self::Restore { .. } => {
                "the last version that works comes back; the broken one is kept in the doctor backups (destructive)"
            }
            Self::SetAside { .. } => {
                "the broken files leave their place and are kept in the doctor backups (destructive)"
            }
            Self::InstallAgent { .. } => {
                "installs the pinned version after verifying its SHA-256 (non-destructive)"
            }
            Self::LinkAgent { .. } => "adds a link; the installed CLI is not touched",
            Self::NpmInstall { .. } => {
                "downloads and installs the agent's official npm package (asks first: it runs third-party code)"
            }
            Self::EditEnabled { .. } => {
                "only that entry of [agents] enabled changes; the rest of muster.toml is kept as it is (destructive)"
            }
            Self::Reencrypt { .. } => {
                "revoked machines can no longer decrypt the group's current file (non-destructive)"
            }
            Self::SyncRepo => "the config repo matches the remote again (non-destructive)",
            Self::RecoverApply => "finishes or rolls back the half-written files",
            Self::Apply { drift: true } => {
                "overwrites manual edits to managed keys in agent config files; unmanaged keys are preserved (destructive)"
            }
            Self::Apply { drift: false } => {
                "writes the configuration the agents are missing (non-destructive)"
            }
        }
    }

    fn to_json(&self, applied: bool, error: Option<String>) -> Value {
        let mut value = json!({
            "code": self.code(),
            "path": self.path(),
            "action": self.action(),
            "consequence": self.consequence(),
        });
        value["destructive"] = json!(self.destructive());
        value["applied"] = json!(applied);
        if let Some(error) = error {
            value["error"] = json!(error);
        }
        value
    }

    fn apply(&self, ctx: &mut Context, plan: &mut Option<Plan>) -> Result<(), MusterError> {
        let config = ctx.config_dir.clone();
        match self {
            Self::Chmod { path, mode } => chmod(path, *mode),
            Self::RemoveIndexLock { path } => {
                // Checked again: a git command may have taken a new lock
                // while the confirmation waited.
                if !lock_is_stale(path, &config) {
                    return Err(MusterError::Operational(format!(
                        "{} is held by a running git process again; left in place",
                        path.display()
                    )));
                }
                crate::platform::fs::remove_file(path).map_err(|e| io(path, e))
            }
            Self::AbortGitOperation { pending } => {
                let files: Vec<PathBuf> = pending.unmerged.iter().map(|p| config.join(p)).collect();
                backup(ctx, &files, false)?;
                backup_git_changes(ctx, &[])?;
                git::abort_operation(&config, pending)
            }
            Self::AttachHead => git::attach_head(&config),
            Self::InitRepo => {
                git::init_repo(&config)?;
                git::commit_if_configured(
                    &config,
                    "chore(muster): doctor re-created the config repo",
                )
                .map(|_| ())
            }
            Self::RebuildRepo { url } => {
                let aside = backup_dir(ctx)?.join("git");
                git::rebuild(&config, url, &aside)
            }
            Self::Restore { rel, commit, .. } => {
                let files: Vec<PathBuf> = rel.iter().map(|r| config.join(r)).collect();
                backup(ctx, &files, false)?;
                let rel: Vec<&str> = rel.iter().map(String::as_str).collect();
                backup_git_changes(ctx, &rel)?;
                git::restore_paths(&config, commit, &rel)
            }
            Self::SetAside { paths, .. } => backup(ctx, paths, true),
            Self::InstallAgent { id, .. } => {
                let lock = crate::installer::Lock::load(&config)?;
                let pin = lock.agents.get(id).ok_or_else(|| {
                    MusterError::Operational(format!("`{id}` is not pinned in muster.lock"))
                })?;
                let bin_dir = crate::installer::bin_dir()?;
                backup(
                    ctx,
                    &[bin_dir.join(crate::installer::default_bin(id, pin))],
                    false,
                )?;
                crate::installer::install(id, pin, &bin_dir, false).map(|_| ())
            }
            Self::NpmInstall { npm, package } => {
                let out = std::process::Command::new(npm)
                    .args(["install", "-g", package])
                    .output()
                    .map_err(|e| io(npm, e))?;
                if out.status.success() {
                    Ok(())
                } else {
                    Err(MusterError::Unavailable(format!(
                        "npm install -g {package} failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )))
                }
            }
            Self::LinkAgent { from, to } => {
                if let Some(dir) = to.parent() {
                    crate::platform::fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
                }
                symlink(from, to)
            }
            Self::EditEnabled { remove, add, .. } => edit_enabled(&config, remove, add.as_deref()),
            Self::Reencrypt { group, readers } => {
                let identity = Identity::load(&ctx.state_dir)?;
                let revoked = Manifest::load(&config)?.revoked_recipients;
                Vault::open(&config)?
                    .with_revoked(revoked)
                    .reencrypt(group, readers, &identity)
            }
            Self::SyncRepo => {
                git::commit_if_configured(
                    &config,
                    "chore(muster): doctor committed local changes",
                )?;
                let cloud = crate::cloud_client::CloudLink::load(&ctx.state_dir)?.is_some();
                if git::has_remote(&config) && !cloud {
                    crate::commands::sync::transport(
                        ctx,
                        &crate::registry::Params::default(),
                        false,
                    )?;
                }
                Ok(())
            }
            Self::RecoverApply => engine::recover(ctx),
            Self::Apply { .. } => match plan.take() {
                Some(plan) => engine::apply(ctx, plan.without_agent_installs()).map(|_| ()),
                None => Err(MusterError::Operational("no plan to apply".into())),
            },
        }
    }
}

struct Checkup {
    checks: Vec<Check>,
    repairs: Vec<Repair>,
    plan: Option<Plan>,
}

impl Checkup {
    fn diagnostics(&self) -> Vec<Diagnostic> {
        self.checks
            .iter()
            .filter_map(|c| c.diagnostics.as_ref())
            .flatten()
            .cloned()
            .collect()
    }
}

fn examine(ctx: &mut Context) -> Checkup {
    let held = ctx.governance_pending || ctx.fleet_state_invalid;
    let mut repairs = Vec::new();
    let git_ok = git::version().is_some();
    let initialized = crate::platform::is_file(&ctx.config_dir.join(manifest::FILE_NAME));
    let (config, manifest) = check_config(ctx, initialized, git_ok, &mut repairs);

    let mut checks = vec![
        check_git(git_ok),
        config,
        check_permissions(ctx, &mut repairs),
    ];
    checks.push(match &manifest {
        Some(m) => check_agents(ctx, m, &mut repairs),
        None => Check::skipped("agents"),
    });
    let repo_exists = initialized || git::is_repo(&ctx.config_dir);
    checks.push(if git_ok && repo_exists {
        check_repo(ctx, manifest.is_some(), &mut repairs)
    } else {
        Check::skipped("repo")
    });
    checks.push(if initialized {
        check_vault(ctx, manifest.as_ref(), &mut repairs)
    } else {
        Check::skipped("vault")
    });
    let mut plan = None;
    checks.push(match &manifest {
        _ if held => Check::skipped("adapters"),
        Some(_) if engine::interrupted(&ctx.state_dir) => {
            repairs.push(Repair::RecoverApply);
            Check::new(
                "adapters",
                vec![Diagnostic::error(
                    "apply_interrupted",
                    "a previous application of agent files stopped half-way",
                )
                .with_path(ctx.state_dir.join("generations").display().to_string())],
            )
        }
        Some(_) => {
            let (check, planned) = check_adapters(ctx, &mut repairs);
            plan = planned;
            check
        }
        None => Check::skipped("adapters"),
    });
    // The plan already asked for most references: do not ask again.
    let none = engine::Asked::new();
    let asked = plan.as_ref().map_or(&none, Plan::asked);
    checks.push(match &manifest {
        _ if held => Check::skipped("keys"),
        Some(m) => check_keys(ctx, m, asked),
        None => Check::skipped("keys"),
    });
    checks.push(match &manifest {
        _ if held => Check::skipped("providers"),
        Some(m) => check_ai_providers(ctx, m, asked),
        None => Check::skipped("providers"),
    });
    // Commits and agent files wait until the config they would publish or
    // render is valid: never commit a broken muster.toml or vault file.
    let broken = checks.iter().any(|c| {
        matches!(c.name, "config" | "vault")
            && c.diagnostics
                .iter()
                .flatten()
                .any(|d| d.severity == Severity::Error)
    });
    if broken {
        repairs.retain(|r| !r.needs_settled_state());
    }
    Checkup {
        checks,
        repairs,
        plan,
    }
}

/// Apply one pass of repairs (destructive ones were confirmed by the caller).
/// Returns the fix records and whether anything changed.
fn repair(ctx: &mut Context, checkup: &mut Checkup) -> (Vec<Value>, bool) {
    let mut repairs = std::mem::take(&mut checkup.repairs);
    repairs.sort_by_key(Repair::phase);
    let mut plan = checkup.plan.take();
    let mut fixes = Vec::new();
    let mut changed = false;
    for repair in &repairs {
        if repair.needs_settled_state() && changed {
            continue;
        }
        let outcome = repair.apply(ctx, &mut plan);
        // Whatever the repair reported is re-examined in the next pass.
        ctx.take_diagnostics();
        fixes.push(match outcome {
            Ok(()) => {
                changed = true;
                repair.to_json(true, None)
            }
            Err(e) => repair.to_json(false, Some(e.to_string())),
        });
    }
    (fixes, changed)
}

fn io(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

fn backups_root(ctx: &Context) -> PathBuf {
    ctx.state_dir.join("doctor-backups")
}

/// This run's backup directory, created on first use (0700, like the state dir).
/// The backup folder of the current `run`, created on first use.
static RUN_BACKUPS: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn backup_dir(ctx: &Context) -> Result<PathBuf, MusterError> {
    let mut current = RUN_BACKUPS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = current
        .as_ref()
        .filter(|d| d.starts_with(backups_root(ctx)) && crate::platform::is_dir(&d))
    {
        return Ok(dir.clone());
    }
    let dir = new_backup_dir(ctx)?;
    *current = Some(dir.clone());
    Ok(dir)
}

fn new_backup_dir(ctx: &Context) -> Result<PathBuf, MusterError> {
    let now = time::OffsetDateTime::now_utc();
    let stamp = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    crate::lock::create_private_dir(&backups_root(ctx))?;
    // Unique per run, even for two runs in the same second.
    let mut dir = backups_root(ctx).join(&stamp);
    let mut n = 1;
    while crate::platform::exists(&dir) {
        n += 1;
        dir = backups_root(ctx).join(format!("{stamp}-{n}"));
    }
    crate::lock::create_private_dir(&dir)?;
    Ok(dir)
}

/// Copy (or move, with `take`) each existing file into the backup directory,
/// keeping its path relative to the config dir, the home dir or `/`.
fn backup(ctx: &Context, files: &[PathBuf], take: bool) -> Result<(), MusterError> {
    backup_to(ctx, files, take, "config")
}

/// [`backup`] with config repo files under `root` instead of `config`.
fn backup_to(ctx: &Context, files: &[PathBuf], take: bool, root: &str) -> Result<(), MusterError> {
    let existing: Vec<&PathBuf> = files
        .iter()
        .filter(|f| crate::platform::symlink_metadata(f).is_ok())
        .collect();
    if existing.is_empty() {
        return Ok(());
    }
    let dir = backup_dir(ctx)?;
    let home = crate::platform::env::var_os("HOME").map(PathBuf::from);
    for file in existing {
        let rel = file
            .strip_prefix(&ctx.config_dir)
            .map(|r| Path::new(root).join(r))
            .or_else(|_| match &home {
                Some(home) => file.strip_prefix(home).map(|r| Path::new("home").join(r)),
                None => Err(file.strip_prefix("/").unwrap_err()),
            })
            .unwrap_or_else(|_| file.strip_prefix("/").unwrap_or(file).to_path_buf());
        let target = dir.join(rel);
        if let Some(parent) = target.parent() {
            crate::platform::fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
        }
        // The first copy taken in a run is the user's: keep it.
        if crate::platform::symlink_metadata(&target).is_ok() && !take {
            continue;
        }
        if crate::platform::symlink_metadata(&file).is_ok_and(|m| m.file_type().is_symlink())
            && !take
        {
            let link = crate::platform::fs::read_link(file).map_err(|e| io(file, e))?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link, &target).map_err(|e| io(&target, e))?;
            #[cfg(not(unix))]
            crate::platform::fs::write(&target, link.to_string_lossy().as_bytes())
                .map_err(|e| io(&target, e))?;
            continue;
        }
        if take {
            if crate::platform::fs::rename(file, &target).is_err() {
                crate::platform::fs::copy(file, &target).map_err(|e| io(file, e))?;
                crate::platform::fs::remove_file(file).map_err(|e| io(file, e))?;
            }
        } else {
            crate::platform::fs::copy(file, &target).map_err(|e| io(file, e))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> Result<(), MusterError> {
    use std::os::unix::fs::PermissionsExt;
    crate::platform::fs::set_permissions(path, crate::platform::fs::Permissions::from_mode(mode))
        .map_err(|e| io(path, e))
}

#[cfg(not(unix))]
fn chmod(_: &Path, _: u32) -> Result<(), MusterError> {
    Ok(())
}

#[cfg(unix)]
fn symlink(from: &Path, to: &Path) -> Result<(), MusterError> {
    std::os::unix::fs::symlink(from, to).map_err(|e| io(to, e))
}

#[cfg(not(unix))]
fn symlink(from: &Path, to: &Path) -> Result<(), MusterError> {
    crate::platform::fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| io(to, e))
}

/// Replace `id` in `[agents] enabled` with `add` (or drop it), keeping the
/// rest of muster.toml (comments and order) as it is.
fn edit_enabled(config_dir: &Path, id: &str, add: Option<&str>) -> Result<(), MusterError> {
    let path = config_dir.join(manifest::FILE_NAME);
    let text = crate::platform::fs::read_to_string(&path).map_err(|e| io(&path, e))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| MusterError::InvalidConfig {
        message: format!("{e}"),
        path: Some(path.display().to_string()),
    })?;
    let enabled = doc
        .get_mut("agents")
        .and_then(|a| a.get_mut("enabled"))
        .and_then(|e| e.as_array_mut())
        .ok_or_else(|| {
            MusterError::Operational(format!("`{id}` is not listed in [agents] enabled"))
        })?;
    let at = enabled.iter().position(|v| v.as_str() == Some(id));
    enabled.retain(|v| v.as_str() != Some(id));
    if let Some(add) = add.filter(|a| !enabled.iter().any(|v| v.as_str() == Some(*a))) {
        enabled.insert(at.unwrap_or(enabled.len()).min(enabled.len()), add);
    }
    manifest::write_atomic(&path, doc.to_string().as_bytes()).map_err(|e| io(&path, e))
}

/// What the fleet's signed state covers in the config repo.
const SIGNED_PATHS: &[&str] = &[manifest::FILE_NAME, crate::fleet_state::STATE_FILE, "vault"];

/// Restore the governed files from the newest commit (HEAD first, then the
/// last 30 commits touching them) whose versions pass the fleet's signature
/// verification against this machine's pin. A git operation left half-way
/// (a conflict in muster.toml) is cancelled first. Every file that may be
/// overwritten, and every staged version, is backed up before anything
/// changes; each attempt that does not verify is undone, index included.
/// Returns the fix records and whether a version verified.
fn restore_signed(ctx: &mut Context) -> Result<(Vec<Value>, bool), MusterError> {
    let config = ctx.config_dir.clone();
    let mut records = Vec::new();
    // Only this machine's pin says which signer is genuine: without one
    // (first use) nothing in the history can be trusted on its own.
    if !git::is_repo(&config)
        || !git::opens(&config)
        || crate::fleet_state::TrustAnchor::load(&ctx.state_dir)?.is_none()
    {
        return Ok((records, false));
    }
    // Back up everything first: if that fails, nothing has been touched.
    let pending = git::pending_operation(&config)?;
    let present: Vec<PathBuf> = git::listed(&config, SIGNED_PATHS)
        .iter()
        .map(|r| config.join(r))
        .collect();
    backup(ctx, &present, false)?;
    backup_git_changes(ctx, if pending.is_some() { &[] } else { SIGNED_PATHS })?;
    let earlier = ctx.take_diagnostics();
    let verifies = |ctx: &mut Context| {
        let ok = Manifest::load(&config).is_ok_and(|m| {
            matches!(
                crate::trust::verify(ctx, &m, false),
                Ok(Verification::Verified {
                    first_use: false,
                    ..
                })
            ) && !ctx.governance_pending
        });
        ctx.take_diagnostics();
        ok
    };
    if let Some(pending) = pending {
        git::abort_operation(&config, &pending)?;
        // Cancelling can bring back edits git had set aside (`--autostash`).
        let after: Vec<PathBuf> = git::listed(&config, SIGNED_PATHS)
            .iter()
            .map(|r| config.join(r))
            .collect();
        backup_to(ctx, &after, false, "config-after-abort")?;
        let repair = Repair::AbortGitOperation { pending };
        records.push(repair.to_json(true, None));
        // Cancelling may already have put a signed version back.
        if verifies(ctx) {
            ctx.fleet_state_invalid = false;
            for d in earlier {
                ctx.diag(d);
            }
            return Ok((records, true));
        }
    }
    let mut candidates: Vec<String> = git::head_commit_opt(&config).into_iter().collect();
    for commit in git::commits_touching_any(&config, SIGNED_PATHS, 30) {
        if !candidates.contains(&commit) {
            candidates.push(commit);
        }
    }
    // Taken after every git command that may refresh the index.
    let index = git::index_file(&config);
    let saved_index = index
        .as_ref()
        .and_then(|i| crate::platform::fs::read(i).ok());
    let mut restored = false;
    // Files the signature does not know (a half-written vault group) are
    // set aside in every attempt.
    let strays = git::untracked(&config, SIGNED_PATHS);
    for commit in candidates {
        let tracked = git::differing_paths(&config, &commit, SIGNED_PATHS);
        if tracked.is_empty() && strays.is_empty() {
            continue;
        }
        let rel: Vec<String> = tracked.iter().chain(&strays).cloned().collect();
        let saved: Vec<(PathBuf, Option<Vec<u8>>)> = rel
            .iter()
            .map(|r| {
                (
                    config.join(r),
                    crate::platform::fs::read(config.join(r)).ok(),
                )
            })
            .collect();
        let tracked_refs: Vec<&str> = tracked.iter().map(String::as_str).collect();
        let undo = || {
            if let (Some(index), Some(bytes)) = (&index, &saved_index) {
                let _ = crate::platform::fs::write(index, bytes);
            }
            undo(&saved);
        };
        for stray in &strays {
            let _ = crate::platform::fs::remove_file(config.join(stray));
        }
        if git::restore_paths(&config, &commit, &tracked_refs).is_err() {
            undo();
            continue;
        }
        // A pinned, fully signed state only: never a legacy (unsigned) or a
        // first-use verdict.
        if verifies(ctx) {
            ctx.fleet_state_invalid = false;
            restored = true;
            records.push(json!({
                "code": "fleet_state_invalid",
                "path": rel.join(", "),
                "action": format!(
                    "restore {} from commit {} (the last version the fleet's signature covers)",
                    rel.join(", "),
                    &commit[..commit.len().min(12)]
                ),
                "consequence": "governed files match the signed fleet state again; the damaged copies are kept in the doctor backups (destructive)",
                "destructive": true,
                "applied": true,
            }));
            break;
        }
        undo();
    }
    for d in earlier {
        ctx.diag(d);
    }
    Ok((records, restored))
}

/// A lock older than 30 seconds with no git process running in the repo.
fn lock_is_stale(lock: &Path, config: &Path) -> bool {
    crate::platform::fs::metadata(lock)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > std::time::Duration::from_secs(30))
        && !git_running_in(config)
}

/// Whether a git process is running with its working directory in `dir`
/// (`git -C` changes into it). Read from /proc; where there is none the age
/// of the lock and the confirmation decide.
fn git_running_in(dir: &Path) -> bool {
    let Ok(dir) = crate::platform::canonicalize(&dir) else {
        return false;
    };
    let Ok(procs) = crate::platform::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|entry| {
        let proc = entry.path();
        crate::platform::fs::read_to_string(proc.join("comm"))
            .is_ok_and(|comm| comm.starts_with("git"))
            && crate::platform::fs::read_link(proc.join("cwd"))
                .is_ok_and(|cwd| cwd.starts_with(&dir))
    })
}

/// Put `saved` files back after a restore attempt that did not verify.
fn undo(saved: &[(PathBuf, Option<Vec<u8>>)]) {
    for (path, bytes) in saved {
        match bytes {
            Some(bytes) => {
                if let Some(parent) = path.parent() {
                    let _ = crate::platform::fs::create_dir_all(parent);
                }
                let _ = crate::platform::fs::write(path, bytes);
            }
            None => {
                let _ = crate::platform::fs::remove_file(path);
            }
        }
    }
}

/// Back up what a git reset would lose under `paths` (all when empty): the
/// working copy of every changed file and, where the index holds another
/// version (a staged conflict resolution), that version under `staged/`.
fn backup_git_changes(ctx: &Context, paths: &[&str]) -> Result<(), MusterError> {
    let config = &ctx.config_dir;
    let changed = git::changed_paths(config, paths);
    let files: Vec<PathBuf> = changed.iter().map(|r| config.join(r)).collect();
    backup(ctx, &files, false)?;
    for rel in &changed {
        if let Some(bytes) = git::staged_only(config, rel) {
            let target = backup_dir(ctx)?.join("staged").join(rel);
            if let Some(parent) = target.parent() {
                crate::platform::fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
            }
            write_new(&target, &bytes)?;
        }
    }
    Ok(())
}

/// Write a backup file that must not exist yet: an earlier copy is kept and
/// a link already in its place is never followed.
fn write_new(target: &Path, bytes: &[u8]) -> Result<(), MusterError> {
    use std::io::Write;
    match crate::platform::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
    {
        Ok(mut file) => file.write_all(bytes).map_err(|e| io(target, e)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io(target, e)),
    }
}

/// The newest commit (among the last 50 touching `rel`) whose copy of `rel`
/// passes `valid` and differs from what is on disk now.
fn last_good(config_dir: &Path, rel: &str, valid: impl Fn(&str) -> bool) -> Option<String> {
    let current = crate::platform::fs::read_to_string(config_dir.join(rel)).ok();
    git::commits_touching(config_dir, rel, 50)
        .into_iter()
        .find(|commit| {
            git::file_at(config_dir, commit, rel)
                .is_some_and(|text| valid(&text) && Some(&text) != current.as_ref())
        })
}

/// Whether `rel` is tracked by git in the config repo.
fn tracked(config_dir: &Path, rel: &str) -> bool {
    git::head_commit_opt(config_dir)
        .is_some_and(|head| git::file_at(config_dir, &head, rel).is_some())
}

/// The official install command for an agent CLI, when there is one.
fn install_command(id: &str) -> Option<&'static str> {
    Some(match id {
        "claude" => "curl -fsSL https://claude.ai/install.sh | bash",
        "codex" => "npm install -g @openai/codex",
        "opencode" => "curl -fsSL https://opencode.ai/install | bash",
        "copilot" => "npm install -g @github/copilot",
        "cursor" => "curl https://cursor.com/install -fsS | bash",
        "pi" => "npm install -g @mariozechner/pi-coding-agent",
        _ => return None,
    })
}

/// The official npm package of an agent CLI, when it ships one.
fn npm_package(id: &str) -> Option<&'static str> {
    Some(match id {
        "claude" => "@anthropic-ai/claude-code",
        "codex" => "@openai/codex",
        "opencode" => "opencode-ai",
        "copilot" => "@github/copilot",
        "pi" => "@mariozechner/pi-coding-agent",
        _ => return None,
    })
}

/// Where agent CLIs are often installed without being on PATH.
fn off_path_candidates(binary: &str) -> Vec<PathBuf> {
    let Some(home) = crate::platform::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    [
        ".npm-global/bin",
        ".bun/bin",
        ".cargo/bin",
        ".claude/local",
        ".opencode/bin",
        ".volta/bin",
        ".deno/bin",
        ".local/share/mise/shims",
        ".local/share/pnpm",
        "bin",
    ]
    .iter()
    .map(|dir| home.join(dir).join(binary))
    .chain(
        ["/opt/homebrew/bin", "/usr/local/bin"]
            .iter()
            .map(|dir| Path::new(dir).join(binary)),
    )
    .collect()
}

// ---------------------------------------------------------------------------
// git, config
// ---------------------------------------------------------------------------

fn check_git(ok: bool) -> Check {
    let mut diags = Vec::new();
    if !ok {
        let mut diag = Diagnostic::error("git_missing", "git is not installed or not on PATH")
            .with_suggestion("install git (Muster's only external dependency) and put it on PATH");
        if let Some(command) = git_install_command() {
            diag = diag.with_fix(command);
        }
        diags.push(diag);
    }
    Check::new("git", diags)
}

/// The command that installs git with this machine's package manager.
pub(crate) fn git_install_command() -> Option<&'static str> {
    [
        ("brew", "brew install git"),
        ("pacman", "sudo pacman -S git"),
        ("apt-get", "sudo apt-get install git"),
        ("dnf", "sudo dnf install git"),
        ("zypper", "sudo zypper install git"),
        ("apk", "sudo apk add git"),
        ("winget", "winget install --id Git.Git -e"),
    ]
    .into_iter()
    .find(|(manager, _)| {
        machine::find_executable(manager).is_some()
            || ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin", "/sbin"]
                .iter()
                .any(|dir| crate::platform::is_file(&Path::new(dir).join(manager)))
    })
    .map(|(_, command)| command)
    .or(cfg!(target_os = "macos").then_some("xcode-select --install"))
}

fn check_config(
    ctx: &Context,
    initialized: bool,
    git_ok: bool,
    repairs: &mut Vec<Repair>,
) -> (Check, Option<Manifest>) {
    let path = ctx.config_dir.join(manifest::FILE_NAME);
    let rel = manifest::FILE_NAME;
    let valid = |text: &str| Manifest::parse(text, rel).is_ok();
    if !initialized {
        // The file was deleted from a repo that still has it.
        if let Some(commit) = (git_ok && git::is_repo(&ctx.config_dir))
            .then(|| last_good(&ctx.config_dir, rel, valid))
            .flatten()
        {
            repairs.push(Repair::Restore {
                code: "config_deleted",
                rel: vec![rel.into()],
                commit,
            });
            let diag = Diagnostic::error(
                "config_deleted",
                format!("{} is missing from the config repo", path.display()),
            )
            .with_path(path.display().to_string());
            return (Check::new("config", vec![diag]), None);
        }
        let diag = Diagnostic::error(
            "not_initialized",
            format!("no Muster configuration at {}", path.display()),
        )
        .with_path(path.display().to_string())
        .with_suggestion(
            "run `muster init` (new fleet) or `muster join <url>` (join an existing fleet)",
        );
        return (Check::new("config", vec![diag]), None);
    }
    match Manifest::load(&ctx.config_dir) {
        Ok(manifest) => {
            let diagnostics = (!manifest.registers_builtin_mcp())
                .then(|| {
                    Diagnostic::new(
                        Severity::Info,
                        "mcp_builtin_not_registered",
                        "Muster's built-in MCP server is disabled",
                    )
                    .with_suggestion("muster mcp-server builtin --on")
                })
                .into_iter()
                .collect();
            (Check::new("config", diagnostics), Some(manifest))
        }
        Err(e) => {
            let mut diag = Diagnostic::error("config_invalid", e.to_string())
                .with_path(path.display().to_string())
                .with_suggestion(format!(
                    "fix {} (`muster schema` prints the JSON Schema) or restore it with git",
                    path.display()
                ));
            match git_ok
                .then(|| last_good(&ctx.config_dir, rel, valid))
                .flatten()
            {
                Some(commit) => repairs.push(Repair::Restore {
                    code: "config_invalid",
                    rel: vec![rel.into()],
                    commit,
                }),
                None => {
                    diag = diag
                        .with_cause(
                            "muster.toml does not parse and no earlier version in the config repo does either",
                        )
                        .with_fix(format!("$EDITOR {}", path.display()))
                }
            }
            (Check::new("config", vec![diag]), None)
        }
    }
}

// ---------------------------------------------------------------------------
// permissions
// ---------------------------------------------------------------------------

fn check_permissions(ctx: &Context, repairs: &mut Vec<Repair>) -> Check {
    let mut diags = Vec::new();
    let identity = ctx.state_dir.join("identity.txt");
    if crate::platform::is_dir(&ctx.state_dir) {
        expect_mode(&ctx.state_dir, 0o700, &mut diags, repairs);
    }
    if crate::platform::is_file(&identity) {
        expect_mode(&identity, 0o600, &mut diags, repairs);
    } else {
        diags.push(
            Diagnostic::error("identity_missing", "this machine has no identity")
                .with_path(identity.display().to_string())
                .with_suggestion(
                    "run `muster init` (new fleet) or `muster join <url>` (join an existing fleet)",
                ),
        );
    }
    let leases = ctx.state_dir.join(crate::secret_leases::FILE);
    if crate::platform::is_file(&leases) {
        expect_mode(&leases, 0o600, &mut diags, repairs);
    }
    let recovery_key = ctx.state_dir.join(crate::commands::init::RECOVERY_KEY_FILE);
    if let Ok(meta) = crate::platform::symlink_metadata(&recovery_key) {
        if meta.file_type().is_file() {
            expect_mode(&recovery_key, 0o600, &mut diags, repairs);
        }
        diags.push(
            Diagnostic::new(
                Severity::Warning,
                "recovery_key_on_disk",
                format!(
                    "recovery key is still on disk at {}",
                    recovery_key.display()
                ),
            )
            .with_path(recovery_key.display().to_string())
            .with_suggestion(crate::commands::init::RECOVERY_KEY_MOVE_SUGGESTION)
            .with_fix(format!(
                "cat {path} && echo 'Save the key above offline, then press Enter to delete the file (Ctrl-C keeps it)' && read -r _ && {erase} {path}",
                path = recovery_key.display(),
                erase = if cfg!(target_os = "macos") { "rm -P" } else { "shred -u" },
            )),
        );
    }
    // Opening the store creates `state_dir`; a machine without one has no
    // requests to report.
    let store = crate::platform::is_dir(&ctx.state_dir)
        .then(|| crate::secret_leases::Store::open(&ctx.state_dir));
    match store {
        Some(Ok(store)) if !store.data.requests.is_empty() => diags.push(
            Diagnostic::new(
                Severity::Info,
                "secret_requests_pending",
                format!(
                    "{} secret requests await approval",
                    store.data.requests.len()
                ),
            )
            .with_suggestion("muster secret requests"),
        ),
        Some(Err(err)) => {
            let file = ctx.state_dir.join(crate::secret_leases::FILE);
            if crate::platform::is_file(&file) {
                diags.push(
                    Diagnostic::error(
                        "secret_leases_corrupt",
                        format!("{} cannot be read: {err}", file.display()),
                    )
                    .with_path(file.display().to_string()),
                );
                repairs.push(Repair::SetAside {
                    code: "secret_leases_corrupt",
                    paths: vec![file],
                });
            } else {
                diags.push(err.to_diagnostic());
            }
        }
        _ => {}
    }
    // Agent files holding resolved secrets (from the last generation).
    for path in engine::private_files(&ctx.state_dir).unwrap_or_default() {
        if crate::platform::is_file(&path) {
            expect_mode(&path, 0o600, &mut diags, repairs);
        }
    }
    Check::new("permissions", diags)
}

/// Flags `path` when group or others have any access (`mode` is the target).
#[cfg(unix)]
fn expect_mode(path: &Path, mode: u32, diags: &mut Vec<Diagnostic>, repairs: &mut Vec<Repair>) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = crate::platform::fs::metadata(path) else {
        return;
    };
    let actual = meta.permissions().mode() & 0o777;
    if actual & 0o077 == 0 {
        return;
    }
    diags.push(
        Diagnostic::error(
            "insecure_permissions",
            format!(
                "{} is {actual:04o}; it must not be accessible to other users ({mode:04o})",
                path.display()
            ),
        )
        .with_path(path.display().to_string())
        .with_suggestion(format!(
            "chmod {mode:04o} {} (or run `muster doctor --fix`)",
            path.display()
        )),
    );
    repairs.push(Repair::Chmod {
        path: path.to_path_buf(),
        mode,
    });
}

#[cfg(not(unix))]
fn expect_mode(_: &Path, _: u32, _: &mut Vec<Diagnostic>, _: &mut Vec<Repair>) {}

// ---------------------------------------------------------------------------
// agents
// ---------------------------------------------------------------------------

fn check_agents(ctx: &Context, manifest: &Manifest, repairs: &mut Vec<Repair>) -> Check {
    let merged = crate::engine::layer::global_merge(&ctx.config_dir, &ctx.state_dir, manifest);
    let declared: Vec<String> = merged
        .agents
        .enabled
        .or_else(|| manifest.agents.as_ref().and_then(|a| a.enabled.clone()))
        .unwrap_or_else(|| {
            adapters::default_enabled()
                .into_iter()
                .map(String::from)
                .collect()
        });
    let own_enabled: Vec<String> = manifest
        .agents
        .as_ref()
        .and_then(|a| a.enabled.clone())
        .unwrap_or_default();
    let lock_path = ctx.config_dir.join(crate::installer::LOCK_FILE);
    let mut diags = Vec::new();
    let pins = match crate::installer::Lock::load_or_default(&ctx.config_dir) {
        Ok(lock) => Some(lock),
        Err(error) => {
            let mut diag = Diagnostic::error("invalid_agent_lock", error.to_string())
                .with_path(lock_path.display().to_string());
            let rel = crate::installer::LOCK_FILE;
            let valid = |text: &str| crate::installer::Lock::parse(text, &lock_path).is_ok();
            match last_good(&ctx.config_dir, rel, valid) {
                Some(commit) => repairs.push(Repair::Restore {
                    code: "invalid_agent_lock",
                    rel: vec![rel.into()],
                    commit,
                }),
                None if !tracked(&ctx.config_dir, rel) => repairs.push(Repair::SetAside {
                    code: "invalid_agent_lock",
                    paths: vec![lock_path.clone()],
                }),
                None => {
                    diag = diag
                        .with_cause(
                            "muster.lock does not parse and no earlier version in the config repo does either",
                        )
                        .with_fix(format!("$EDITOR {}", lock_path.display()))
                }
            }
            diags.push(diag);
            None
        }
    };
    // Without a muster.lock nothing is pinned yet, which is normal for a new
    // fleet: say so as info. Once the file exists, an enabled agent missing
    // from it is a gap worth a warning.
    let unpinned_severity = if crate::platform::exists(&lock_path) {
        Severity::Warning
    } else {
        Severity::Info
    };
    // An id no adapter has (usually a typo) blocks every agent: the closest
    // known id replaces it, or it is dropped.
    for id in own_enabled.iter().filter(|id| adapters::find(id).is_none()) {
        let closest = adapters::resolve_agent_id(id)
            .or_else(|| {
                adapters::ADAPTERS
                    .iter()
                    .map(|a| (strsim::levenshtein(id, a.id), a.id))
                    .filter(|(distance, _)| *distance <= 2)
                    .min()
                    .map(|(_, known)| known)
            })
            .map(str::to_string);
        let what = match &closest {
            Some(known) => format!("; did you mean `{known}`?"),
            None => String::new(),
        };
        diags.push(
            Diagnostic::error(
                "agent_unknown",
                format!("[agents] enabled lists `{id}`, which is not an agent Muster knows{what}"),
            )
            .with_path(
                ctx.config_dir
                    .join(manifest::FILE_NAME)
                    .display()
                    .to_string(),
            ),
        );
        repairs.push(Repair::EditEnabled {
            code: "agent_unknown",
            remove: id.clone(),
            add: closest,
        });
    }
    let bin_dir = crate::installer::bin_dir().ok();
    for id in &declared {
        let pin = pins.as_ref().and_then(|lock| lock.agents.get(id));
        if pins.is_some() && pin.is_none() {
            diags.push(
                Diagnostic::new(
                    unpinned_severity,
                    "agent_unpinned",
                    format!("agent `{id}` is configured but has no pin in muster.lock"),
                )
                .with_path(id.clone())
                .with_suggestion("pin the agent version in muster.lock")
                .with_fix(format!("$EDITOR {}", lock_path.display())),
            );
        }
        // Unknown ids are reported by the `adapters` check (invalid config).
        let Some(adapter) = adapters::find(id) else {
            continue;
        };
        let reinstall = |code: &'static str| Repair::InstallAgent {
            code,
            id: id.clone(),
        };
        if !adapter.available() {
            let mut diag = Diagnostic::new(
                Severity::Warning,
                "adapter_unavailable",
                format!(
                    "the {} adapter is experimental and not available yet",
                    adapter.name
                ),
            )
            .with_path(id.clone())
            .with_suggestion(format!(
                "remove `{id}` from [agents] enabled in muster.toml"
            ));
            if own_enabled.contains(id) {
                repairs.push(Repair::EditEnabled {
                    code: "adapter_unavailable",
                    remove: id.clone(),
                    add: None,
                });
            } else {
                diag = diag.with_fix(format!(
                    "$EDITOR {}",
                    ctx.config_dir.join(manifest::FILE_NAME).display()
                ));
            }
            diags.push(diag);
            continue;
        }
        let binary = pin
            .map(|pin| crate::installer::default_bin(id, pin))
            .unwrap_or(adapter.binary);
        let min_version = adapter.min_version();
        let local = bin_dir.as_ref().map(|dir| dir.join(binary));
        let executable = local
            .clone()
            .filter(|path| crate::platform::is_file(&path))
            .or_else(|| machine::find_executable(binary));
        // The official installer, or editing muster.toml when there is none.
        let manual = install_command(id).map(str::to_string).unwrap_or_else(|| {
            format!(
                "$EDITOR {}",
                ctx.config_dir.join(manifest::FILE_NAME).display()
            )
        });
        let Some(exe) = executable else {
            let mut diag = Diagnostic::new(
                Severity::Warning,
                "missing_binary",
                format!("{} is enabled but `{binary}` is not on PATH", adapter.name),
            )
            .with_path(id.clone())
            .with_suggestion(format!(
                "install {} (`{binary}`, version {min_version} or newer) or remove `{id}` from [agents] enabled",
                adapter.name
            ));
            let elsewhere = off_path_candidates(binary)
                .into_iter()
                .find(|p| crate::platform::is_file(&p) && Some(p) != local.as_ref());
            if pin.is_some() {
                repairs.push(reinstall("missing_binary"));
            } else if let (Some(from), Some(to)) = (elsewhere, local) {
                repairs.push(Repair::LinkAgent { from, to });
            } else if let (true, Some(npm), Some(package)) = (
                // Only agents the user enabled by name, never the defaults.
                own_enabled.contains(id),
                machine::find_executable("npm"),
                npm_package(id),
            ) {
                repairs.push(Repair::NpmInstall { npm, package });
            } else {
                diag = diag
                    .with_cause(
                        "the agent is enabled in muster.toml but its CLI is not installed on this machine and muster.lock pins no version Muster could install",
                    )
                    .with_fix(manual);
            }
            diags.push(diag);
            continue;
        };
        let Some(minimum) = parse_version(&min_version) else {
            continue;
        };
        let found = machine::version_output(&exe);
        let pinned_newer = |installed: Option<&str>| {
            pin.is_some_and(|pin| {
                installed.is_none_or(|v| crate::installer::is_newer(&pin.version, v))
            })
        };
        match found.as_deref().ok().and_then(parse_version) {
            Some(version) if version < minimum => {
                let mut diag = Diagnostic::error(
                    "outdated_binary",
                    format!(
                        "{} {} is older than the minimum supported version {min_version}",
                        adapter.name,
                        format_version(version),
                    ),
                )
                .with_path(exe.display().to_string())
                .with_suggestion(format!(
                    "upgrade {} to {min_version} or newer",
                    adapter.name
                ));
                if pinned_newer(Some(&format_version(version))) {
                    repairs.push(reinstall("outdated_binary"));
                } else {
                    diag = diag
                        .with_cause(
                            "the installed agent CLI is older than the oldest version Muster supports and muster.lock pins nothing newer",
                        )
                        .with_fix(manual);
                }
                diags.push(diag)
            }
            Some(version) => {
                // Supported, but older than the pin: doctor installs the pin
                // itself (the re-apply never installs agents).
                if pinned_newer(Some(&format_version(version))) {
                    repairs.push(reinstall("sync_pending"));
                }
                diags.extend(untested_version(adapter, version, &exe));
            }
            None => {
                let mut diag = Diagnostic::new(
                    Severity::Warning,
                    "version_unknown",
                    format!(
                        "cannot read the version of {} ({}): {}",
                        adapter.name,
                        exe.display(),
                        found.unwrap_or_else(|e| e)
                    ),
                )
                .with_path(exe.display().to_string())
                .with_suggestion(format!(
                    "check that `{id} --version` works; Muster needs {min_version} or newer"
                ));
                match pin {
                    Some(_) => repairs.push(reinstall("version_unknown")),
                    None => {
                        diag = diag
                            .with_cause(
                                "the agent CLI did not print a version Muster can read (it may be broken or a wrapper script) and muster.lock pins no version to reinstall",
                            )
                            .with_fix(manual)
                    }
                }
                diags.push(diag)
            }
        }
    }
    diags.extend(definitions_diagnostics(ctx));
    Check::new("agents", diags)
}

use adapters::definitions::{format_version, parse_version, Version};

/// A version outside the range the adapter definitions were tested with: the
/// agent may have changed its configuration format since.
fn untested_version(
    adapter: &adapters::Adapter,
    version: Version,
    exe: &std::path::Path,
) -> Option<Diagnostic> {
    let active = adapters::definitions::active();
    let tested = active.definitions.agent(adapter.id)?.tested.as_ref()?;
    if tested.contains(version) {
        return None;
    }
    let layout = adapters::definitions::layout(adapter);
    let mut message = format!(
        "{} {} is outside the versions Muster's adapter definitions were tested with ({}); \
         its configuration format may have changed",
        adapter.name,
        format_version(version),
        tested.describe(),
    );
    if let Some(layout) = layout {
        message.push_str(&format!(
            "; the definitions map versions {} to its current layout",
            layout.versions
        ));
    }
    Some(
        Diagnostic::new(Severity::Warning, "agent_version_untested", message)
            .with_path(exe.display().to_string())
            .with_suggestion(format!(
                "run `muster agents definitions update` to get the latest adapter definitions \
                 (serial {} in use); if the warning stays, check {}'s files after `muster sync`",
                active.definitions.serial, adapter.name
            )),
    )
}

/// Downloaded definitions that exist but are not used.
fn definitions_diagnostics(ctx: &Context) -> Option<Diagnostic> {
    let problem = adapters::definitions::cache_problem(&ctx.state_dir)?;
    Some(
        Diagnostic::new(
            Severity::Warning,
            "adapter_definitions_invalid",
            format!(
                "the downloaded adapter definitions are not used: {problem}; Muster uses the ones \
                 compiled into it"
            ),
        )
        .with_path(
            ctx.state_dir
                .join(adapters::definitions::CACHE_FILE)
                .display()
                .to_string(),
        )
        .with_suggestion("run `muster agents definitions update`"),
    )
}

// ---------------------------------------------------------------------------
// repo, vault
// ---------------------------------------------------------------------------

fn check_repo(ctx: &Context, config_valid: bool, repairs: &mut Vec<Repair>) -> Check {
    let config = &ctx.config_dir;
    let dir = config.display().to_string();
    if !git::is_repo(config) {
        repairs.push(Repair::InitRepo);
        let diag = Diagnostic::error("repo_invalid", format!("{dir} is not a git repository"))
            .with_path(dir.clone());
        return Check::new("repo", vec![diag]);
    }
    if !git::opens(config) {
        let mut diag = Diagnostic::error(
            "repo_invalid",
            format!("git cannot open the repository at {dir}: its .git folder is damaged"),
        )
        .with_path(dir.clone());
        match git::remote_url_from_config(config) {
            Some(url) => {
                repairs.push(Repair::RebuildRepo { url });
                diag = diag.with_fix(DOCTOR_YES);
            }
            None => {
                diag = diag.with_fix(format!(
                    "mv {dir}/.git {}/damaged-git && muster doctor --fix",
                    ctx.state_dir.display()
                ));
            }
        }
        return Check::new("repo", vec![diag]);
    }
    let mut diags = Vec::new();
    if let Some(lock) = git::index_lock(config) {
        if lock_is_stale(&lock, config) {
            diags.push(
                Diagnostic::error(
                    "git_index_locked",
                    format!(
                        "{} is left over from a git process that is gone",
                        lock.display()
                    ),
                )
                .with_path(lock.display().to_string()),
            );
            repairs.push(Repair::RemoveIndexLock { path: lock });
        }
    }
    let pending = git::pending_operation(config).ok().flatten();
    if let Some(pending) = pending.clone() {
        diags.push(
            Diagnostic::error("git_operation_pending", pending.message(config))
                .with_path(dir.clone())
                .with_suggestion(pending.finish),
        );
        repairs.push(Repair::AbortGitOperation { pending });
    } else if git::detached(config) {
        diags.push(
            Diagnostic::new(
                Severity::Warning,
                "repo_detached",
                format!(
                    "the config repo is not on the `{}` branch (detached HEAD)",
                    git::MAIN_BRANCH
                ),
            )
            .with_path(dir.clone()),
        );
        repairs.push(Repair::AttachHead);
    }
    let status = match git::status(config) {
        Ok(status) => status,
        Err(e) => {
            diags.push(
                Diagnostic::error("repo_invalid", e.to_string())
                    .with_path(dir.clone())
                    .with_fix(format!("git -C {dir} status")),
            );
            return Check::new("repo", diags);
        }
    };
    let warn = |code: &str, message: String, suggestion: String| {
        Diagnostic::new(Severity::Warning, code, message)
            .with_path(dir.clone())
            .with_suggestion(suggestion)
    };
    let mut out_of_sync = false;
    if status.changed > 0 && pending.is_none() {
        out_of_sync = true;
        diags.push(warn(
            "repo_dirty",
            format!(
                "the config repo has {} uncommitted change(s)",
                status.changed
            ),
            format!("review and commit them (`git -C {dir} add -A && git -C {dir} commit`) or discard them"),
        ));
    }
    match status.ahead_behind {
        Some((ahead, behind)) => {
            if ahead > 0 {
                out_of_sync = true;
                diags.push(warn(
                    "repo_unpushed",
                    format!("{ahead} commit(s) not pushed to the remote"),
                    "run `muster sync` to push them".into(),
                ));
            }
            if behind > 0 {
                out_of_sync = true;
                diags.push(warn(
                    "repo_unpulled",
                    format!(
                        "{behind} commit(s) on the remote not pulled yet (as of the last fetch)"
                    ),
                    "run `muster sync` to pull them".into(),
                ));
            }
        }
        None if status.has_remote => {
            out_of_sync = true;
            diags.push(warn(
                "repo_unpushed",
                "the current branch has never been pushed to the remote".into(),
                "run `muster sync` to push it".into(),
            ))
        }
        None => {}
    }
    if out_of_sync && config_valid {
        repairs.push(Repair::SyncRepo);
    }
    if let Ok(Some(pin)) = crate::fleet_state::TrustAnchor::load(&ctx.state_dir) {
        if pin.tofu {
            let fingerprint = crate::fleet_state::FleetState::load(config)
                .ok()
                .flatten()
                .map(|s| crate::signing::fingerprint(&s.payload.signer))
                .unwrap_or_else(|| "unknown".into());
            diags.push(
                Diagnostic::new(
                    Severity::Info,
                    "trust_pin_unconfirmed",
                    format!(
                        "trust_pin_unconfirmed: verify signer fingerprint out-of-band: \
                         {fingerprint}"
                    ),
                )
                .with_suggestion(
                    "ask the admin who approved you for the fingerprint, then run \
                     `muster sync --pull --expect-signer <fingerprint>` to confirm the pin",
                ),
            );
        }
    }
    Check::new("repo", diags)
}

fn check_vault(ctx: &Context, manifest: Option<&Manifest>, repairs: &mut Vec<Repair>) -> Check {
    let config = &ctx.config_dir;
    let dir = config.join("vault");
    // A fresh clone has no vault/ until the first secret: nothing to verify.
    if !crate::platform::is_dir(&dir) {
        return Check::new("vault", Vec::new());
    }
    let identity = if ctx.fleet_state_invalid {
        None
    } else {
        Identity::load(&ctx.state_dir).ok()
    };
    let mut diags = Vec::new();
    let revoked = manifest
        .map(|m| m.revoked_recipients.clone())
        .unwrap_or_default();
    if let Some(id) = identity
        .as_ref()
        .filter(|id| revoked.contains(&id.recipient()))
    {
        diags.push(
            Diagnostic::error(
                "machine_revoked",
                format!(
                    "this machine's key ({}) was revoked from the fleet",
                    id.recipient()
                ),
            )
            .with_path(ctx.state_dir.join("identity.txt").display().to_string())
            .with_fix(format!(
                "mv {state}/identity.txt {state}/identity.revoked.txt && muster enroll",
                state = ctx.state_dir.display()
            )),
        );
    }
    let vault = match Vault::open(config) {
        Ok(vault) => vault,
        Err(e) => {
            diags.push(
                Diagnostic::error("vault_corrupt", e.to_string())
                    .with_path(dir.display().to_string())
                    .with_fix(format!("ls -l {}", dir.display())),
            );
            return Check::new("vault", diags);
        }
    };
    let problems = match vault.verify(identity.as_ref()) {
        Ok(problems) => problems,
        Err(e) => {
            diags.push(
                Diagnostic::error("vault_corrupt", e.to_string())
                    .with_path(dir.display().to_string())
                    .with_fix(format!("ls -l {}", dir.display())),
            );
            return Check::new("vault", diags);
        }
    };
    let mut seen = std::collections::BTreeSet::new();
    for p in problems {
        let mut diag = Diagnostic::error(
            "vault_corrupt",
            format!("secret group `{}`: {}", p.group, p.message),
        )
        .with_path(p.path.display().to_string())
        .with_suggestion(format!(
            "restore vault/{group}.age and vault/{group}.meta.json from the config repo \
             history (`git -C {} log -- vault/{group}.*`) or remove both files",
            config.display(),
            group = p.group
        ));
        if seen.insert(p.group.clone()) {
            match vault_repair(config, &p.group, identity.as_ref()) {
                Some(repair) => repairs.push(repair),
                None => {
                    diag = diag
                        .with_cause(
                            "the vault file is damaged and no earlier version in the config repo history decrypts",
                        )
                        .with_fix(format!(
                            "git -C {} log --oneline -- vault/{group}.age vault/{group}.meta.json",
                            config.display(),
                            group = p.group
                        ))
                }
            }
        }
        diags.push(diag);
    }
    // Groups still encrypted for a revoked machine.
    if !revoked.is_empty() {
        for group in vault.groups().unwrap_or_default() {
            if seen.contains(&group) {
                continue;
            }
            let Ok(readers) = vault.readers(&group) else {
                continue;
            };
            let stale: Vec<&String> = readers.iter().filter(|r| revoked.contains(r)).collect();
            if stale.is_empty() {
                continue;
            }
            let mut diag = Diagnostic::error(
                "vault_revoked_reader",
                format!(
                    "secret group `{group}` is still encrypted for {} revoked machine(s)",
                    stale.len()
                ),
            )
            .with_path(dir.join(format!("{group}.age")).display().to_string());
            let keep: Vec<String> = readers
                .iter()
                .filter(|r| !revoked.contains(r))
                .cloned()
                .collect();
            if identity
                .as_ref()
                .is_some_and(|id| keep.contains(&id.recipient()))
            {
                repairs.push(Repair::Reencrypt {
                    group: group.clone(),
                    readers: keep,
                });
            } else {
                diag = diag.with_cause(
                    "a vault group is still encrypted for a revoked machine and this machine is not one of its readers",
                )
                .with_suggestion("run `muster doctor --fix` on a machine that can read the group");
            }
            diags.push(diag);
        }
    }
    Check::new("vault", diags)
}

/// How to repair a damaged vault group: the newest version in the history
/// that verifies, or, for files git never knew, setting them aside.
fn vault_repair(config: &Path, group: &str, identity: Option<&Identity>) -> Option<Repair> {
    let age_rel = format!("vault/{group}.age");
    let meta_rel = format!("vault/{group}.meta.json");
    let pattern = format!("vault/{group}.*");
    let current = (
        crate::platform::fs::read(config.join(&age_rel)).ok(),
        crate::platform::fs::read(config.join(&meta_rel)).ok(),
    );
    let good = git::commits_touching(config, &pattern, 50)
        .into_iter()
        .find(|commit| {
            let age = git::file_at(config, commit, &age_rel);
            let meta = git::file_at(config, commit, &meta_rel);
            match (age, meta) {
                (Some(age), Some(meta)) => {
                    (Some(age.as_bytes()), Some(meta.as_bytes()))
                        != (current.0.as_deref(), current.1.as_deref())
                        && crate::vault::group_files_valid(
                            group,
                            age.as_bytes(),
                            meta.as_bytes(),
                            identity,
                        )
                }
                _ => false,
            }
        });
    if let Some(commit) = good {
        return Some(Repair::Restore {
            code: "vault_corrupt",
            rel: vec![age_rel, meta_rel],
            commit,
        });
    }
    if tracked(config, &age_rel) || tracked(config, &meta_rel) {
        return None;
    }
    let paths: Vec<PathBuf> = [age_rel, meta_rel]
        .iter()
        .map(|rel| config.join(rel))
        .filter(|p| crate::platform::exists(&p))
        .collect();
    Some(Repair::SetAside {
        code: "vault_corrupt",
        paths,
    })
}

// ---------------------------------------------------------------------------
// adapters (render health + drift), keys
// ---------------------------------------------------------------------------

fn check_adapters(ctx: &mut Context, repairs: &mut Vec<Repair>) -> (Check, Option<Plan>) {
    let earlier = ctx.take_diagnostics();
    let options = Options {
        target: Target::Global,
        agent: None,
    };
    let planned = engine::plan(ctx, &options);
    let produced = ctx.take_diagnostics();
    for d in earlier {
        ctx.diag(d);
    }
    let mut diags: Vec<Diagnostic> = produced
        .into_iter()
        .filter(|d| !KEY_CODES.contains(&d.code.as_str()))
        .map(|d| {
            if d.suggestion.is_some() {
                return d;
            }
            let hint = engine_suggestion(&d.code);
            d.with_suggestion(hint)
        })
        .collect();
    for d in &mut diags {
        match d.code.as_str() {
            "adapter_failed" => match broken_agent_files(d) {
                Some(paths) => repairs.push(Repair::SetAside {
                    code: "adapter_failed",
                    paths,
                }),
                None => {
                    d.cause = Some(
                        "an agent's config file cannot be read or parsed and doctor could not tell which file it is"
                            .into(),
                    );
                    d.fix = Some("muster plan".into());
                }
            },
            "instructions_missing" => {
                let rel = d
                    .path
                    .as_deref()
                    .and_then(|p| Path::new(p).strip_prefix(&ctx.config_dir).ok())
                    .map(|r| r.to_string_lossy().into_owned());
                match rel.and_then(|rel| {
                    git::head_commit_opt(&ctx.config_dir)
                        .filter(|head| git::file_at(&ctx.config_dir, head, &rel).is_some())
                        .map(|head| (rel, head))
                }) {
                    Some((rel, commit)) => repairs.push(Repair::Restore {
                        code: "instructions_missing",
                        rel: vec![rel],
                        commit,
                    }),
                    None => {
                        d.cause = Some(
                            "the instructions file named in muster.toml does not exist and the config repo has no copy of it"
                                .into(),
                        );
                        d.fix = Some(format!(
                            "$EDITOR {}",
                            ctx.config_dir.join(manifest::FILE_NAME).display()
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    let plan = match planned {
        Ok(plan) => plan,
        Err(e) => {
            let mut diag = e
                .to_diagnostic()
                .with_suggestion("fix muster.toml (see `muster schema`), then run `muster plan`");
            // Doctor repairs it only when another check found the cause.
            if !repairs.iter().any(|r| r.code() == "agent_unknown") {
                diag = diag.with_fix(format!(
                    "$EDITOR {}",
                    ctx.config_dir.join(manifest::FILE_NAME).display()
                ));
            }
            diags.push(diag);
            return (Check::new("adapters", diags), None);
        }
    };
    let drift = diags.iter().any(|d| d.code == "drift");
    if plan.has_changes() && !drift {
        diags.push(
            Diagnostic::new(
                Severity::Info,
                "sync_pending",
                "managed agent files differ from the desired configuration",
            )
            .with_suggestion(
                "run `muster plan` to review the changes and `muster sync` to apply them",
            ),
        );
    }
    if plan.has_changes() || drift {
        repairs.push(Repair::Apply { drift });
    }
    (Check::new("adapters", diags), Some(plan))
}

/// The managed files of the adapter an `adapter_failed` diagnostic names
/// (its `path` is the adapter id) that its message mentions and exist.
fn broken_agent_files(d: &Diagnostic) -> Option<Vec<PathBuf>> {
    let adapter = adapters::find(d.path.as_deref()?)?;
    let roots = engine::Roots::from_env().ok()?;
    let paths: Vec<PathBuf> = adapter
        .files
        .iter()
        .filter(|f| {
            let name = Path::new(f.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            d.message.contains(&name)
        })
        .map(|f| (roots.resolve(f), &f.format))
        .filter(|(p, format)| {
            let Ok(text) = crate::platform::fs::read_to_string(p) else {
                return false;
            };
            match format {
                adapters::FileFormat::Json => {
                    serde_json::from_str::<serde_json::Value>(&text).is_err()
                }
                adapters::FileFormat::Toml => text.parse::<toml_edit::DocumentMut>().is_err(),
                _ => false,
            }
        })
        .map(|(p, _)| p)
        .collect();
    (!paths.is_empty()).then_some(paths)
}

fn engine_suggestion(code: &str) -> &'static str {
    match code {
        "drift" => {
            "run `muster sync` (or `muster doctor --fix --yes`) to restore the managed keys; \
             edits outside them are kept"
        }
        "adapter_failed" => {
            "fix or move aside the agent file named in the message, then run `muster sync`"
        }
        "unsupported_feature" => {
            "nothing to do unless this agent needs that feature; other agents still get it"
        }
        "instructions_missing" => {
            "create the instructions file or fix `[agents.instructions] source` in muster.toml"
        }
        "mcp_runtime_secret_binding_invalid" => {
            "use a supported environment variable name and secret reference in muster.toml"
        }
        _ => "run `muster plan` for details",
    }
}

/// Validate references, then check providers and values for eager bindings.
/// References in `asked` keep the outcome they have there.
fn check_keys(ctx: &Context, manifest: &Manifest, asked: &engine::Asked) -> Check {
    let merged = crate::engine::layer::global_merge(&ctx.config_dir, &ctx.state_dir, manifest);
    let agents = engine::enabled_adapters(Some(&merged.agents)).unwrap_or_default();
    let mut diags = Vec::new();
    let mut by_scheme: BTreeMap<Scheme, Vec<(String, SecretRef)>> = BTreeMap::new();
    for (server, config) in &merged.mcp {
        if config.command.is_some()
            && config.url.is_none()
            && !config.uses_runtime_secrets()
            && config
                .env
                .values()
                .any(|value| secrets::is_reference(value))
            && agents.iter().any(|adapter| {
                adapter
                    .capabilities
                    .contains(&adapters::Capability::McpStdio)
                    && merged.disabled("mcp", server, adapter.id).is_none()
            })
        {
            diags.push(
                Diagnostic::new(
                    Severity::Info,
                    "mcp_plaintext_secret",
                    "eager MCP secret resolution can write plaintext into agent configuration",
                )
                .with_path(format!("mcp.{server}"))
                .with_suggestion(format!(
                    "set mcp.{server}.runtime_secrets = true to inject secrets at runtime without writing them to disk"
                )),
            );
        }
        for (key, value) in config.env.iter().chain(&config.headers) {
            if !secrets::is_reference(value) {
                continue;
            }
            let at = format!("{}: mcp.{server}", manifest::FILE_NAME);
            match SecretRef::parse(value) {
                Ok(_) if config.uses_runtime_secrets() => {}
                Ok(reference) => by_scheme
                    .entry(reference.scheme())
                    .or_default()
                    .push((at, reference)),
                Err(e) => diags.push(
                    Diagnostic::error(e.code(), format!("MCP server `{server}` key `{key}`: {e}"))
                        .with_path(at)
                        .with_suggestion("fix the secret reference in muster.toml"),
                ),
            }
        }
    }

    let mut secret_providers = Providers::new(&ctx.config_dir, &ctx.state_dir);
    for (scheme, references) in by_scheme {
        let provider = secret_providers.provider(scheme);
        let description = provider.describe();
        let hint = |code: &str| key_suggestion(code, description.name, description.binary);
        if let Err(e) = provider.check() {
            diags.push(
                Diagnostic::error(
                    e.code(),
                    format!(
                        "{} cannot be used for {} reference(s): {e}",
                        description.name,
                        references.len()
                    ),
                )
                .with_path(references[0].0.clone())
                .with_suggestion(hint(e.code())),
            );
            continue;
        }
        let distinct: BTreeSet<_> = references
            .iter()
            .filter(|(_, r)| !asked.contains_key(r.as_str()))
            .map(|(_, r)| r.clone())
            .collect();
        let distinct: Vec<_> = distinct.into_iter().collect();
        let results: BTreeMap<_, _> = distinct
            .iter()
            .zip(provider.resolve_many(&distinct, false))
            .collect();
        for (at, reference) in &references {
            let failed = match asked.get(reference.as_str()) {
                Some(outcome) => outcome.as_ref().err(),
                None => results[reference].as_ref().err(),
            };
            if let Some(e) = failed {
                diags.push(
                    Diagnostic::error(e.code(), format!("{}: {e}", reference.as_str()))
                        .with_path(at.clone())
                        .with_suggestion(hint(e.code())),
                );
            }
        }
    }
    Check::new("keys", diags)
}

fn key_suggestion(code: &str, provider: &str, binary: Option<&str>) -> String {
    match (code, binary) {
        ("provider_unavailable", Some(bin)) => {
            format!("install the `{bin}` CLI ({provider}) and make sure it is on PATH")
        }
        ("provider_unavailable", None) => {
            "run `muster init` (new fleet) or `muster enroll` (join an existing one)".into()
        }
        ("provider_unauthorized", Some(bin)) => {
            format!("sign in to {provider} with the `{bin}` CLI, then run `muster doctor` again")
        }
        ("provider_unauthorized", None) => {
            "ask an authorized machine to run `muster approve <this machine>`".into()
        }
        ("secret_not_found", None) => {
            "add it with `muster secret add <group>/<name> --value-stdin` or fix the reference in muster.toml".into()
        }
        ("secret_not_found", Some(_)) => {
            format!("create the secret in {provider} or fix the reference in muster.toml")
        }
        ("provider_rate_limited", _) => {
            format!("{provider} is throttling requests; wait a moment and run `muster doctor` again")
        }
        _ => "fix the secret reference in muster.toml".into(),
    }
}

/// Resolve each configured endpoint on this machine, without retaining values
/// or reporting external secret CLI output. Network validation is separate.
fn check_ai_providers(ctx: &Context, manifest: &Manifest, asked: &engine::Asked) -> Check {
    let merged = crate::engine::layer::global_merge(&ctx.config_dir, &ctx.state_dir, manifest);
    let keys = merged
        .ai_providers
        .values()
        .filter_map(|p| p.key.as_deref())
        .filter(|key| !asked.contains_key(*key));
    let resolved = Providers::new(&ctx.config_dir, &ctx.state_dir).resolve_all(keys);
    let mut diagnostics = Vec::new();
    for (id, ai_provider) in &merged.ai_providers {
        if let Some(reference) = &ai_provider.key {
            let failed = match asked.get(reference) {
                Some(outcome) => outcome.is_err(),
                None => resolved[reference].is_err(),
            };
            if failed {
                diagnostics.push(
                    Diagnostic::new(
                        Severity::Warning,
                        "secret_reference_unresolved",
                        format!("provider `{id}` key cannot be resolved on this machine"),
                    )
                    .with_path(format!("providers.{id}"))
                    .with_suggestion("make the referenced secret available on this machine"),
                );
            }
        }
    }
    for (agent, id) in &merged.agents.ai_providers {
        if merged
            .agents
            .enabled
            .as_ref()
            .is_some_and(|enabled| !enabled.contains(agent))
        {
            continue;
        }
        let Some(ai_provider) = merged.ai_providers.get(id) else {
            continue;
        };
        let Some(adapter) = adapters::find(agent) else {
            continue;
        };
        diagnostics.extend(adapter.provider_diagnostics(id, ai_provider));
        if ai_provider.key.is_some() || !adapter.subscription_login(ai_provider.kind) {
            continue;
        }
        let Some((status, _)) = crate::commands::provider::login_commands(agent) else {
            continue;
        };
        if machine::find_executable(adapter.binary)
            .is_some_and(|binary| crate::commands::provider::logged_in(&binary, status))
        {
            continue;
        }
        diagnostics.push(
            Diagnostic::new(
                Severity::Warning,
                "provider_login_required",
                format!("agent `{agent}` needs a subscription login on this machine"),
            )
            .with_path(format!("providers.{id}"))
            .with_suggestion(format!("run `muster provider login {agent}`")),
        );
    }
    Check::new("providers", diagnostics)
}

#[cfg(test)]
mod tests {
    use super::{parse_version, AUTO_REPAIRED};
    use crate::remedy::{lookup, CATALOG, DOCTOR, DOCTOR_YES};

    #[test]
    fn auto_repaired_codes_match_the_catalog() {
        for remedy in CATALOG {
            let auto = remedy.fix == DOCTOR || remedy.fix == DOCTOR_YES;
            assert_eq!(
                auto,
                AUTO_REPAIRED.contains(&remedy.code),
                "`{}`: catalog says `{}`",
                remedy.code,
                remedy.fix
            );
        }
        for code in AUTO_REPAIRED {
            assert!(lookup(code).is_some(), "{code} has no remedy");
        }
    }

    #[test]
    fn parses_versions_out_of_cli_banners() {
        assert_eq!(parse_version("2.1.0 (Claude Code)"), Some((2, 1, 0)));
        assert_eq!(parse_version("codex-cli 1.4.2"), Some((1, 4, 2)));
        assert_eq!(parse_version("v0.5"), Some((0, 5, 0)));
        assert_eq!(parse_version("tool 1.2.3-beta.1+build"), Some((1, 2, 3)));
        assert_eq!(parse_version("git version 2.43.0"), Some((2, 43, 0)));
        assert_eq!(parse_version("no version here"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert!(parse_version("0.9.3").unwrap() < parse_version("1.0.0").unwrap());
        let codex = crate::adapters::find("codex").unwrap();
        assert!(
            parse_version("codex-cli 0.166.0").unwrap()
                >= parse_version(&codex.min_version()).unwrap()
        );
    }
}
