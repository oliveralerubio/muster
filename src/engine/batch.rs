//! Applying many files waits for the disk once per file when each one is
//! flushed on its own. A batch writes its temporaries first, flushes them in
//! parallel, and only then renames them, in plan order.
//!
//! The journal sees the same steps as for a file written alone: staged before
//! its temporary exists, ready after its flush, done after its rename. When
//! anything in a batch fails, the failed entry and those after it are undone
//! and go through the one-at-a-time path, which decides what the error means.

use std::path::{Path, PathBuf};

use super::store::recovery::{Applying, Effect, Staged};
use super::store::Record;
use super::{check_symlinks, interrupt_sync, publish_temporary, write_temporary};
use super::{warn_symlink_replaced, Action, Entry, Written};
use crate::context::Context;
use crate::errors::MusterError;
use crate::platform::fs::File;

/// Plans that write fewer files keep the one-at-a-time path.
const MIN_FILES: usize = 32;
/// Also the most temporaries (and open files) that exist at once.
const BATCH_FILES: usize = 128;
/// Flushes in flight. They wait for the disk, not for a core.
#[cfg(feature = "native")]
const WORKERS: usize = 16;

/// A staged change whose temporary is written but not flushed.
struct Prepared {
    index: usize,
    change: Staged,
    temporary: PathBuf,
    file: Option<File>,
    /// Backups taken before this one.
    backups: usize,
}

pub(super) struct Batch<'a> {
    entries: &'a [Entry],
    confine: Option<&'a Path>,
    prepared: Vec<Prepared>,
    /// Entries before this index are written one at a time.
    alone: usize,
}

impl<'a> Batch<'a> {
    pub(super) fn new(entries: &'a [Entry], confine: Option<&'a Path>) -> Self {
        let writes = entries
            .iter()
            .filter(|e| e.after.is_some() && e.action() != Action::Unchanged)
            .count();
        let batched = cfg!(feature = "native") && writes >= MIN_FILES;
        Self {
            entries,
            confine,
            prepared: Vec::new(),
            alone: if batched { 0 } else { entries.len() },
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.prepared.is_empty()
    }

    /// Prepare the entry at `index`. False when it does not fit in this batch:
    /// [`Self::publish`] first, then offer it again or write it alone.
    pub(super) fn add(
        &mut self,
        pending: &mut Applying,
        index: usize,
        record: Option<&Record>,
    ) -> Result<bool, MusterError> {
        let entry = &self.entries[index];
        let Some(after) = entry.after.as_deref() else {
            return Ok(false);
        };
        if index < self.alone || self.prepared.len() == BATCH_FILES {
            return Ok(false);
        }
        let backups = pending.backups();
        let new_parents = missing_parents(&entry.path);
        let mut staged = None;
        let result = (|| {
            check_symlinks(&entry.path, self.confine)?;
            let effect = Effect::replace(&entry.path)?;
            let before = entry.before.as_deref();
            let change = staged.insert(pending.stage(
                index,
                &entry.path,
                effect,
                record,
                before,
                new_parents,
            )?);
            write_temporary(
                &entry.path,
                after,
                entry.private,
                entry.executable,
                self.confine,
                entry.forced_permissions().as_ref(),
                Some(change),
            )
        })();
        match (result, staged) {
            (Ok((temporary, file)), Some(change)) => {
                self.prepared.push(Prepared {
                    index,
                    change,
                    temporary,
                    file: Some(file),
                    backups,
                });
                Ok(true)
            }
            (_, staged) => {
                self.undo(pending, staged.as_ref(), backups)?;
                self.alone = index + 1;
                Ok(false)
            }
        }
    }

    /// Flush every prepared file, then rename them in order. Returns the index
    /// to go on from: `next`, or the first entry that has to be written alone.
    pub(super) fn publish(
        &mut self,
        ctx: &mut Context,
        pending: &mut Applying,
        next: usize,
    ) -> Result<usize, MusterError> {
        interrupt_sync("before-batch-flush");
        let files: Vec<(&Path, File)> = self
            .prepared
            .iter_mut()
            .filter_map(|p| Some((self.entries[p.index].path.as_path(), p.file.take()?)))
            .collect();
        // Closes the files too: the journal needs descriptors from here on.
        let flushed = flush_all(files);
        interrupt_sync("after-batch-flush");
        let mut rest = std::mem::take(&mut self.prepared).into_iter();
        let mut flushed = flushed.into_iter();
        while let Some(item) = rest.next() {
            let entry = &self.entries[item.index];
            let result = match flushed.next() {
                // The directory may have become a symlink since the first check.
                Some(true) => check_symlinks(&entry.path, self.confine).and_then(|()| {
                    publish_temporary(
                        &entry.path,
                        &item.temporary,
                        entry.private,
                        entry.executable,
                        entry.forced_permissions(),
                        Some(&item.change),
                    )
                }),
                _ => Err(MusterError::Operational("not flushed".into())),
            };
            let Ok(written) = result else {
                let first = item.index;
                // Last to first, so backups come off in the order they went on.
                for item in rest.rev().chain([item]) {
                    self.undo(pending, Some(&item.change), item.backups)?;
                }
                self.alone = self.alone.max(next);
                return Ok(first);
            };
            if let Err(error) = item.change.complete() {
                // The sync stops here. Leave no temporaries behind; the next
                // command recovers whatever cannot be undone now.
                for item in rest.rev() {
                    let _ = self.undo(pending, Some(&item.change), item.backups);
                }
                return Err(error);
            }
            if let Written::ReplacedSymlink { target } = written {
                warn_symlink_replaced(ctx, &entry.path, &target);
            }
        }
        Ok(next)
    }

    /// Leave no trace of a prepared entry, as if it had not been reached.
    fn undo(
        &self,
        pending: &mut Applying,
        change: Option<&Staged>,
        backups: usize,
    ) -> Result<(), MusterError> {
        if let Some(change) = change {
            change.cancel(self.confine)?;
        }
        pending.forget_backups(backups)
    }
}

fn missing_parents(path: &Path) -> usize {
    path.ancestors()
        .skip(1)
        .take_while(|dir| crate::platform::fs::symlink_metadata(dir).is_err())
        .count()
}

/// Flush the contents of `file`, the temporary of `path`.
pub(super) fn flush(path: &Path, file: &File) -> std::io::Result<()> {
    #[cfg(debug_assertions)]
    if crate::platform::env::var("MUSTER_TEST_SYNC_FLUSH_FAIL")
        .is_ok_and(|name| path.to_string_lossy().contains(&name))
    {
        return Err(std::io::Error::other("injected flush failure"));
    }
    file.sync_all()?;
    trace("flush", path);
    Ok(())
}

/// Flush and close every file; true for each one that reached the disk.
#[cfg(feature = "native")]
fn flush_all(files: Vec<(&Path, File)>) -> Vec<bool> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let flushed: Vec<AtomicBool> = files.iter().map(|_| AtomicBool::new(false)).collect();
    let next = AtomicUsize::new(0);
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some((path, file)) = files.get(i) else {
            break;
        };
        flushed[i].store(flush(path, file).is_ok(), Ordering::Release);
    };
    std::thread::scope(|scope| {
        for _ in 1..WORKERS.min(files.len()) {
            // Without another thread, the ones there are do all the work.
            if std::thread::Builder::new()
                .spawn_scoped(scope, work)
                .is_err()
            {
                break;
            }
        }
        work();
    });
    flushed.into_iter().map(AtomicBool::into_inner).collect()
}

#[cfg(not(feature = "native"))]
fn flush_all(files: Vec<(&Path, File)>) -> Vec<bool> {
    files.iter().map(|(p, f)| flush(p, f).is_ok()).collect()
}

/// In debug builds, append what happened to `path` to a file tests can read.
pub(super) fn trace(event: &str, path: &Path) {
    #[cfg(all(debug_assertions, feature = "native"))]
    if let Some(log) = crate::platform::env::var_os("MUSTER_TEST_SYNC_TRACE") {
        use std::io::Write;
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)
        {
            let _ = log.write_all(format!("{event} {}\n", path.display()).as_bytes());
        }
    }
    let _ = (event, path);
}
