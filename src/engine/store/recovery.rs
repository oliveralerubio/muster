//! A sync records each change before it can touch its destination. The journal
//! stays beside the candidate generation until the generation is published.

use crate::platform::fs;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::{create_private_dir, io_error, numbers, root, write_private};
use super::{Approved, DiskBackup, Pending, Record, State};
use crate::engine::{check_symlinks, Roots};
use crate::errors::MusterError;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

const APPLYING: &str = ".applying";

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct FileId {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: std::time::SystemTime,
}

impl FileId {
    #[cfg(unix)]
    fn of(metadata: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(not(unix))]
    fn of(metadata: &fs::Metadata) -> Option<Self> {
        Some(Self {
            created: metadata.created().ok()?,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct ApprovalUpdate {
    #[serde(default)]
    roots: Option<Roots>,
    target: String,
    approved: Approved,
}

#[derive(Serialize, Deserialize)]
pub(in crate::engine) enum Effect {
    RecordOnly,
    Remove {
        #[cfg_attr(not(any(unix, windows)), serde(with = "utf8_os_string"))]
        destination: OsString,
    },
    Replace {
        #[cfg_attr(not(any(unix, windows)), serde(with = "utf8_os_string"))]
        destination: OsString,
        #[cfg_attr(not(any(unix, windows)), serde(with = "utf8_os_string"))]
        temporary: OsString,
    },
}

/// Serde has no `OsString` support without Unix or Windows (the WebAssembly
/// build, whose in-memory paths are always UTF-8).
#[cfg(not(any(unix, windows)))]
mod utf8_os_string {
    use std::ffi::OsString;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &OsString, serializer: S) -> Result<S::Ok, S::Error> {
        match value.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => Err(serde::ser::Error::custom("path is not UTF-8")),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<OsString, D::Error> {
        String::deserialize(deserializer).map(OsString::from)
    }
}

impl Effect {
    pub(in crate::engine) fn remove(path: &Path) -> Result<Self, MusterError> {
        let destination = crate::platform::absolute(path).map_err(|e| io_error(path, e))?;
        Ok(Self::Remove {
            destination: destination.into_os_string(),
        })
    }

    pub(in crate::engine) fn replace(path: &Path) -> Result<Self, MusterError> {
        let destination = crate::platform::absolute(path).map_err(|e| io_error(path, e))?;
        let mut bytes = [0; 8];
        getrandom::getrandom(&mut bytes)
            .map_err(|_| MusterError::Operational("cannot name a staged sync file".into()))?;
        let id = u64::from_ne_bytes(bytes);
        Ok(Self::Replace {
            temporary: destination
                .with_file_name(format!(".muster-tmp-{id:016x}"))
                .into_os_string(),
            destination: destination.into_os_string(),
        })
    }

    fn temporary(&self) -> Option<&Path> {
        match self {
            Self::Replace { temporary, .. } => Some(Path::new(temporary)),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Change {
    path: String,
    effect: Effect,
    record: Option<Record>,
    backup: Option<DiskBackup>,
    /// Directories above `path` that did not exist yet, nearest first.
    /// Cancelling removes those still empty.
    #[serde(default, skip_serializing_if = "is_zero")]
    new_parents: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

pub(in crate::engine) struct Applying {
    dir: PathBuf,
    generation: Pending,
}

impl Applying {
    pub(in crate::engine) fn begin(
        state_dir: &Path,
        target: &str,
        approved: &Approved,
    ) -> Result<Self, MusterError> {
        let number = numbers(state_dir)?.last().map_or(1, |n| n + 1);
        let dir = root(state_dir).join(format!("{number}{APPLYING}"));
        create_private_dir(state_dir)?;
        create_private_dir(&root(state_dir))?;
        // Never reuse a journal. The caller must recover under the mutation lock.
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(|e| io_error(&dir, e))?;
        create_private_dir(&dir)?;
        let generation = Pending::new(state_dir, number, dir.join("generation"))?;
        write_json(
            &dir.join("approvals.json"),
            &ApprovalUpdate {
                roots: Some(Roots::from_env()?),
                target: target.to_string(),
                approved: approved.clone(),
            },
        )?;
        create_private_dir(&dir.join("changes"))?;
        Ok(Self { dir, generation })
    }

    pub(in crate::engine) fn stage(
        &mut self,
        index: usize,
        path: &Path,
        effect: Effect,
        record: Option<&Record>,
        before: Option<&str>,
        new_parents: usize,
    ) -> Result<Staged, MusterError> {
        let backup = if let Some(before) = before {
            self.generation.backup(path, before)?;
            self.generation.backups.last().cloned()
        } else {
            None
        };
        let change = Change {
            path: path.display().to_string(),
            effect,
            record: record.cloned(),
            backup,
            new_parents,
        };
        let slot = self.dir.join("changes").join(index.to_string());
        let staged = slot.with_extension("staged");
        let writing = slot.with_extension("writing");
        write_json(&writing, &change)?;
        fs::rename(&writing, &staged).map_err(|e| io_error(&staged, e))?;
        Ok(Staged {
            slot,
            effect: change.effect,
            new_parents,
        })
    }

    /// Number of backups taken, to [`Self::forget_backups`] later ones.
    pub(in crate::engine) fn backups(&self) -> usize {
        self.generation.backups.len()
    }

    /// Drop the backups after the first `keep`: their changes were cancelled
    /// before touching anything and will be staged again or never.
    pub(in crate::engine) fn forget_backups(&mut self, keep: usize) -> Result<(), MusterError> {
        while self.generation.backups.len() > keep {
            let Some(backup) = self.generation.backups.pop() else {
                break;
            };
            let path = self.generation.dir.join(&backup.file);
            fs::remove_file(&path).map_err(|e| io_error(&path, e))?;
        }
        Ok(())
    }

    pub(in crate::engine) fn commit(self, state: &State) -> Result<u64, MusterError> {
        let number = self.generation.commit("sync", None, state)?;
        discard(&self.dir)?;
        Ok(number)
    }
}

pub(in crate::engine) struct Staged {
    slot: PathBuf,
    effect: Effect,
    new_parents: usize,
}

impl Staged {
    pub(in crate::engine) fn temporary(&self) -> Option<&Path> {
        self.effect.temporary()
    }

    pub(in crate::engine) fn ready(&self) -> Result<(), MusterError> {
        let identity = if let Some(temporary) = self.temporary() {
            let meta = fs::symlink_metadata(temporary).map_err(|e| io_error(temporary, e))?;
            FileId::of(&meta)
        } else {
            None
        };
        let writing = self.slot.with_extension("writing");
        let ready = self.slot.with_extension("ready");
        write_json(&writing, &identity)?;
        fs::rename(writing, &ready).map_err(|e| io_error(&ready, e))
    }

    pub(in crate::engine) fn complete(&self) -> Result<(), MusterError> {
        let done = self.slot.with_extension("done");
        fs::rename(self.slot.with_extension("ready"), &done).map_err(|e| io_error(&done, e))
    }

    pub(in crate::engine) fn cancel(&self, confine: Option<&Path>) -> Result<(), MusterError> {
        let ready = self.slot.with_extension("ready");
        match fs::remove_file(&ready) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(&ready, e)),
        }
        // A project directory may have been replaced with a symlink since
        // staging. Only clean up when the temporary is still confined.
        if let Some(temporary) = self
            .temporary()
            .filter(|path| check_symlinks(path, confine).is_ok())
        {
            match fs::remove_file(temporary) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(temporary, e)),
            }
            for dir in temporary.ancestors().skip(1).take(self.new_parents) {
                // Fails (and stops) when something else is in there.
                if fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
        let staged = self.slot.with_extension("staged");
        fs::remove_file(&staged).map_err(|e| io_error(&staged, e))
    }
}

/// Whether an application stopped before publishing its generation.
pub(in crate::engine) fn interrupted(state_dir: &Path) -> bool {
    fs::read_dir(root(state_dir)).is_ok_and(|dirs| {
        dirs.flatten()
            .any(|entry| entry.file_name().to_string_lossy().ends_with(APPLYING))
    })
}

pub(in crate::engine) fn recover(state_dir: &Path) -> Result<(), MusterError> {
    let generations = root(state_dir);
    let dirs = match fs::read_dir(&generations) {
        Ok(dirs) => dirs,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(&generations, e)),
    };
    for entry in dirs {
        let entry = entry.map_err(|e| io_error(&generations, e))?;
        let Some(number) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(APPLYING))
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        let latest = numbers(state_dir)?.last().copied().unwrap_or(0);
        if number <= latest {
            // Publication succeeded before the process stopped.
            discard(&entry.path())?;
        } else {
            recover_generation(state_dir, entry.path(), number, latest)?;
        }
    }
    Ok(())
}

fn recover_generation(
    state_dir: &Path,
    dir: PathBuf,
    number: u64,
    latest: u64,
) -> Result<(), MusterError> {
    let changes = dir.join("changes");
    let mut entries = match fs::read_dir(&changes) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| io_error(&changes, e))?,
        Err(e) if e.kind() == ErrorKind::NotFound => return discard(&dir),
        Err(e) => return Err(io_error(&changes, e)),
    };
    entries.retain(|path| path.extension().is_some_and(|ext| ext == "staged"));
    if entries.is_empty() {
        return discard(&dir);
    }
    let ApprovalUpdate {
        roots,
        target,
        approved,
    } = read_json(&dir.join("approvals.json"))?;
    let roots = Roots::for_state(roots.as_ref())?;
    let confine = (target != "global").then(|| Path::new(&target));
    let mut state = if latest == 0 {
        State::default()
    } else {
        super::load(state_dir, latest)?
    };
    // Last staged first: a directory empties before the change that made it.
    entries.sort_by_key(|path| {
        let slot = path.file_stem().and_then(|s| s.to_str()?.parse().ok());
        std::cmp::Reverse(slot.unwrap_or(0_usize))
    });
    // Validate the entire journal before cancelling even one staged file.
    let mut changes = Vec::with_capacity(entries.len());
    for path in entries {
        let change: Change = read_json(&path)?;
        let dest = Path::new(&change.path);
        roots.check_destination(&target, dest)?;
        if change.record.as_ref().is_some_and(|r| r.target != target) {
            return Err(super::wrong_roots());
        }
        match &change.effect {
            Effect::RecordOnly => {}
            Effect::Replace { destination, .. } | Effect::Remove { destination } => {
                if Path::new(destination) != dest {
                    return Err(super::wrong_roots());
                }
            }
        }
        if let Some(tmp) = change.effect.temporary() {
            if tmp.parent() != dest.parent()
                || !tmp
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix(".muster-tmp-"))
                    .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(super::wrong_roots());
            }
        }
        changes.push((path, change));
    }
    let mut generation = Pending::new(state_dir, number, dir.join("generation"))?;
    let mut applied = false;
    for (path, change) in changes {
        let staged = Staged {
            slot: path.with_extension(""),
            effect: change.effect,
            new_parents: change.new_parents,
        };
        if !staged.was_applied()? {
            staged.cancel(confine)?;
            continue;
        }
        match change.record {
            Some(record) => state.files.insert(change.path, record),
            None => state.files.remove(&change.path),
        };
        generation.backups.extend(change.backup);
        applied = true;
    }
    if !applied {
        return discard(&dir);
    }
    state.approved.insert(target, approved);
    Applying { dir, generation }.commit(&state)?;
    Ok(())
}

impl Staged {
    fn was_applied(&self) -> Result<bool, MusterError> {
        if !missing(&self.slot.with_extension("done"))? {
            return Ok(true);
        }
        let ready = self.slot.with_extension("ready");
        if missing(&ready)? {
            return Ok(false);
        }
        match &self.effect {
            Effect::RecordOnly => Ok(true),
            Effect::Remove { destination } => missing(Path::new(destination)),
            Effect::Replace {
                destination,
                temporary,
            } => {
                let Some(identity) = read_json::<Option<FileId>>(&ready)? else {
                    return Ok(false);
                };
                if !missing(Path::new(temporary))? {
                    return Ok(false);
                }
                let path = Path::new(destination);
                match fs::symlink_metadata(path) {
                    Ok(meta) => Ok(meta.is_file() && FileId::of(&meta) == Some(identity)),
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(io_error(path, e)),
                }
            }
        }
    }
}

fn missing(path: &Path) -> Result<bool, MusterError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(io_error(path, e)),
    }
}

fn discard(dir: &Path) -> Result<(), MusterError> {
    fs::remove_dir_all(dir).map_err(|e| io_error(dir, e))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), MusterError> {
    write_private(
        path,
        &serde_json::to_string(value).expect("sync journal serializes"),
    )
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, MusterError> {
    let bytes = fs::read(path).map_err(|e| io_error(path, e))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| MusterError::Operational(format!("{}: corrupt sync journal", path.display())))
}
