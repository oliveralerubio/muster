//! `muster uninstall`: remove what Muster owns on this machine (scheduler
//! units and local state) and leave every agent file exactly as the last
//! generation applied it, so the agents keep working without Muster.
//!
//! The config repository is never touched: it is the user's data (and a git
//! repo they may share with other machines).

use std::ffi::OsStr;
use std::path::Path;

use serde_json::{json, Value};

use crate::commands::init::{RECOVERY_KEY_FILE, RECOVERY_KEY_MOVE_SUGGESTION};
use crate::context::Context;
use crate::engine::store;
use crate::errors::MusterError;
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, Params};

pub const SPEC: CommandSpec = CommandSpec {
    name: "uninstall",
    about: "Remove Muster's scheduler units and local state; agent files stay as last applied",
    params: &[],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    ctx.confirm(
        "Uninstall Muster from this machine? Its identity and local state are deleted \
         (re-enroll to read the vault again); agent files are left as last applied",
    )?;

    // Read the last generation before its state is deleted.
    let latest = store::latest(&ctx.state_dir)?;
    let generation = latest.as_ref().map(|(n, _)| *n);
    let agent_files: Vec<String> = latest
        .map(|(_, state)| state.files.into_keys().collect())
        .unwrap_or_default();

    let state_dir = ctx.state_dir.clone();
    let state_exists = crate::platform::symlink_metadata(&state_dir).is_ok();
    if state_exists {
        ensure_muster_state_dir(&state_dir)?;
    }

    let units = crate::commands::schedule::remove_units(ctx)?;
    let recovery_key = state_dir.join(RECOVERY_KEY_FILE);
    let recovery_key_present = crate::platform::symlink_metadata(&recovery_key).is_ok();
    if state_exists && !ctx.dry_run {
        if recovery_key_present {
            remove_state_except_recovery_key(&state_dir)?;
        } else {
            remove_state(&state_dir)?;
        }
    }
    if recovery_key_present {
        ctx.diag(
            Diagnostic::new(
                Severity::Warning,
                "recovery_key_on_disk",
                format!(
                    "preserved recovery key at {} during uninstall",
                    recovery_key.display()
                ),
            )
            .with_path(recovery_key.display().to_string())
            .with_suggestion(RECOVERY_KEY_MOVE_SUGGESTION),
        );
    }

    ctx.progress(&format!(
        "Agent files were left as generation {} applied them; Muster no longer manages them.",
        generation.map_or_else(|| "none".to_string(), |n| n.to_string())
    ));
    Ok(json!({
        "uninstalled": !ctx.dry_run,
        "dry_run": ctx.dry_run,
        "removed": {
            "scheduler_units": units,
            "state_dir": (state_exists && !recovery_key_present).then_some(&state_dir),
        },
        "agent_files_preserved": true,
        "kept": {
            "agent_files": agent_files,
            "generation": generation,
            "config_repo": ctx.config_dir,
            "recovery_key_file": recovery_key_present.then_some(&recovery_key),
        },
    }))
}

/// Delete the local state directory, refusing anything that is not a
/// `muster` directory (a misconfigured XDG path must never wipe `$HOME`).
fn remove_state(dir: &Path) -> Result<(), MusterError> {
    ensure_muster_state_dir(dir)?;
    crate::platform::fs::remove_dir_all(dir)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))
}

/// Delete every entry in `dir` except `recovery.key` so an unbacked-up
/// break-glass key is never silently lost on uninstall.
fn remove_state_except_recovery_key(dir: &Path) -> Result<(), MusterError> {
    ensure_muster_state_dir(dir)?;
    let entries = crate::platform::fs::read_dir(dir)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?;
        if entry.file_name() == OsStr::new(RECOVERY_KEY_FILE) {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))?;
        let res = if file_type.is_dir() {
            crate::platform::fs::remove_dir_all(&path)
        } else {
            crate::platform::fs::remove_file(&path)
        };
        res.map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

fn ensure_muster_state_dir(dir: &Path) -> Result<(), MusterError> {
    if dir.file_name().and_then(|n| n.to_str()) != Some("muster") {
        return Err(MusterError::Operational(format!(
            "refusing to delete {}: not a Muster state directory",
            dir.display()
        )));
    }
    if crate::platform::fs::symlink_metadata(dir)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?
        .file_type()
        .is_symlink()
    {
        return Err(MusterError::Operational(format!(
            "refusing to delete {}: state directory is a symlink",
            dir.display()
        )));
    }
    Ok(())
}
