//! Writing many new files waits for the disk once per file when each one is
//! flushed on its own. A batch does the first half of the work ahead of time,
//! for a run of files that do not exist yet: it stages them in the journal,
//! as always before their temporaries exist, then writes and flushes the
//! temporaries in parallel. The apply loop then goes over them one by one, in
//! order, and finishes each: ready, rename, done.
//!
//! Nothing a batch does replaces or removes anything, so undoing it is
//! deleting temporaries. That is also what recovering a crash does with a
//! change that is staged but not ready. Whatever cannot be prepared is left
//! to the loop, which writes it alone and decides what an error means.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::store::recovery::{Applying, Effect, Staged};
use super::store::State;
use super::{interrupt_sync, write_temporary, Action, Entry};
use crate::errors::MusterError;

/// Shorter runs of new files are written one at a time.
const MIN_FILES: usize = 32;
/// The most temporaries that exist at once.
const MAX_FILES: usize = 128;
/// Files being flushed (and open) at once. They wait for the disk, not a core.
const WORKERS: usize = 16;

pub(super) struct Batch<'a> {
    confine: Option<&'a Path>,
    /// Staged, with the temporary flushed, by entry index.
    changes: BTreeMap<usize, Staged>,
    /// Directories that did not exist before their temporaries did.
    new_dirs: BTreeSet<PathBuf>,
    /// Entries before this index have been considered.
    seen: usize,
}

impl<'a> Batch<'a> {
    pub(super) fn new(confine: Option<&'a Path>) -> Self {
        // Projects have few files, in directories the user may not trust.
        let enabled = cfg!(feature = "native") && confine.is_none();
        Self {
            confine,
            changes: BTreeMap::new(),
            new_dirs: BTreeSet::new(),
            seen: if enabled { 0 } else { usize::MAX },
        }
    }

    /// Prepare the run of new files that starts at `index`, unless an earlier
    /// call already looked at it.
    pub(super) fn prepare(
        &mut self,
        pending: &mut Applying,
        entries: &[Entry],
        index: usize,
        next: &State,
        failed: &BTreeSet<&'static str>,
    ) -> Result<(), MusterError> {
        if index < self.seen {
            return Ok(());
        }
        let (min, max) = limits();
        let mut run = Vec::new();
        self.seen = index;
        for (i, entry) in entries.iter().enumerate().skip(index) {
            let skipped = entry.action() == Action::Unchanged
                || entry.agents.iter().any(|agent| failed.contains(agent));
            if !skipped {
                match &entry.after {
                    Some(after)
                        if entry.before.is_none()
                            && is_free(&entry.path)
                            // Sorted: a file declared below another follows it.
                            && !run.last().is_some_and(|(_, last, _): &(usize, &Entry, _)| {
                                entry.path.starts_with(&last.path)
                            }) =>
                    {
                        run.push((i, entry, after));
                    }
                    // Order matters around anything that is already there.
                    _ => break,
                }
            }
            self.seen = i + 1;
            if run.len() == max {
                break;
            }
        }
        if run.len() < min {
            return Ok(());
        }

        let mut staged = Vec::with_capacity(run.len());
        for (i, entry, after) in run {
            self.new_dirs.extend(
                entry
                    .path
                    .ancestors()
                    .skip(1)
                    .take_while(|dir| is_free(dir))
                    .map(Path::to_path_buf),
            );
            let record = next.files.get(entry.path.to_string_lossy().as_ref());
            let Ok(change) = Effect::replace(&entry.path)
                .and_then(|effect| pending.stage(i, &entry.path, effect, record, None))
            else {
                break;
            };
            interrupt_sync("staged");
            staged.push((i, entry, after, change));
        }
        let written = in_parallel(&staged, |(_, entry, after, change)| {
            change.temporary().is_some_and(|tmp| {
                write_temporary(
                    &entry.path,
                    tmp,
                    after,
                    entry.private,
                    entry.executable,
                    None,
                )
                .is_ok()
            })
        });
        // From the first failure on, give the space back and let the loop try.
        let good = written.iter().take_while(|ok| **ok).count();
        for (_, entry, _, change) in staged.drain(good..).rev() {
            self.cancel(&change, &entry.path)?;
        }
        self.changes
            .extend(staged.into_iter().map(|(i, _, _, change)| (i, change)));
        Ok(())
    }

    /// The prepared change of the entry at `index`, to finish or cancel.
    pub(super) fn take(&mut self, index: usize) -> Option<Staged> {
        self.changes.remove(&index)
    }

    /// Cancel a change that was not renamed, with the directories that only
    /// exist because a batch prepared it.
    pub(super) fn cancel(&mut self, change: &Staged, path: &Path) -> Result<(), MusterError> {
        change.cancel(self.confine)?;
        for dir in path.ancestors().skip(1) {
            // Fails (and stops) when the directory still holds anything.
            if !self.new_dirs.contains(dir) || crate::platform::fs::remove_dir(dir).is_err() {
                break;
            }
            self.new_dirs.remove(dir);
        }
        Ok(())
    }
}

/// Whether nothing exists at `path`, not even a dangling symlink.
fn is_free(path: &Path) -> bool {
    crate::platform::fs::symlink_metadata(path)
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn limits() -> (usize, usize) {
    #[cfg(debug_assertions)]
    if let Some(size) = crate::platform::env::var("MUSTER_TEST_SYNC_BATCH")
        .ok()
        .and_then(|size| size.parse().ok())
    {
        return (1, size);
    }
    (MIN_FILES, MAX_FILES)
}

/// Run `work` on every item with up to [`WORKERS`] threads; its answers, in order.
fn in_parallel<T: Sync>(items: &[T], work: impl Fn(&T) -> bool + Sync) -> Vec<bool> {
    let done: Vec<AtomicBool> = items.iter().map(|_| AtomicBool::new(false)).collect();
    let next = AtomicUsize::new(0);
    let worker = || {
        while let Some((item, done)) = {
            let i = next.fetch_add(1, Ordering::Relaxed);
            items.get(i).zip(done.get(i))
        } {
            done.store(work(item), Ordering::Release);
        }
    };
    #[cfg(feature = "native")]
    std::thread::scope(|scope| {
        for _ in 1..WORKERS.min(items.len()) {
            // Without another thread, the ones there are do all the work.
            if std::thread::Builder::new()
                .spawn_scoped(scope, worker)
                .is_err()
            {
                break;
            }
        }
        worker();
    });
    #[cfg(not(feature = "native"))]
    worker();
    done.into_iter().map(AtomicBool::into_inner).collect()
}

/// In debug builds, fail `step` for the paths a test asks for.
pub(super) fn fail_point(step: &str, path: &Path) -> std::io::Result<()> {
    #[cfg(debug_assertions)]
    if crate::platform::env::var("MUSTER_TEST_SYNC_FAIL").is_ok_and(|wanted| {
        wanted
            .split_once(' ')
            .is_some_and(|(at, end)| at == step && path.ends_with(end))
    }) {
        return Err(std::io::Error::other(format!("injected {step} failure")));
    }
    let _ = (step, path);
    Ok(())
}

/// In debug builds, append `step` and `path` to a log that tests read.
pub(super) fn trace(step: &str, path: &Path) {
    #[cfg(all(debug_assertions, feature = "native"))]
    if let Some(log) = crate::platform::env::var_os("MUSTER_TEST_SYNC_TRACE") {
        use std::io::Write;
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log);
        if let Ok(mut file) = file {
            let _ = file.write_all(format!("{step} {}\n", path.display()).as_bytes());
        }
    }
    let _ = (step, path);
}
