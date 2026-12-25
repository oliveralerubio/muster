//! The two managed files an agent also uses for its own state, and saves while
//! it runs: `~/.claude.json` and `~/.codex/config.toml`.
//!
//! Muster owns a few keys in them, and any save used to switch the converged
//! stat cache off. The cache now also stores a digest of those keys, and a
//! regular file saved since then with the same mode is still converged when it
//! holds the same values. The digests are part of the cached answer: they are
//! written with it and never without it.
//!
//! This only decides whether a full plan is needed. A full plan compares the
//! whole file, reports drift and records it as it always did.
//!
//! A file gets no digest, so that any save leads to a full plan, when its owned
//! keys alone do not tell what a plan would write: another agent version's
//! layout, `[agents.settings.codex]` (a plan replaces whole tables, also empty
//! ones), Codex hooks to trust, or a file several agents share.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ownership, read_optional, Entry, Roots};
use crate::adapters::{self, FileFormat};

/// What the owned keys of one file must hold.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct OwnedKeys {
    path: PathBuf,
    format: FileFormat,
    keys: Vec<Vec<String>>,
    /// Never the values: they can hold credentials.
    sha256: String,
}

impl OwnedKeys {
    pub(super) fn is_for(&self, path: &Path) -> bool {
        self.path == path
    }

    pub(super) fn hold(&self) -> bool {
        read_optional(&self.path)
            .ok()
            .flatten()
            .and_then(|text| digest(self.format, &text, &self.keys))
            .is_some_and(|sha256| sha256 == self.sha256)
    }
}

/// `None` unless every key is there, in a form a plan accepts: Codex's servers
/// have to be a table, not an inline one with the same values.
fn digest(format: FileFormat, text: &str, keys: &[Vec<String>]) -> Option<String> {
    if format == FileFormat::Toml {
        let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
        if doc.get("mcp_servers").is_some_and(|item| !item.is_table()) {
            return None;
        }
    }
    let mut values = Value::Array(ownership::values(format, text, keys)?);
    values.sort_all_objects();
    Some(crate::hash::sha256_hex(values.to_string().as_bytes()))
}

/// The digests a global plan of every agent leaves for the stat cache.
/// `only_owned_keys`: whether those keys are all that `agent` gets from Muster.
pub(super) fn owned_keys(
    roots: &Roots,
    entries: &BTreeMap<PathBuf, Entry>,
    only_owned_keys: impl Fn(&str) -> bool,
) -> Vec<OwnedKeys> {
    [("claude", ".claude.json"), ("codex", ".codex/config.toml")]
        .into_iter()
        .filter_map(|(agent, file)| {
            let path = roots.home.join(file);
            let entry = entries.get(&path)?;
            let clear = entry.managed
                && entry.agents == [agent]
                && !entry.owned.is_empty()
                && adapters::definitions::layout(adapters::find(agent)?).is_none()
                && only_owned_keys(agent);
            let after = entry.after.as_deref().filter(|_| clear)?;
            Some(OwnedKeys {
                sha256: digest(entry.format, after, &entry.owned)?,
                format: entry.format,
                keys: entry.owned.clone(),
                path,
            })
        })
        .collect()
}
