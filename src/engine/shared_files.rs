//! Files an agent may save while Muster runs. Writing the planned text would
//! undo a save made since the plan read the file, so right before the file is
//! written the plan is brought up to date with what it holds now.
//!
//! The file is then written like any other. Whenever the change is not clearly
//! the same one for the newer version, it is written exactly as planned.

use super::store::Record;
use super::{ownership, read_optional, Action, Entry};
use crate::adapters::FileFormat;
use crate::errors::MusterError;

/// `entry` for the version its agent saved after the plan read the file.
/// `None`: nothing was saved. Without a safe merge it keeps the planned text.
/// `recorded`: what Muster last wrote there.
pub(super) fn refreshed(
    entry: &Entry,
    recorded: Option<&Record>,
) -> Result<Option<Entry>, MusterError> {
    let mergeable = matches!(entry.format, FileFormat::Json | FileFormat::Toml)
        && entry.private
        && !entry.executable
        && entry.dotfile_mode.is_none()
        && entry.action() != Action::Unchanged;
    let Some(before) = entry.before.as_deref().filter(|_| mergeable) else {
        return Ok(None);
    };
    let Some(now) = read_optional(&entry.path)?.filter(|now| now != before) else {
        return Ok(None);
    };
    // Cut in half. An empty file is written as planned.
    if !now.trim().is_empty() && !ownership::parses(entry.format, &now) {
        return Err(MusterError::InvalidConfig {
            message: format!(
                "{} changed during the sync and cannot be parsed; file left untouched",
                entry.path.display()
            ),
            path: Some(entry.path.display().to_string()),
        });
    }
    // Keys Muster wrote before and no longer wants.
    let stale: Vec<Vec<String>> = recorded
        .map(|record| record.owned.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|key| !entry.owned.contains(key))
        .collect();
    let after = entry.after.as_deref();
    let after = match ownership::rebase(entry.format, before, after, &now, &stale, &entry.owned) {
        Some(text) if after.is_none() && ownership::is_empty(entry.format, &text) => None,
        Some(text) => Some(text),
        None => entry.after.clone(),
    };
    Ok(Some(Entry {
        path: entry.path.clone(),
        agents: entry.agents.clone(),
        format: entry.format,
        before: Some(now),
        after,
        managed: entry.managed,
        owned: entry.owned.clone(),
        private: entry.private,
        executable: entry.executable,
        dotfile_mode: None,
        created: entry.created,
        drift: entry.drift,
    }))
}
