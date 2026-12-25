//! Generations written before the shared blob store (Muster 0.2.16 and older)
//! keep a copy of every managed file in `generations/<n>/files`. Each sync
//! replaces some of those copies with hard links to one shared file with the
//! same bytes, `generation-blobs/<sha256>`, until none is left.
//!
//! Only names change. `generation.json` and every path in it stay as they are,
//! and no byte of a snapshot is ever written: at any moment `files/<i>` is
//! either the copy or a link to identical bytes, for every Muster version. A
//! copy that cannot be shared for any reason stays where it is.
//!
//! Links are safe because no version writes to a snapshot once its generation
//! is published, and blobs are created under another name and renamed.

use std::io::{Error, ErrorKind, Result};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{create_private_dir, numbers, root, write_private, BLOBS};
use crate::engine::interrupt_sync;
use crate::hash::sha256_hex;
use crate::platform::fs;
use crate::platform::time::Instant;

/// Highest generation already gone through, so a finished machine (or a copy
/// that cannot be shared) costs later syncs nothing.
const CURSOR: &str = "generations-shared";
/// The link that is about to replace a copy.
const LINK: &str = ".sharing";

/// Shares copies, oldest generation first, for about `budget`. Callers hold the
/// mutation lock. Never fails; returns notes for the verbose output.
pub(in crate::engine) fn run(state_dir: &Path, budget: Duration) -> Vec<String> {
    let deadline = Instant::now() + budget;
    let mut notes = Vec::new();
    let cursor = state_dir.join(CURSOR);
    let start = fs::read_to_string(&cursor)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let mut pending = numbers(state_dir).unwrap_or_default();
    pending.retain(|n| *n > start);
    if pending.is_empty() {
        return notes;
    }
    let mut pass = match Pass::new(state_dir, &cursor, start, deadline) {
        Ok(pass) => pass,
        Err(e) => {
            notes.push(format!("old generations keep their file copies: {e}"));
            return notes;
        }
    };
    let mut reached = start;
    for n in pending {
        if reached > start && Instant::now() >= deadline {
            break;
        }
        let copies = root(state_dir).join(n.to_string()).join("files");
        match pass.generation(&copies, &mut notes) {
            Ok(true) => reached = n,
            Ok(false) => break,
            Err(e) => {
                notes.push(format!("old generations are shared later: {e}"));
                break;
            }
        }
    }
    if reached > start {
        interrupt_sync("share-before-cursor");
        if let Err(e) = save(&cursor, reached) {
            notes.push(format!("old generations will be checked again: {e}"));
        }
    }
    notes
}

fn save(cursor: &Path, n: u64) -> Result<()> {
    let partial = cursor.with_extension("partial");
    // Never written through: whatever has this name may share its bytes.
    remove(&partial)?;
    write_private(&partial, &n.to_string()).map_err(|e| Error::other(e.to_string()))?;
    fs::rename(&partial, cursor)
}

struct Pass {
    blobs: PathBuf,
    /// The user Muster runs as.
    uid: u32,
    deadline: Instant,
    /// Copies read so far: every pass shares at least one.
    read: usize,
}

impl Pass {
    /// Fails, before any copy is read, where hard links do not work.
    fn new(state_dir: &Path, cursor: &Path, start: u64, deadline: Instant) -> Result<Self> {
        save(cursor, start)?;
        let probe = cursor.with_extension("probe");
        remove(&probe)?;
        fs::hard_link(cursor, &probe)?;
        remove(&probe)?;
        let blobs = state_dir.join(BLOBS);
        create_private_dir(&blobs).map_err(|e| Error::other(e.to_string()))?;
        Ok(Self {
            blobs,
            uid: fs::symlink_metadata(cursor)?.uid(),
            deadline,
            read: 0,
        })
    }

    /// Whether every copy in `copies` was gone through. Fails only when no
    /// other copy can be shared now either.
    fn generation(&mut self, copies: &Path, notes: &mut Vec<String>) -> Result<bool> {
        let link = copies.join(LINK);
        let entries = match fs::symlink_metadata(copies) {
            Ok(meta) if meta.is_dir() => fs::read_dir(copies),
            _ => return Ok(true),
        };
        // Left by a pass that was killed. It goes first: a copy with another
        // name counts as shared below.
        let cleared = remove(&link);
        let mut kept = None;
        match entries.and_then(|entries| cleared.map(|()| entries)) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let copy = entry.path();
                    let numbered = name
                        .to_str()
                        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
                    let Ok(meta) = fs::symlink_metadata(&copy) else {
                        continue;
                    };
                    // Any other name means it is shared already.
                    if !numbered || !meta.is_file() || meta.nlink() > 1 {
                        continue;
                    }
                    if self.read > 0 && Instant::now() >= self.deadline {
                        return Ok(false);
                    }
                    self.read += 1;
                    if let Err(e) = self.share(&copy, &meta, &link) {
                        remove(&link)?;
                        if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) {
                            return Err(e);
                        }
                        kept = Some(format!("{}: {e}", copy.display()));
                    }
                }
            }
            Err(e) => kept = Some(format!("{}: {e}", copies.display())),
        }
        notes.extend(kept.map(|why| format!("a file copy was kept: {why}")));
        Ok(true)
    }

    /// Replaces `copy` with a link to the blob that has its bytes, or makes it
    /// that blob when there is none.
    fn share(&mut self, copy: &Path, meta: &fs::Metadata, link: &Path) -> Result<()> {
        if meta.mode() & 0o7777 != 0o600 || meta.uid() != self.uid {
            return Err(Error::other("not a private file of this user"));
        }
        let bytes = fs::read(copy)?;
        let blob = self.blobs.join(sha256_hex(&bytes));
        let shared = match fs::symlink_metadata(&blob) {
            Ok(shared) => shared,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                flush(copy)?;
                fs::hard_link(copy, &blob)?;
                interrupt_sync("share-blob-linked");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if !shared.is_file()
            || (shared.mode(), shared.uid(), shared.gid()) != (meta.mode(), meta.uid(), meta.gid())
        {
            return Err(Error::other("the shared file has another owner or mode"));
        }
        // `commit` does not flush the blobs it writes, and this copy may be the
        // only one that reached the disk. Links are made only after a flush, so
        // a blob that has any needs no other.
        if shared.nlink() == 1 {
            flush(&blob)?;
        }
        fs::hard_link(&blob, link)?;
        interrupt_sync("share-link-made");
        // Read through the name that is about to replace the copy.
        if fs::read(link)? != bytes {
            return Err(Error::other("the shared file is damaged"));
        }
        fs::rename(link, copy)?;
        interrupt_sync("share-copy-replaced");
        Ok(())
    }
}

fn flush(path: &Path) -> Result<()> {
    fs::File::open(path)?.sync_all()
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
