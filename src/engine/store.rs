//! Generations in local state: `<state>/generations/<n>/`.
//!
//! - `generation.json`: metadata, ownership records per managed file, the
//!   hooks/MCP servers approved per target, and the backups list.
//! - `backup/<i>`: bytes a file had right before generation `n` overwrote it.
//!
//! The exact bytes of every managed file after a generation live once in
//! `<state>/generation-blobs/<sha256>`. Generations written by Muster 0.2.16 or
//! older name them `files/<i>`: their own copies until `share` replaces them
//! with hard links. Never write to either in place.
//!
//! Everything is 0600 in 0700 directories: snapshots may hold resolved
//! secrets. A generation is written under `<n>.partial-<pid>` and renamed to
//! `<n>` last, so a crash never leaves a half-written generation behind.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::Roots;
use crate::adapters::FileFormat;
use crate::errors::MusterError;

pub(super) mod recovery;
#[cfg(all(feature = "native", unix))]
pub(super) mod share;

const DIR: &str = "generations";
const BLOBS: &str = "generation-blobs";
const META: &str = "generation.json";

/// Ownership record of one managed file (in memory; contents may be loaded
/// lazily from `snapshot_path` when `sha256` is recorded in `generation.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub agent: String,
    /// `global` or the project path.
    pub target: String,
    pub format: FileFormat,
    /// Keys Muster wrote (JSON/TOML key paths; `["block"]` for Markdown).
    pub owned: Vec<Vec<String>>,
    /// Holds resolved secrets: kept 0600 and never shown in diffs.
    pub private: bool,
    /// Muster created the file (it did not exist before the first apply).
    pub created: bool,
    /// Written executable (managed dotfiles).
    pub executable: bool,
    pub contents: String,
    #[serde(skip)]
    pub(crate) snapshot_path: Option<PathBuf>,
    #[serde(skip)]
    pub(crate) sha256: Option<String>,
    #[serde(skip)]
    pub(crate) byte_len: Option<usize>,
}

impl PartialEq for Record {
    fn eq(&self, other: &Self) -> bool {
        if self.agent != other.agent
            || self.target != other.target
            || self.format != other.format
            || self.owned != other.owned
            || self.private != other.private
            || self.created != other.created
            || self.executable != other.executable
        {
            return false;
        }
        if let (Some(a), Some(b)) = (&self.byte_len, &other.byte_len) {
            if a != b {
                return false;
            }
        }
        if let (Some(a), Some(b)) = (&self.sha256, &other.sha256) {
            return a == b;
        }
        match (self.snapshot_path.is_none(), other.snapshot_path.is_none()) {
            (true, true) => self.contents == other.contents,
            (true, false) => other.matches_str(&self.contents),
            (false, true) => self.matches_str(&other.contents),
            (false, false) => {
                self.load_contents().ok().as_deref() == other.load_contents().ok().as_deref()
            }
        }
    }
}

impl Eq for Record {}

impl Record {
    #[allow(clippy::too_many_arguments)]
    pub fn eager(
        agent: String,
        target: String,
        format: FileFormat,
        owned: Vec<Vec<String>>,
        private: bool,
        created: bool,
        executable: bool,
        contents: String,
    ) -> Self {
        let byte_len = Some(contents.len());
        Self {
            agent,
            target,
            format,
            owned,
            private,
            created,
            executable,
            contents,
            snapshot_path: None,
            sha256: None,
            byte_len,
        }
    }

    pub(super) fn set_contents(&mut self, text: String) {
        self.byte_len = Some(text.len());
        self.contents = text;
        self.sha256 = None;
        self.snapshot_path = None;
    }

    /// Fast equality check against `text` without opening the snapshot file
    /// when `sha256` and `byte_len` are recorded in `generation.json`.
    pub fn matches_str(&self, text: &str) -> bool {
        if self.snapshot_path.is_none() {
            return self.contents == text;
        }
        if let Some(len) = self.byte_len {
            if text.len() != len {
                return false;
            }
        }
        if let Some(expected) = &self.sha256 {
            return crate::hash::sha256_hex(text.as_bytes()) == *expected;
        }
        self.load_contents()
            .map(|c| c.as_ref() == text)
            .unwrap_or(false)
    }

    pub fn load_contents(&self) -> Result<std::borrow::Cow<'_, str>, MusterError> {
        if let Some(path) = &self.snapshot_path {
            let text = crate::platform::fs::read_to_string(path).map_err(|e| io_error(path, e))?;
            Ok(std::borrow::Cow::Owned(text))
        } else {
            Ok(std::borrow::Cow::Borrowed(&self.contents))
        }
    }

    pub fn content_sha256_and_len(&self) -> Result<(String, usize), MusterError> {
        if let (Some(h), Some(l)) = (&self.sha256, self.byte_len) {
            return Ok((h.clone(), l));
        }
        let text = self.load_contents()?;
        Ok((crate::hash::sha256_hex(text.as_bytes()), text.len()))
    }
}

/// Hooks, MCP server definitions, project agent permissions and agent
/// versions the user approved, per target.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Approved {
    #[serde(default)]
    pub hooks: BTreeMap<String, Value>,
    #[serde(default)]
    pub mcp: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, String>,
    /// `[agents.permissions]` of a project layer the user approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Value>,
    /// AI provider destinations the user approved: provider id -> endpoint and
    /// key reference. A new or changed one can redirect a credential.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, Value>,
    /// Managed dotfiles the user approved: absolute path -> sha256 of contents.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
}

/// Applied state of a machine as of one generation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// Absolute path -> record.
    pub files: BTreeMap<String, Record>,
    /// Target -> approvals.
    pub approved: BTreeMap<String, Approved>,
}

#[derive(Serialize, Deserialize)]
struct DiskRecord {
    agent: String,
    target: String,
    format: FileFormat,
    owned: Vec<Vec<String>>,
    private: bool,
    created: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    executable: bool,
    snapshot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    len: Option<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
struct DiskBackup {
    path: String,
    file: String,
}

#[derive(Serialize, Deserialize)]
struct DiskGeneration {
    #[serde(default)]
    roots: Option<Roots>,
    number: u64,
    created_at: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollback_of: Option<u64>,
    files: BTreeMap<String, DiskRecord>,
    approved: BTreeMap<String, Approved>,
    backups: Vec<DiskBackup>,
}

// Generations and interrupted syncs contain absolute paths. A copy of the
// state directory must never interpret files from the original HOME as
// obsolete destinations to prune. Older versions did not store the roots,
// so validate individual destinations even when the stamp is absent.
impl Roots {
    fn for_state(saved: Option<&Self>) -> Result<Self, MusterError> {
        let current = Self::from_env()?;
        if saved.is_some_and(|roots| roots != &current) {
            return Err(wrong_roots());
        }
        Ok(current)
    }

    fn check_destination(&self, target: &str, path: &Path) -> Result<(), MusterError> {
        let below = |base: &Path| path != base && path.starts_with(base);
        let in_scope = if target == "global" {
            below(&self.home) || below(&self.xdg_config)
        } else {
            below(Path::new(target))
        };
        if !in_scope
            || !crate::platform::is_absolute(path)
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(wrong_roots());
        }
        Ok(())
    }
}

fn wrong_roots() -> MusterError {
    MusterError::Security(
        "Muster state does not match the current HOME, XDG_CONFIG_HOME or project. \
         Restore the original environment or use a fresh XDG_STATE_HOME for this copy."
            .into(),
    )
}

fn root(state_dir: &Path) -> PathBuf {
    state_dir.join(DIR)
}

/// Where generation `n` keeps its metadata.
pub(super) fn metadata_path(state_dir: &Path, n: u64) -> PathBuf {
    root(state_dir).join(n.to_string()).join(META)
}

/// Committed generation numbers, ascending.
pub fn numbers(state_dir: &Path) -> Result<Vec<u64>, MusterError> {
    let dir = root(state_dir);
    let entries = match crate::platform::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(&dir, e)),
    };
    let mut numbers: Vec<u64> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

/// Metadata of every committed generation, ascending: number, creation time,
/// kind and rollback source. Never file contents (snapshots may hold secrets).
pub fn summaries(state_dir: &Path) -> Result<Vec<Value>, MusterError> {
    let mut out = Vec::new();
    for n in numbers(state_dir)? {
        let disk = metadata(state_dir, n)?;
        out.push(serde_json::json!({
            "number": disk.number,
            "created_at": disk.created_at,
            "kind": disk.kind,
            "rollback_of": disk.rollback_of,
            "files": disk.files.keys().collect::<Vec<_>>(),
        }));
    }
    Ok(out)
}

/// The newest `limit` generations numbered below `before`, ascending; how many
/// older ones there are; and, if any, the `before` that continues with them.
/// Opens only the generations it returns, and gives their `file_count` instead
/// of every path.
pub fn page(
    state_dir: &Path,
    limit: usize,
    before: Option<u64>,
) -> Result<(Vec<Value>, usize, Option<u64>), MusterError> {
    let mut numbers = numbers(state_dir)?;
    numbers.retain(|n| before.is_none_or(|before| *n < before));
    let older = numbers.len().saturating_sub(limit);
    let mut out = Vec::new();
    for n in &numbers[older..] {
        let disk = metadata(state_dir, *n)?;
        out.push(serde_json::json!({
            "number": disk.number,
            "created_at": disk.created_at,
            "kind": disk.kind,
            "rollback_of": disk.rollback_of,
            "file_count": disk.files.len(),
        }));
    }
    let next = numbers.get(older).copied().filter(|_| older > 0);
    Ok((out, older, next))
}

fn metadata(state_dir: &Path, n: u64) -> Result<DiskGeneration, MusterError> {
    let meta_path = root(state_dir).join(n.to_string()).join(META);
    let text =
        crate::platform::fs::read_to_string(&meta_path).map_err(|e| io_error(&meta_path, e))?;
    serde_json::from_str(&text).map_err(|e| {
        MusterError::Operational(format!("{}: corrupt generation: {e}", meta_path.display()))
    })
}

/// The most recent generation and its state (eager snapshot load).
pub fn latest(state_dir: &Path) -> Result<Option<(u64, State)>, MusterError> {
    match numbers(state_dir)?.last() {
        Some(&n) => Ok(Some((n, load(state_dir, n)?))),
        None => Ok(None),
    }
}

/// The most recent generation with lazy snapshot loading: reads only
/// `generation.json` instead of thousands of snapshot files.
pub fn latest_lazy(state_dir: &Path) -> Result<Option<(u64, State)>, MusterError> {
    match numbers(state_dir)?.last() {
        Some(&n) => Ok(Some((n, load_inner(state_dir, n, true)?))),
        None => Ok(None),
    }
}

/// State recorded by generation `n`. A missing generation is a usage error.
pub fn load(state_dir: &Path, n: u64) -> Result<State, MusterError> {
    load_inner(state_dir, n, false)
}

fn load_inner(state_dir: &Path, n: u64, lazy: bool) -> Result<State, MusterError> {
    let dir = root(state_dir).join(n.to_string());
    let meta_path = dir.join(META);
    let text = match crate::platform::fs::read_to_string(&meta_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(MusterError::Usage(format!("generation {n} does not exist")))
        }
        Err(e) => return Err(io_error(&meta_path, e)),
    };
    let disk: DiskGeneration = serde_json::from_str(&text).map_err(|e| {
        MusterError::Operational(format!("{}: corrupt generation: {e}", meta_path.display()))
    })?;
    let roots = Roots::for_state(disk.roots.as_ref())?;
    for (path, record) in &disk.files {
        roots.check_destination(&record.target, Path::new(path))?;
    }
    let mut files = BTreeMap::new();
    for (path, r) in disk.files {
        let snap = resolve_snapshot_path(state_dir, &dir, &r.snapshot);
        if lazy {
            files.insert(
                path,
                Record {
                    agent: r.agent,
                    target: r.target,
                    format: r.format,
                    owned: r.owned,
                    private: r.private,
                    created: r.created,
                    executable: r.executable,
                    contents: String::new(),
                    snapshot_path: Some(snap),
                    sha256: r.sha256,
                    byte_len: r.len,
                },
            );
        } else {
            let contents =
                crate::platform::fs::read_to_string(&snap).map_err(|e| io_error(&snap, e))?;
            let byte_len = Some(contents.len());
            files.insert(
                path,
                Record {
                    agent: r.agent,
                    target: r.target,
                    format: r.format,
                    owned: r.owned,
                    private: r.private,
                    created: r.created,
                    executable: r.executable,
                    contents,
                    snapshot_path: None,
                    sha256: r.sha256,
                    byte_len,
                },
            );
        }
    }
    Ok(State {
        files,
        approved: disk.approved,
    })
}

fn resolve_snapshot_path(state_dir: &Path, gen_dir: &Path, snapshot: &str) -> PathBuf {
    if let Some(hash) = snapshot
        .strip_prefix("../../")
        .and_then(|s| s.strip_prefix(BLOBS))
        .and_then(|s| s.strip_prefix('/'))
    {
        state_dir.join(BLOBS).join(hash)
    } else {
        gen_dir.join(snapshot)
    }
}

/// A generation being written.
pub struct Pending {
    state_dir: PathBuf,
    number: u64,
    dir: PathBuf,
    backups: Vec<DiskBackup>,
}

pub fn begin(state_dir: &Path) -> Result<Pending, MusterError> {
    let root = root(state_dir);
    create_private_dir(state_dir)?;
    create_private_dir(&root)?;
    let number = numbers(state_dir)?.last().map_or(1, |n| n + 1);
    let dir = root.join(format!(
        "{number}.partial-{}",
        crate::platform::process::id()
    ));
    if crate::platform::exists(&dir) {
        crate::platform::fs::remove_dir_all(&dir).map_err(|e| io_error(&dir, e))?;
    }
    Pending::new(state_dir, number, dir)
}

impl Pending {
    fn new(state_dir: &Path, number: u64, dir: PathBuf) -> Result<Self, MusterError> {
        create_private_dir(&dir)?;
        create_private_dir(&dir.join("files"))?;
        create_private_dir(&dir.join("backup"))?;
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            number,
            dir,
            backups: Vec::new(),
        })
    }

    /// Keep the bytes `path` has before it is overwritten or removed.
    pub fn backup(&mut self, path: &Path, contents: &str) -> Result<(), MusterError> {
        let file = format!("backup/{}", self.backups.len());
        write_private(&self.dir.join(&file), contents)?;
        self.backups.push(DiskBackup {
            path: path.display().to_string(),
            file,
        });
        Ok(())
    }

    /// Write deduplicated content-addressed blobs + metadata and publish the
    /// generation. Returns its number and the SHA-256 of its metadata.
    pub fn commit(
        self,
        kind: &str,
        rollback_of: Option<u64>,
        state: &State,
    ) -> Result<(u64, [u8; 32]), MusterError> {
        let blobs_dir = self.state_dir.join(BLOBS);
        create_private_dir(&blobs_dir)?;
        let mut seen_blobs = std::collections::HashSet::with_capacity(state.files.len());
        let mut files = BTreeMap::new();
        for (path, record) in &state.files {
            let (hash, len) = record.content_sha256_and_len()?;
            let snapshot = format!("../../{BLOBS}/{hash}");
            if seen_blobs.insert(hash.clone()) {
                let blob_path = blobs_dir.join(&hash);
                if !crate::platform::exists(&blob_path) {
                    let contents = record.load_contents()?;
                    let tmp =
                        blobs_dir.join(format!(".{hash}.tmp-{}", crate::platform::process::id()));
                    write_private(&tmp, &contents)?;
                    crate::platform::fs::rename(&tmp, &blob_path)
                        .map_err(|e| io_error(&blob_path, e))?;
                }
            }
            files.insert(
                path.clone(),
                DiskRecord {
                    agent: record.agent.clone(),
                    target: record.target.clone(),
                    format: record.format,
                    owned: record.owned.clone(),
                    private: record.private,
                    created: record.created,
                    executable: record.executable,
                    snapshot,
                    sha256: Some(hash),
                    len: Some(len),
                },
            );
        }
        let created_at = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        let disk = DiskGeneration {
            roots: Some(Roots::from_env()?),
            number: self.number,
            created_at,
            kind: kind.to_string(),
            rollback_of,
            files,
            approved: state.approved.clone(),
            backups: self.backups,
        };
        let text = serde_json::to_string(&disk).expect("generation serializes");
        write_private(&self.dir.join(META), &text)?;
        let final_dir = root(&self.state_dir).join(self.number.to_string());
        crate::platform::fs::rename(&self.dir, &final_dir).map_err(|e| io_error(&final_dir, e))?;
        Ok((self.number, Sha256::digest(&text).into()))
    }
}

/// Pre-approvals: digests of exact MCP server and hook definitions this
/// machine's operator already approved outside a sync.
///
/// - `<state>/preapproved.json`: written by `muster import agents` for what it
///   read from this machine's own agent files (that code already runs here).
/// - `<state>/preapproved-carried.json`: written over SSH by `muster machine
///   add` on the machine that runs it, from its own approvals.
///
/// A sync accepts an item without asking only when the SHA-256 of its
/// definition is listed under its name, so a definition changed in the config
/// repo is never approved by these files. Only digests are stored: a
/// definition may hold a literal credential.
pub const PREAPPROVED: &str = "preapproved.json";
pub const PREAPPROVED_CARRIED: &str = "preapproved-carried.json";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Preapproved {
    #[serde(default)]
    pub mcp: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub hooks: BTreeMap<String, Vec<String>>,
}

/// SHA-256 (hex) of a definition as approvals serialize it.
pub fn definition_digest(value: &Value) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

impl Preapproved {
    pub fn allows_mcp(&self, name: &str, value: &Value) -> bool {
        listed(&self.mcp, name, value)
    }

    pub fn allows_hook(&self, event: &str, value: &Value) -> bool {
        listed(&self.hooks, event, value)
    }

    pub fn is_empty(&self) -> bool {
        self.mcp.is_empty() && self.hooks.is_empty()
    }

    /// Digests of the MCP servers and hooks in `approved`.
    pub fn of(approved: &Approved) -> Self {
        let digests = |map: &BTreeMap<String, Value>| {
            map.iter()
                .map(|(name, value)| (name.clone(), vec![definition_digest(value)]))
                .collect()
        };
        Self {
            mcp: digests(&approved.mcp),
            hooks: digests(&approved.hooks),
        }
    }

    pub fn extend(&mut self, other: Preapproved) {
        for (mine, theirs) in [(&mut self.mcp, other.mcp), (&mut self.hooks, other.hooks)] {
            for (name, digests) in theirs {
                let list = mine.entry(name).or_default();
                for digest in digests {
                    if !list.contains(&digest) {
                        list.push(digest);
                    }
                }
            }
        }
    }
}

fn listed(map: &BTreeMap<String, Vec<String>>, name: &str, value: &Value) -> bool {
    map.get(name)
        .is_some_and(|digests| digests.contains(&definition_digest(value)))
}

fn read_preapproved(path: &Path) -> Preapproved {
    crate::platform::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Both pre-approval files; a missing or unreadable one approves nothing.
pub fn preapproved(state_dir: &Path) -> Preapproved {
    let mut all = read_preapproved(&state_dir.join(PREAPPROVED));
    all.extend(read_preapproved(&state_dir.join(PREAPPROVED_CARRIED)));
    all
}

/// Record the MCP servers and hooks of `approved` as pre-approved here.
pub fn add_preapproved(state_dir: &Path, approved: &Approved) -> Result<(), MusterError> {
    let add = Preapproved::of(approved);
    if add.is_empty() {
        return Ok(());
    }
    let path = state_dir.join(PREAPPROVED);
    let mut current = read_preapproved(&path);
    // The latest import is what runs here now: it replaces older digests of
    // the same names (also carried ones), so a superseded definition is not
    // approved anymore.
    let carried_path = state_dir.join(PREAPPROVED_CARRIED);
    if crate::platform::exists(&carried_path) {
        let mut carried = read_preapproved(&carried_path);
        carried.mcp.retain(|name, _| !add.mcp.contains_key(name));
        carried
            .hooks
            .retain(|event, _| !add.hooks.contains_key(event));
        if carried.is_empty() {
            crate::platform::fs::remove_file(&carried_path)
                .map_err(|e| io_error(&carried_path, e))?;
        } else {
            write_preapproved(state_dir, &carried_path, &carried)?;
        }
    }
    current.mcp.extend(add.mcp);
    current.hooks.extend(add.hooks);
    write_preapproved(state_dir, &path, &current)
}

/// What this machine approved (latest user-scope generation and its
/// pre-approvals), for `muster machine add` to hand to a new host.
pub fn approvals_to_carry(state_dir: &Path) -> Result<Preapproved, MusterError> {
    let mut carried = latest_lazy(state_dir)?
        .and_then(|(_, state)| state.approved.get("global").map(Preapproved::of))
        .unwrap_or_default();
    carried.extend(preapproved(state_dir));
    Ok(carried)
}

/// After an apply, the generation records the current approval of every
/// MCP server and hook it covers: earlier pre-approvals of those names are
/// dropped so an older definition cannot come back unasked.
pub fn prune_preapproved(state_dir: &Path, applied: &Approved) -> Result<(), MusterError> {
    for file in [PREAPPROVED, PREAPPROVED_CARRIED] {
        let path = state_dir.join(file);
        if !crate::platform::exists(&path) {
            continue;
        }
        let mut current = read_preapproved(&path);
        current
            .mcp
            .retain(|name, _| !applied.mcp.contains_key(name));
        current
            .hooks
            .retain(|event, _| !applied.hooks.contains_key(event));
        if current.is_empty() {
            crate::platform::fs::remove_file(&path).map_err(|e| io_error(&path, e))?;
        } else {
            write_preapproved(state_dir, &path, &current)?;
        }
    }
    Ok(())
}

fn write_preapproved(
    state_dir: &Path,
    path: &Path,
    approved: &Preapproved,
) -> Result<(), MusterError> {
    create_private_dir(state_dir)?;
    let partial = path.with_extension(format!("partial-{}", crate::platform::process::id()));
    write_private(
        &partial,
        &serde_json::to_string_pretty(approved).expect("approvals serialize"),
    )?;
    crate::platform::fs::rename(&partial, path).map_err(|e| io_error(path, e))
}

fn create_private_dir(dir: &Path) -> Result<(), MusterError> {
    crate::platform::fs::create_dir_all(dir).map_err(|e| io_error(dir, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        crate::platform::fs::set_permissions(
            dir,
            crate::platform::fs::Permissions::from_mode(0o700),
        )
        .map_err(|e| io_error(dir, e))?;
    }
    Ok(())
}

fn write_private(path: &Path, contents: &str) -> Result<(), MusterError> {
    let mut options = crate::platform::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|e| io_error(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(crate::platform::fs::Permissions::from_mode(0o600))
            .map_err(|e| io_error(path, e))?;
    }
    file.write_all(contents.as_bytes())
        .map_err(|e| io_error(path, e))
}

fn io_error(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod preapproved_tests {
    use super::*;

    #[test]
    fn a_new_import_supersedes_a_carried_digest_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let old = serde_json::json!({ "command": "docs-old" });
        let new = serde_json::json!({ "command": "docs-new" });
        let carried = Preapproved {
            mcp: BTreeMap::from([("docs".to_string(), vec![definition_digest(&old)])]),
            ..Default::default()
        };
        write_preapproved(dir.path(), &dir.path().join(PREAPPROVED_CARRIED), &carried).unwrap();
        let imported = Approved {
            mcp: BTreeMap::from([("docs".to_string(), new.clone())]),
            ..Default::default()
        };
        add_preapproved(dir.path(), &imported).unwrap();
        let all = preapproved(dir.path());
        assert!(all.allows_mcp("docs", &new));
        assert!(!all.allows_mcp("docs", &old));
    }

    #[test]
    fn cas_store_deduplicates_blobs_and_supports_lazy_matching() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path();
        let home = super::super::Roots::from_env().unwrap().home;
        let path_a = home.join(".claude/skills/a/SKILL.md").display().to_string();
        let path_b = home.join(".codex/skills/a/SKILL.md").display().to_string();
        let mut state = State::default();
        let shared = "identical skill body across generations\n";
        state.files.insert(
            path_a.clone(),
            Record::eager(
                "claude".into(),
                "global".into(),
                FileFormat::Text,
                Vec::new(),
                false,
                true,
                false,
                shared.into(),
            ),
        );
        state.files.insert(
            path_b,
            Record::eager(
                "codex".into(),
                "global".into(),
                FileFormat::Text,
                Vec::new(),
                false,
                true,
                false,
                shared.into(),
            ),
        );

        let g1 = begin(state_dir)
            .unwrap()
            .commit("sync", None, &state)
            .unwrap()
            .0;
        let g2 = begin(state_dir)
            .unwrap()
            .commit("sync", None, &state)
            .unwrap()
            .0;
        assert_eq!(g1, 1);
        assert_eq!(g2, 2);

        // Both identical files across both generations share a single CAS blob,
        // and the `generations/` directory only contains numeric generation dirs.
        let blob_count = std::fs::read_dir(state_dir.join("generation-blobs"))
            .unwrap()
            .count();
        assert_eq!(blob_count, 1);
        let mut gen_names: Vec<String> = std::fs::read_dir(state_dir.join("generations"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        gen_names.sort();
        assert_eq!(gen_names, vec!["1", "2"]);

        let (num, lazy) = latest_lazy(state_dir).unwrap().unwrap();
        assert_eq!(num, 2);
        let rec = &lazy.files[&path_a];
        assert!(
            rec.contents.is_empty(),
            "lazy load must not read blob bytes"
        );
        assert!(rec.matches_str(shared));
        assert!(!rec.matches_str("identical skill body across generation!\n"));
        assert!(!rec.matches_str("short"));
        assert_eq!(rec.load_contents().unwrap(), shared);

        let (_, eager) = latest(state_dir).unwrap().unwrap();
        assert_eq!(eager.files[&path_a].contents, shared);
    }
}
