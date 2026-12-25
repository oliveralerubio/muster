//! The two managed files an agent also uses for its own state, and saves while
//! it runs: `~/.claude.json` and `~/.codex/config.toml`.
//!
//! Muster owns a few keys in them, and any save used to switch the converged
//! stat cache off. The cache now compares only the existence and mode of these
//! files; `<state>/agent-files.json`, written by every full global plan, says
//! what the owned keys must hold.
//!
//! This only decides whether a full plan is needed. A full plan compares the
//! whole file, reports drift and records it as it always did.
//!
//! - Only a digest of the owned values is stored (they can hold credentials).
//! - The whole file is compared when owned keys alone do not decide: another
//!   agent version's layout, Codex's file while Muster has hooks to trust, and
//!   drift that no sync has recorded yet, so that it keeps being looked at.
//! - No usable entry means "changed": the next command computes a full plan.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{ownership, read_optional, store, Entry, Roots};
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
    /// Digest of the whole file when that plan reported drift in it: no later
    /// save goes unnoticed until a sync records the drift.
    drifted: Option<String>,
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

    fn holds(&self, path: &Path, drift_recorded: bool) -> bool {
        if self.stamp.is_some() && self.stamp == Stamp::read(path) {
            return true;
        }
        let (keys, digest) = match &self.drifted {
            Some(whole) if !drift_recorded => (&[][..], Some(whole)),
            _ => (&self.keys[..], self.digest.as_ref()),
        };
        digest.is_some()
            && read_optional(path).is_ok_and(|text| {
                Self::digest(self.format, keys, text.as_deref()).as_ref() == digest
            })
    }
}

#[derive(Serialize, Deserialize)]
struct Cache {
    config_dir: PathBuf,
    /// The generation that plan compared with.
    generation: Option<u64>,
    files: BTreeMap<PathBuf, Expected>,
}

/// Record what a full global plan wants in the agents' files. Best effort: with
/// no record the next command computes a full plan.
pub(super) fn remember(
    ctx: &Context,
    generation: Option<u64>,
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
                    drifted: entry
                        .drift
                        .then(|| Expected::digest(entry.format, &[], entry.after.as_deref()))
                        .flatten(),
                    keys,
                }
            }
            // Its agent failed: nobody knows.
            None => Expected {
                stamp: None,
                format: FileFormat::Text,
                keys: Vec::new(),
                digest: None,
                drifted: None,
            },
        };
        files.insert(path, expected);
    }
    let path = ctx.state_dir.join(CACHE_FILE);
    let cache = Cache {
        config_dir: ctx.config_dir.clone(),
        generation,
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
            // A sync records drift in a new generation.
            let recorded = store::numbers(&ctx.state_dir)
                .is_ok_and(|numbers| numbers.last().copied() != cache.generation);
            cache.config_dir == ctx.config_dir
                && cache
                    .files
                    .iter()
                    .all(|(path, file)| file.holds(path, recorded))
        })
}
