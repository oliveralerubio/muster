//! The two managed files an agent also uses for its own state, and saves while
//! it runs: `~/.claude.json` and `~/.codex/config.toml`.
//!
//! Muster owns a few keys in them, so only those keys decide whether the file
//! still is as Muster left it. The converged stat cache compares nothing but the
//! file's existence and mode; `<state>/agent-files.json`, written by every full
//! global plan, says what the owned keys must hold.
//!
//! - Only a digest of those values is stored (they can hold credentials).
//! - Whatever does not depend on owned keys alone is compared whole: a file in
//!   another agent version's layout, or Codex's while Muster has hooks to trust.
//! - No usable entry means "changed": the next command computes a full plan.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::store::Record;
use super::{ownership, read_optional, Entry, Roots};
use crate::adapters::{self, FileFormat};
use crate::context::Context;
use crate::platform::fs;

/// Agent id and path below the home directory.
const FILES: [(&str, &str); 2] = [("claude", ".claude.json"), ("codex", ".codex/config.toml")];
const CACHE_FILE: &str = "agent-files.json";

/// Whether the agent saves `path` on its own.
pub(super) fn is_agent_file(path: &Path) -> bool {
    FILES.iter().any(|(_, file)| path.ends_with(file))
        && Roots::from_env()
            .is_ok_and(|roots| FILES.iter().any(|(_, file)| roots.home.join(file) == path))
}

/// Owned keys as adapters write them: entries of these tables are set one by
/// one, any other table is replaced whole.
fn written_keys(owned: &[Vec<String>]) -> Vec<Vec<String>> {
    const MERGED: [&str; 4] = ["mcpServers", "mcp_servers", "model_providers", "features"];
    let mut keys: Vec<Vec<String>> = owned
        .iter()
        .map(|key| match key.first() {
            Some(root) if !MERGED.contains(&root.as_str()) => vec![root.clone()],
            _ => key.clone(),
        })
        .collect();
    keys.dedup();
    keys
}

/// Whether `text`, read from `path`, holds the owned keys exactly as `record`
/// does. Always false for files only the user and Muster edit, and for a private
/// file its agent saved readable by others: the next sync has to close it.
pub(super) fn keeps_owned(path: &Path, record: &Record, text: &str) -> bool {
    let keys = written_keys(&record.owned);
    is_agent_file(path)
        && !(record.private && readable_by_others(path))
        && ownership::values(record.format, text, &keys).is_some_and(|now| {
            record
                .load_contents()
                .is_ok_and(|then| ownership::values(record.format, &then, &keys) == Some(now))
        })
}

#[cfg(unix)]
fn readable_by_others(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o077 != 0)
}

#[cfg(not(unix))]
fn readable_by_others(_path: &Path) -> bool {
    false
}

/// Identity of a file version. `None` when it cannot prove that the file was
/// not written again: not a regular file, or modified a moment ago.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Stamp {
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    #[cfg(all(unix, feature = "native"))]
    fn read(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs() as i64;
        // Two seconds cover file systems with coarse times.
        let settled = meta.mtime().max(meta.ctime()) < now - 2;
        (meta.is_file() && settled).then(|| Self {
            inode: meta.ino(),
            size: meta.size(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(not(all(unix, feature = "native")))]
    fn read(_path: &Path) -> Option<Self> {
        None
    }
}

/// Stamps of [`FILES`], in that order, taken before a plan reads them.
pub(super) struct Stamps(Vec<(PathBuf, Option<Stamp>)>);

impl Stamps {
    pub(super) fn take(roots: &Roots) -> Self {
        let paths = FILES.iter().map(|(_, file)| roots.home.join(file));
        Self(
            paths
                .map(|p| {
                    let stamp = Stamp::read(&p);
                    (p, stamp)
                })
                .collect(),
        )
    }
}

/// What a file must hold for the last full plan to find nothing to do in it.
#[derive(Serialize, Deserialize)]
struct Expected {
    /// The file version that plan read, when it was already right.
    stamp: Option<Stamp>,
    format: FileFormat,
    /// Keys the digest covers; empty: the whole file.
    keys: Vec<Vec<String>>,
    /// `None`: nothing satisfies it.
    digest: Option<String>,
}

impl Expected {
    fn digest(format: FileFormat, keys: &[Vec<String>], text: Option<&str>) -> Option<String> {
        let Some(text) = text else {
            return Some("absent".into());
        };
        if keys.is_empty() {
            return Some(crate::hash::sha256_hex(text.as_bytes()));
        }
        let mut values = ownership::values(format, text, keys)?;
        values.sort_all_objects();
        Some(crate::hash::sha256_hex(values.to_string().as_bytes()))
    }

    fn holds(&self, path: &Path) -> bool {
        if self.stamp.is_some() && self.stamp == Stamp::read(path) {
            return true;
        }
        self.digest.is_some()
            && read_optional(path).is_ok_and(|text| {
                Self::digest(self.format, &self.keys, text.as_deref()) == self.digest
            })
    }
}

#[derive(Serialize, Deserialize)]
struct Cache {
    config_dir: PathBuf,
    files: BTreeMap<PathBuf, Expected>,
}

/// Record what a full global plan wants in the agents' files. Best effort: with
/// no record the next command computes a full plan.
pub(super) fn remember(
    ctx: &Context,
    entries: &BTreeMap<PathBuf, Entry>,
    agents: &BTreeMap<&'static str, Option<String>>,
    codex_hooks: bool,
    stamps: Stamps,
) {
    let mut files = BTreeMap::new();
    for ((agent, _), (path, stamp)) in FILES.iter().zip(stamps.0) {
        if !agents.contains_key(agent) {
            continue;
        }
        let expected = match entries.get(&path) {
            Some(entry) => {
                let whole = !entry.managed
                    || entry.agents != [*agent]
                    || (*agent == "codex" && codex_hooks)
                    || adapters::find(agent)
                        .is_none_or(|a| adapters::definitions::layout(a).is_some());
                let keys = if whole {
                    Vec::new()
                } else {
                    written_keys(&entry.owned)
                };
                let digest =
                    |text: &Option<String>| Expected::digest(entry.format, &keys, text.as_deref());
                let wanted = digest(&entry.after);
                Expected {
                    stamp: stamp.filter(|_| wanted.is_some() && digest(&entry.before) == wanted),
                    format: entry.format,
                    digest: wanted,
                    keys,
                }
            }
            // Its agent failed: nobody knows.
            None => Expected {
                stamp: None,
                format: FileFormat::Text,
                keys: Vec::new(),
                digest: None,
            },
        };
        files.insert(path, expected);
    }
    let path = ctx.state_dir.join(CACHE_FILE);
    let cache = Cache {
        config_dir: ctx.config_dir.clone(),
        files,
    };
    if serde_json::to_string(&cache)
        .ok()
        .and_then(|text| write(&path, &text).ok())
        .is_none()
    {
        // A record of an earlier plan must not speak for this one.
        let _ = fs::remove_file(&path);
    }
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", crate::platform::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    drop(file);
    fs::rename(&tmp, path)
}

/// Whether the agents' files still hold what the last full plan wanted.
pub(super) fn unchanged(ctx: &Context) -> bool {
    fs::read_to_string(ctx.state_dir.join(CACHE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Cache>(&text).ok())
        .is_some_and(|cache| {
            cache.config_dir == ctx.config_dir
                && cache.files.iter().all(|(path, file)| file.holds(path))
        })
}

/// `record`'s owned keys inside what the agent's file holds now, for a rollback:
/// everything else in the file is the agent's. `None`: restore the whole file.
pub(super) fn restored(path: &Path, record: &Record, current: Option<&Record>) -> Option<String> {
    if !is_agent_file(path) {
        return None;
    }
    let now = read_optional(path).ok()??;
    let gone: Vec<Vec<String>> = current
        .map(|current| current.owned.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|key| !record.owned.contains(key))
        .collect();
    let now = ownership::prune(record.format, &now, &gone);
    if keeps_owned(path, record, &now) {
        return Some(now);
    }
    let then = record.load_contents().ok()?;
    ownership::graft(record.format, &then, &now, &written_keys(&record.owned))
}
