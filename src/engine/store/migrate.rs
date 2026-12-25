//! Generations written before the shared blob store (Muster 0.2.16 and older)
//! keep a copy of every managed file in `generations/<n>/files`. Each sync
//! moves some of them to `generation-blobs`, the layout [`Pending::commit`]
//! writes, until none is left.
//!
//! These are rollback points, so the order never leaves one that cannot be
//! loaded: every blob is on disk and read back before `generation.json` names
//! it, and a copy is removed only once the published `generation.json` no
//! longer does. A generation that cannot be read in full is left exactly as it
//! is, and none is ever removed. `backup/` keeps its own files, as in new
//! generations.
//!
//! [`Pending::commit`]: super::Pending::commit

use std::collections::{BTreeMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::{create_private_dir, numbers, root, write_private, DiskGeneration, BLOBS, META};
use crate::engine::interrupt_sync;
use crate::hash::sha256_hex;
use crate::platform::fs;
use crate::platform::time::Instant;

/// Highest generation already looked at, so a finished machine (or a damaged
/// generation) costs later syncs nothing.
const CURSOR: &str = "generations-migrated";

/// Why a generation was not finished.
enum Stop {
    /// Out of time: the next sync continues with the same generation.
    Time,
    /// This generation stays as it is; the others go on.
    Generation(String),
    /// Nothing more can be written now: the next sync tries again.
    Run(String),
}

/// Migrates generations, oldest first, for about `budget`. The newest one is
/// skipped: commands that take no lock may be reading it. Callers hold the
/// mutation lock. Never fails; returns notes for the verbose output.
pub(in crate::engine) fn run(state_dir: &Path, budget: Duration) -> Vec<String> {
    let mut notes = Vec::new();
    let numbers = numbers(state_dir).unwrap_or_default();
    let Some((_, older)) = numbers.split_last() else {
        return notes;
    };
    let cursor = state_dir.join(CURSOR);
    let start = fs::read_to_string(&cursor)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let mut reached = start;
    let mut pass = Pass {
        state_dir,
        blobs: state_dir.join(BLOBS),
        budget,
        deadline: Instant::now() + budget,
        intact: HashSet::new(),
    };
    for &n in older.iter().filter(|n| **n > start) {
        if reached > start && Instant::now() >= pass.deadline {
            break;
        }
        match pass.generation(&root(state_dir).join(n.to_string())) {
            Ok(()) => {}
            Err(Stop::Generation(why)) => {
                notes.push(format!("generation {n} keeps its own file copies: {why}"));
            }
            Err(Stop::Time) => break,
            Err(Stop::Run(why)) => {
                notes.push(format!("old generations were not migrated further: {why}"));
                break;
            }
        }
        reached = n;
    }
    if reached > start {
        interrupt_sync("migrate-before-cursor");
        let partial = cursor.with_extension("partial");
        let saved = write_private(&partial, &reached.to_string())
            .map_err(|e| e.to_string())
            .and_then(|()| fs::rename(&partial, &cursor).map_err(|e| e.to_string()));
        if let Err(why) = saved {
            notes.push(format!("old generations will be checked again: {why}"));
        }
    }
    notes
}

struct Pass<'a> {
    state_dir: &'a Path,
    blobs: PathBuf,
    budget: Duration,
    deadline: Instant,
    /// Blobs this pass read back and flushed.
    intact: HashSet<String>,
}

impl Pass<'_> {
    fn generation(&mut self, dir: &Path) -> Result<(), Stop> {
        let copies = dir.join("files");
        if !is_real(dir, fs::FileType::is_dir) || !is_real(&copies, fs::FileType::is_dir) {
            return Ok(());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(&copies).map_err(|e| leave(&copies, &e))? {
            let entry = entry.map_err(|e| leave(&copies, &e))?;
            names.extend(entry.file_name().into_string());
        }
        // The current layout leaves `files/` empty.
        if names.is_empty() {
            return Ok(());
        }

        let meta_path = dir.join(META);
        let text = fs::read_to_string(&meta_path).map_err(|e| leave(&meta_path, &e))?;
        let corrupt = |e: serde_json::Error| Stop::Generation(format!("corrupt metadata: {e}"));
        let disk: DiskGeneration = serde_json::from_str(&text).map_err(corrupt)?;
        // Edited as plain JSON so nothing else in it changes.
        let mut meta: Value = serde_json::from_str(&text).map_err(corrupt)?;

        // Read every copy before writing anything: one that rollback could not
        // load leaves the whole generation alone.
        let mut hashes: BTreeMap<String, (String, usize)> = BTreeMap::new();
        for record in disk.files.values() {
            let Some(name) = copy_name(&record.snapshot) else {
                if record.snapshot.starts_with(&format!("../../{BLOBS}/")) {
                    continue;
                }
                return Err(Stop::Generation("unknown snapshot path".into()));
            };
            if !hashes.contains_key(name) {
                let bytes = read_copy(&copies.join(name))?;
                hashes.insert(name.to_string(), (sha256_hex(&bytes), bytes.len()));
            }
            let (hash, len) = &hashes[name];
            if record.sha256.as_ref().is_some_and(|h| h != hash)
                || record.len.is_some_and(|l| l != *len)
            {
                return Err(Stop::Generation(format!("files/{name} was modified")));
            }
        }
        if hashes.is_empty() {
            return self.drop_leftovers(dir, &copies, &names);
        }

        create_private_dir(&self.blobs).map_err(|e| Stop::Run(e.to_string()))?;
        let added = self.store_blobs(&copies, &hashes)?;
        self.flush_blob_names()?;

        for record in meta["files"]
            .as_object_mut()
            .into_iter()
            .flat_map(|files| files.values_mut())
        {
            let Some((hash, len)) = record["snapshot"]
                .as_str()
                .and_then(copy_name)
                .and_then(|name| hashes.get(name))
            else {
                continue;
            };
            record["snapshot"] = format!("../../{BLOBS}/{hash}").into();
            record["sha256"] = hash.as_str().into();
            record["len"] = (*len).into();
        }
        let text = meta.to_string();
        if serde_json::from_str::<Value>(&text).ok().as_ref() != Some(&meta) {
            return Err(Stop::Generation("metadata does not round-trip".into()));
        }
        let partial = dir.join(format!("{META}.migrating"));
        write_checked(&partial, text.as_bytes())
            .and_then(|()| {
                interrupt_sync("migrate-metadata-written");
                fs::rename(&partial, &meta_path)
            })
            .map_err(|e| {
                let _ = fs::remove_file(&partial);
                self.take_back(&added);
                leave(&meta_path, &e)
            })?;
        sync_dir(dir).map_err(|e| leave(dir, &e))?;
        interrupt_sync("migrate-metadata-published");

        for name in hashes.keys() {
            let copy = copies.join(name);
            fs::remove_file(&copy).map_err(|e| leave(&copy, &e))?;
            interrupt_sync("migrate-copy-removed");
        }
        Ok(())
    }

    /// Makes sure a flushed blob with the exact bytes of every copy exists.
    /// Returns the ones that did not exist before.
    fn store_blobs(
        &mut self,
        copies: &Path,
        hashes: &BTreeMap<String, (String, usize)>,
    ) -> Result<Vec<String>, Stop> {
        let missing: Vec<_> = hashes
            .iter()
            .filter(|(_, (hash, _))| !self.is_intact(hash))
            .collect();
        // Reading a large generation may use up the whole budget: writing still
        // gets half of it and at least one blob, so every pass moves forward.
        let deadline = self.deadline.max(Instant::now() + self.budget / 2);
        let mut added = Vec::new();
        for (i, (name, (hash, _))) in missing.into_iter().enumerate() {
            if self.intact.contains(hash) {
                continue; // The same bytes under another name.
            }
            if i > 0 && Instant::now() >= deadline {
                return Err(Stop::Time);
            }
            let bytes = read_copy(&copies.join(name))?;
            if sha256_hex(&bytes) != *hash {
                return Err(Stop::Generation(format!("files/{name} is changing")));
            }
            let blob = self.blobs.join(hash);
            // A damaged blob may belong to other generations: it is replaced,
            // but not taken back below.
            let new = fs::symlink_metadata(&blob).is_err();
            // One fixed name: a pass that was killed leaves at most this file,
            // and the next one reuses it.
            let partial = self.blobs.join(".migrating");
            let stored = write_checked(&partial, &bytes).and_then(|()| {
                interrupt_sync("migrate-blob-written");
                fs::rename(&partial, &blob)
            });
            if let Err(e) = stored {
                let _ = fs::remove_file(&partial);
                self.take_back(&added);
                return Err(Stop::Run(format!("{}: {e}", blob.display())));
            }
            interrupt_sync("migrate-blob-published");
            if new {
                added.push(hash.clone());
            }
            self.intact.insert(hash.clone());
        }
        Ok(added)
    }

    /// Gives back the space of blobs no metadata names yet (the disk may be
    /// full).
    fn take_back(&mut self, added: &[String]) {
        for hash in added {
            self.intact.remove(hash);
            let _ = fs::remove_file(self.blobs.join(hash));
        }
    }

    /// Whether the blob holds the bytes its name promises, flushed to disk
    /// (`commit` does not flush the ones it writes).
    fn is_intact(&mut self, hash: &str) -> bool {
        if self.intact.contains(hash) {
            return true;
        }
        let blob = self.blobs.join(hash);
        let intact = is_real(&blob, fs::FileType::is_file)
            && fs::read(&blob).is_ok_and(|bytes| sha256_hex(&bytes) == hash)
            && flush_private(&blob).is_ok();
        if intact {
            self.intact.insert(hash.to_string());
        }
        intact
    }

    fn flush_blob_names(&self) -> Result<(), Stop> {
        sync_dir(&self.blobs)
            .and_then(|()| sync_dir(self.state_dir))
            .map_err(|e| Stop::Run(format!("{}: {e}", self.blobs.display())))
    }

    /// A pass stopped between publishing the metadata and removing the copies.
    /// Only copies whose bytes are in a blob go.
    fn drop_leftovers(&mut self, dir: &Path, copies: &Path, names: &[String]) -> Result<(), Stop> {
        let mut stored = Vec::new();
        for name in names {
            let copy = copies.join(name);
            if copy_name(&format!("files/{name}")).is_some()
                && self.is_intact(&sha256_hex(&read_copy(&copy)?))
            {
                stored.push(copy);
            }
        }
        if stored.is_empty() {
            return Ok(());
        }
        self.flush_blob_names()?;
        sync_dir(dir).map_err(|e| leave(dir, &e))?;
        for copy in stored {
            fs::remove_file(&copy).map_err(|e| leave(&copy, &e))?;
            interrupt_sync("migrate-copy-removed");
        }
        Ok(())
    }
}

/// `<i>` of a `files/<i>` snapshot; never a path that leaves the generation.
fn copy_name(snapshot: &str) -> Option<&str> {
    snapshot
        .strip_prefix("files/")
        .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
}

/// Bytes of a copy, only when a rollback could load them (UTF-8).
fn read_copy(path: &Path) -> Result<Vec<u8>, Stop> {
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(Stop::Generation(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    fs::read_to_string(path)
        .map(String::into_bytes)
        .map_err(|e| leave(path, &e))
}

/// An error in one generation leaves it alone; a full disk stops the pass.
fn leave(path: &Path, e: &std::io::Error) -> Stop {
    let why = format!("{}: {e}", path.display());
    match e.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Stop::Run(why),
        _ => Stop::Generation(why),
    }
}

fn is_real(path: &Path, kind: fn(&fs::FileType) -> bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| kind(&m.file_type()))
}

/// Writes a new 0600 file, flushes it and reads it back.
fn write_checked(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if fs::read(path)? != bytes {
        return Err(std::io::Error::other("read back different bytes"));
    }
    Ok(())
}

fn flush_private(path: &Path) -> std::io::Result<()> {
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Setting the same mode would still dirty the inode.
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    file.sync_all()
}

/// Flushes the names in `dir`, so a rename survives a power cut.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
