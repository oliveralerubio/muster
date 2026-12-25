//! Files an agent may save while Muster runs. Writing the planned text would
//! undo a save made since the plan read the file, so the planned change is
//! merged into what the file holds right before it is replaced.
//!
//! The journal sees the same steps as for any other file: staged, ready,
//! renamed, done. A try that finds a newer version is cancelled, as a failed
//! write is, and staged again.

use std::path::Path;

use super::store::recovery::{Applying, Effect};
use super::store::State;
use super::{
    check_symlinks, interrupt_sync, io_error, ownership, read_optional, Action, Entry, Written,
};
use crate::adapters::FileFormat;
use crate::errors::MusterError;
use crate::platform::fs;

/// Tries at a file its agent keeps saving. The last one writes regardless: an
/// agent that never stops cannot hold the sync for ever.
const ATTEMPTS: u32 = 5;

/// Whether `entry` changes a file its agent may be saving, in a format whose
/// changes can be merged. Always a private file: see `is_agent_config`.
pub(super) fn applies_to(entry: &Entry) -> bool {
    matches!(entry.format, FileFormat::Json | FileFormat::Toml)
        && entry.private
        && !entry.executable
        && entry.dotfile_mode.is_none()
        && entry.before.is_some()
        && entry.action() != Action::Unchanged
}

/// Apply `entry` on top of what its file holds now, and record that.
pub(super) fn apply(
    pending: &mut Applying,
    index: usize,
    entry: &Entry,
    next: &mut State,
    confine: Option<&Path>,
) -> Result<Written, MusterError> {
    interrupt_sync("before-shared-file");
    let key = entry.path.to_string_lossy();
    for attempt in 1.. {
        check_symlinks(&entry.path, confine)?;
        let before = read_optional(&entry.path)?;
        let after = merged(entry, before.as_deref())?;
        if let (Some(record), Some(after)) = (next.files.get_mut(key.as_ref()), &after) {
            if !record.matches_str(after) {
                record.set_contents(after.clone());
            }
        }
        let effect = if after.is_some() {
            Effect::replace(&entry.path)?
        } else {
            Effect::remove(&entry.path)?
        };
        let record = next.files.get(key.as_ref());
        let change = pending.stage(index, &entry.path, effect, record, before.as_deref())?;
        interrupt_sync("staged");
        let result = (|| {
            if let (Some(temporary), Some(after)) = (change.temporary(), &after) {
                write_new(temporary, after)?;
                interrupt_sync("flushed");
            }
            change.ready()?;
            interrupt_sync("ready");
            interrupt_sync("before-file-rename");
            if attempt < ATTEMPTS && read_optional(&entry.path)? != before {
                return Ok(None);
            }
            put(&entry.path, change.temporary()).map(Some)
        })();
        if let Ok(Some(written)) = result {
            interrupt_sync("after-file-rename");
            change.complete()?;
            interrupt_sync("done");
            return Ok(written);
        }
        change.cancel(confine)?;
        result?;
    }
    unreachable!("the last attempt writes or fails")
}

/// What to leave in the file (`None`: remove it), given what it holds now.
fn merged(entry: &Entry, now: Option<&str>) -> Result<Option<String>, MusterError> {
    let (before, after) = (entry.before.as_deref(), entry.after.as_deref());
    let Some(now) = now.filter(|now| Some(*now) != before) else {
        return Ok(entry.after.clone());
    };
    let text = ownership::reapply(
        entry.format,
        before.unwrap_or_default(),
        after.unwrap_or_default(),
        now,
        &entry.owned,
    )
    .ok_or_else(|| MusterError::InvalidConfig {
        message: format!(
            "{} changed during the sync and cannot be merged; file left untouched",
            entry.path.display()
        ),
        path: Some(entry.path.display().to_string()),
    })?;
    let gone = after.is_none() && ownership::is_empty(entry.format, &text);
    Ok((!gone).then_some(text))
}

/// Create `path`, readable by the user only, with `text` flushed to disk.
fn write_new(path: &Path, text: &str) -> Result<(), MusterError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|e| io_error(path, e))?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(|e| io_error(path, e))?;
    file.sync_all().map_err(|e| io_error(path, e))
}

/// Put `temporary` in the place of `path`, or remove `path`.
fn put(path: &Path, temporary: Option<&Path>) -> Result<Written, MusterError> {
    let link = fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_symlink())
        .then(|| fs::read_link(path).map_err(|e| io_error(path, e)))
        .transpose()?;
    match temporary {
        Some(temporary) => fs::rename(temporary, path).map_err(|e| io_error(path, e))?,
        None => {
            // Gone already is as good as removed.
            if let Err(e) = fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(io_error(path, e));
                }
            }
            return Ok(Written::File);
        }
    }
    Ok(link.map_or(Written::File, |target| Written::ReplacedSymlink { target }))
}
