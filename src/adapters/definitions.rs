//! Adapter definitions: the version-dependent part of every adapter, kept as
//! signed data that is updated apart from the binary.
//!
//! The render code in each adapter writes one *logical* layout (the paths and
//! keys in its `ManagedFile`s). The definitions say, per agent version range,
//! how the agent's real files differ from that layout: a file or directory
//! that moved, a key that was renamed or moved, a value spelled differently,
//! a constant key the agent now requires. Muster reads the installed agent's
//! version, picks the matching layout and translates on the way in (native
//! file -> logical, before render) and on the way out (render -> native).
//!
//! The definitions also carry each agent's minimum version and the range of
//! versions they were tested with, which `muster doctor` checks.
//!
//! A copy is compiled into the binary. A newer copy (higher `serial`) can be
//! downloaded with `muster agents definitions update` or by `muster sync`. It
//! is accepted only with a valid Ed25519 signature from a publisher key
//! compiled into the binary (see ADR 0009).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Adapter, FileFormat, ManagedFile, ADAPTERS, SHARED_PROJECT_MCP};
use crate::errors::MusterError;
use crate::output::{Diagnostic, Severity};
use crate::signing::{self, Signer};

/// Definitions schema this binary understands.
pub const SCHEMA: u32 = 1;
/// The definitions compiled into this binary.
pub const EMBEDDED: &str = include_str!("../../adapters/definitions.json");
/// `format` of a signed envelope.
pub const ENVELOPE_FORMAT: &str = "muster-adapter-definitions/1";
/// Domain separation: a signature over definitions is never valid for
/// anything else Muster signs, and vice versa.
const DOMAIN: &[u8] = b"muster adapter definitions v1\n";
/// Publisher keys whose signatures make downloaded definitions trusted.
pub const TRUSTED_KEYS: &[&str] = &[PUBLISHER_KEY];
const PUBLISHER_KEY: &str =
    "musterpk1ae3f0188016dc3a6fb32c4d166819d3b14b8ae295f468bd587ff6efa5d6512fb";
/// Debug builds only: one more trusted key, so tests can sign their own
/// definitions. Ignored by release builds.
pub const TEST_KEY_ENV: &str = "MUSTER_ADAPTER_DEFINITIONS_TEST_KEY";
/// `off` stops `muster sync` from downloading definitions.
pub const UPDATE_ENV: &str = "MUSTER_ADAPTER_DEFINITIONS_UPDATE";
/// Release (tag) that holds the published definitions.
pub const RELEASE_TAG: &str = "adapter-definitions";
/// Asset name of the signed envelope in that release.
pub const ASSET: &str = "definitions.signed.json";
/// The accepted envelope, in the state directory.
pub const CACHE_FILE: &str = "adapter-definitions.signed.json";
const STATUS_FILE: &str = "adapter-definitions-status.json";
const MAX_BYTES: usize = 1024 * 1024;
/// `muster sync` checks for new definitions at most this often...
const REFRESH_SECS: u64 = 24 * 60 * 60;
/// ...and retries this soon after a failed check.
const RETRY_SECS: u64 = 60 * 60;

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

pub type Version = (u64, u64, u64);

/// First `MAJOR.MINOR[.PATCH]` token (optionally `v`-prefixed, with any
/// pre-release/build suffix ignored) in a `--version` line.
pub fn parse_version(text: &str) -> Option<Version> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '/'))
        .find_map(|word| parse_exact(word.strip_prefix('v').unwrap_or(word)))
}

pub fn format_version((major, minor, patch): Version) -> String {
    format!("{major}.{minor}.{patch}")
}

/// `1.2` or `1.2.3` (pre-release/build suffix ignored): a bare number in a
/// banner (a year, a build) is not a version.
fn parse_exact(word: &str) -> Option<Version> {
    parse_series(word)
        .filter(|(_, parts)| *parts >= 2)
        .map(|(v, _)| v)
}

/// Like [`parse_exact`] but also accepts a bare major (`3`).
fn parse_series(word: &str) -> Option<(Version, usize)> {
    let core = word.split(['-', '+']).next()?;
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let mut v = [0u64; 3];
    for (slot, part) in v.iter_mut().zip(&parts) {
        *slot = part.parse().ok()?;
    }
    Some(((v[0], v[1], v[2]), parts.len()))
}

/// Whether `v` satisfies every comparator of `range` (`>=3.0.0 <4`,
/// comparators separated by spaces or commas; `*` matches everything).
pub fn range_matches(range: &str, v: Version) -> Result<bool, String> {
    let mut all = true;
    let mut any = false;
    for token in range.split([' ', ',']).filter(|t| !t.is_empty()) {
        any = true;
        if token == "*" {
            continue;
        }
        let (op, rest) = ["<=", ">=", "<", ">", "="]
            .iter()
            .find_map(|op| token.strip_prefix(op).map(|rest| (*op, rest)))
            .ok_or_else(|| format!("invalid version comparator `{token}`"))?;
        let (bound, _) =
            parse_series(rest).ok_or_else(|| format!("invalid version in `{token}`"))?;
        all &= match op {
            "<=" => v <= bound,
            ">=" => v >= bound,
            "<" => v < bound,
            ">" => v > bound,
            _ => v == bound,
        };
    }
    if !any {
        return Err("empty version range".into());
    }
    Ok(all)
}

/// Versions the definitions were tested with: from `min` up to `max`, where
/// `max` names a series (`2.1` = any 2.1.x, `2` = any 2.x) or one release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tested {
    pub min: String,
    pub max: String,
}

impl Tested {
    pub fn contains(&self, v: Version) -> bool {
        let Some(((min, _), (max, parts))) = parse_series(&self.min).zip(parse_series(&self.max))
        else {
            return false;
        };
        v >= min
            && match parts {
                1 => v.0 <= max.0,
                2 => (v.0, v.1) <= (max.0, max.1),
                _ => v <= max,
            }
    }

    pub fn describe(&self) -> String {
        let max = if self.max.split('.').count() < 3 {
            format!("{}.x", self.max)
        } else {
            self.max.clone()
        };
        format!("{} to {max}", self.min)
    }
}

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definitions {
    pub schema: u32,
    /// Monotonic: a copy replaces another only with a higher serial.
    pub serial: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    /// Oldest Muster that understands these definitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_muster: Option<String>,
    pub agents: BTreeMap<String, AgentDefinition>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDefinition {
    pub min_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tested: Option<Tested>,
    /// Native layouts by version range; the last matching one wins. No match
    /// (or an unknown installed version) = the logical layout as is.
    #[serde(default)]
    pub layouts: Vec<Layout>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub versions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Logical user path -> where the agent keeps that file now.
    #[serde(default)]
    pub files: BTreeMap<String, FileOverride>,
    /// Logical directory (skills, subagents) -> where the agent reads it now.
    #[serde(default)]
    pub dirs: BTreeMap<String, String>,
    #[serde(default)]
    pub rewrites: Vec<Rewrite>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewriteScope {
    User,
    Project,
    #[default]
    Both,
}

impl RewriteScope {
    fn applies(self, project: bool) -> bool {
        match self {
            Self::User => !project,
            Self::Project => project,
            Self::Both => true,
        }
    }
}

/// One change to the keys of a JSON or TOML file. Paths are key paths; `*`
/// matches every key at that level (the same `*`s bind in `from` and `to`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Rewrite {
    /// The value at `from` (logical) lives at `to` in the agent's file;
    /// string values listed in `values` are spelled differently there.
    Move {
        file: String,
        from: Vec<String>,
        to: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        values: BTreeMap<String, String>,
        #[serde(default)]
        scope: RewriteScope,
    },
    /// The agent needs `path` set to `value` wherever its parent exists.
    Set {
        file: String,
        path: Vec<String>,
        value: Value,
        #[serde(default)]
        scope: RewriteScope,
    },
}

impl Rewrite {
    fn file(&self) -> &str {
        match self {
            Self::Move { file, .. } | Self::Set { file, .. } => file,
        }
    }

    fn scope(&self) -> RewriteScope {
        match self {
            Self::Move { scope, .. } | Self::Set { scope, .. } => *scope,
        }
    }
}

impl Definitions {
    /// Parse and validate against the adapters compiled into this binary.
    pub fn parse(text: &str) -> Result<Self, MusterError> {
        let invalid = |why: String| MusterError::InvalidConfig {
            message: format!("adapter definitions rejected: {why}"),
            path: None,
        };
        // Schema and Muster version first, so a newer format gets a clear
        // "needs a newer Muster" instead of an unknown-field error.
        let head: Value = serde_json::from_str(text).map_err(|e| invalid(e.to_string()))?;
        let schema = head.get("schema").and_then(Value::as_u64).unwrap_or(0);
        if schema != u64::from(SCHEMA) {
            return Err(invalid(format!(
                "schema {schema} is not supported by this Muster (schema {SCHEMA}); update Muster to use them"
            )));
        }
        if let Some(min) = head.get("min_muster").and_then(Value::as_str) {
            let needed = parse_series(min).map(|(v, _)| v);
            let running = parse_series(env!("CARGO_PKG_VERSION")).map(|(v, _)| v);
            if needed.is_none() {
                return Err(invalid(format!("invalid min_muster `{min}`")));
            }
            if needed > running {
                return Err(invalid(format!(
                    "they need Muster {min} or newer (this is {})",
                    env!("CARGO_PKG_VERSION")
                )));
            }
        }
        let definitions: Self = serde_json::from_value(head).map_err(|e| {
            invalid(format!(
                "{e} (published for a newer Muster? update Muster to use them)"
            ))
        })?;
        definitions.validate().map_err(invalid)?;
        Ok(definitions)
    }

    fn validate(&self) -> Result<(), String> {
        for adapter in ADAPTERS {
            if !self.agents.contains_key(adapter.id) {
                return Err(format!("no definition for agent `{}`", adapter.id));
            }
        }
        for (id, agent) in &self.agents {
            // Agents this binary does not know are for newer binaries.
            let Some(adapter) = super::find(id) else {
                continue;
            };
            parse_series(&agent.min_version)
                .ok_or_else(|| format!("{id}: invalid min_version `{}`", agent.min_version))?;
            if let Some(tested) = &agent.tested {
                parse_series(&tested.min)
                    .zip(parse_series(&tested.max))
                    .ok_or_else(|| format!("{id}: invalid tested range"))?;
            }
            for layout in &agent.layouts {
                validate_layout(adapter, layout).map_err(|why| format!("{id}: {why}"))?;
            }
        }
        self.validate_destinations()
    }

    /// No two agent files may ever share a destination: every baseline path
    /// and every override names exactly one (agent, file).
    fn validate_destinations(&self) -> Result<(), String> {
        let mut owners: BTreeMap<(bool, String), (String, String)> = BTreeMap::new();
        let mut claim = |project: bool, key: String, owner: (String, String)| match owners
            .get(&(project, key.clone()))
        {
            Some(existing) if *existing != owner => Err(format!(
                "`{key}` would be both {}'s `{}` and {}'s `{}`",
                existing.0, existing.1, owner.0, owner.1
            )),
            _ => {
                owners.insert((project, key), owner);
                Ok(())
            }
        };
        // `$XDG_CONFIG_HOME` is `~/.config` by default: compare in home terms.
        let user_key = |file: &ManagedFile, path: &str| match file.base {
            super::Base::Home => path.to_owned(),
            super::Base::XdgConfig => format!(".config/{path}"),
        };
        for adapter in ADAPTERS {
            for file in adapter.files {
                let owner = (adapter.id.to_owned(), file.path.to_owned());
                claim(false, user_key(file, file.path), owner.clone())?;
                // Shared project files (AGENTS.md, .mcp.json) are shared on
                // purpose in the baseline; overrides may not join them.
                if let Some(project) = file.project {
                    if !matches!(project, SHARED_PROJECT_MCP | "AGENTS.md") {
                        claim(true, project.to_owned(), owner.clone())?;
                    }
                }
            }
        }
        for (id, agent) in &self.agents {
            let Some(adapter) = super::find(id) else {
                continue;
            };
            for layout in &agent.layouts {
                for (logical, over) in &layout.files {
                    let file = adapter.file(logical);
                    let owner = (adapter.id.to_owned(), file.path.to_owned());
                    if let Some(path) = &over.path {
                        claim(false, user_key(file, path), owner.clone())?;
                    }
                    if let Some(project) = &over.project {
                        claim(true, project.clone(), owner.clone())?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn agent(&self, id: &str) -> Option<&AgentDefinition> {
        self.agents.get(id)
    }
}

fn validate_layout(adapter: &Adapter, layout: &Layout) -> Result<(), String> {
    range_matches(&layout.versions, (0, 0, 0))
        .map_err(|why| format!("layout `{}`: {why}", layout.versions))?;
    let file = |path: &str| {
        adapter
            .files
            .iter()
            .find(|f| f.path == path)
            .ok_or_else(|| format!("{} manages no file `{path}`", adapter.name))
    };
    for (logical, over) in &layout.files {
        let managed = file(logical)?;
        for path in over.path.iter().chain(&over.project) {
            safe_relative(path)?;
        }
        // Another agent's file (or a project file several agents share)
        // would mix their contents and their secret access rules.
        let taken = |candidate: &str, project: bool| {
            ADAPTERS.iter().flat_map(|a| a.files.iter()).any(|f| {
                !std::ptr::eq(f, managed)
                    && if project {
                        f.project == Some(candidate)
                    } else {
                        f.base == managed.base && f.path == candidate
                    }
            }) || (project && matches!(candidate, SHARED_PROJECT_MCP | "AGENTS.md"))
        };
        if over.path.as_deref().is_some_and(|p| taken(p, false))
            || over.project.as_deref().is_some_and(|p| taken(p, true))
        {
            return Err(format!(
                "`{logical}` cannot move onto a file another agent uses or several agents share"
            ));
        }
    }
    for (logical, native) in &layout.dirs {
        safe_relative(logical)?;
        safe_relative(native)?;
    }
    for rewrite in &layout.rewrites {
        let managed = file(rewrite.file())?;
        if !matches!(managed.format, FileFormat::Json | FileFormat::Toml) {
            return Err(format!(
                "`{}` is not JSON or TOML; only its path can change",
                managed.path
            ));
        }
        if rewrite.scope().applies(true)
            && matches!(
                managed.project,
                Some(SHARED_PROJECT_MCP) | Some("AGENTS.md")
            )
        {
            return Err(format!(
                "`{}` shares its project file with other agents; use \"scope\": \"user\"",
                managed.path
            ));
        }
        match rewrite {
            Rewrite::Move {
                from, to, values, ..
            } => {
                if from.is_empty() || to.is_empty() {
                    return Err("move needs non-empty `from` and `to`".into());
                }
                let stars = |p: &[String]| p.iter().filter(|s| *s == "*").count();
                if stars(from) != stars(to) {
                    return Err("`from` and `to` need the same number of `*`".into());
                }
                let mut targets: Vec<_> = values.values().collect();
                targets.sort();
                targets.dedup();
                if targets.len() != values.len() {
                    return Err("`values` must map each value to a different one".into());
                }
            }
            Rewrite::Set { path, value, .. } => {
                if path.is_empty() || path.last().is_some_and(|k| k == "*") {
                    return Err("set needs a path ending in a key".into());
                }
                if !(value.is_string() || value.is_boolean() || value.is_number()) {
                    return Err("set only writes strings, numbers or booleans".into());
                }
            }
        }
    }
    Ok(())
}

/// Overrides stay relative to the same base (home, XDG config or project).
fn safe_relative(path: &str) -> Result<(), String> {
    // Exact spelling only (no `//`, `.` or trailing `/`), so two spellings
    // can never name the same file and slip past the collision checks.
    let ok = !path.is_empty()
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "unsafe path `{path}`: use a relative path without `..`"
        ))
    }
}

// ---------------------------------------------------------------------------
// Signed envelopes
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub format: String,
    pub key: String,
    pub signature: String,
    /// The exact signed text of the definitions.
    pub definitions: String,
}

/// Sign `definitions` (validated first) into envelope text.
pub fn sign(signer: &Signer, definitions: &str) -> Result<String, MusterError> {
    Definitions::parse(definitions)?;
    let envelope = Envelope {
        format: ENVELOPE_FORMAT.into(),
        key: signer.public(),
        signature: signer.sign(&signed_message(definitions)),
        definitions: definitions.into(),
    };
    let mut text = serde_json::to_string_pretty(&envelope).expect("envelope serializes");
    text.push('\n');
    Ok(text)
}

fn signed_message(definitions: &str) -> Vec<u8> {
    let mut message = DOMAIN.to_vec();
    message.extend_from_slice(definitions.as_bytes());
    message
}

fn trusted_keys() -> Vec<String> {
    let mut keys: Vec<String> = TRUSTED_KEYS.iter().map(|k| (*k).to_owned()).collect();
    if cfg!(debug_assertions) {
        if let Some(key) = crate::platform::env::var(TEST_KEY_ENV)
            .ok()
            .filter(|k| !k.is_empty())
        {
            keys.push(key);
        }
    }
    keys
}

/// Verify an envelope against the trusted publisher keys and parse it.
pub fn open(text: &str) -> Result<(Definitions, String), MusterError> {
    let envelope: Envelope = serde_json::from_str(text).map_err(|e| {
        MusterError::Security(format!("adapter definitions envelope is malformed: {e}"))
    })?;
    if envelope.format != ENVELOPE_FORMAT {
        return Err(MusterError::Security(format!(
            "adapter definitions envelope has format `{}`, expected `{ENVELOPE_FORMAT}`",
            envelope.format
        )));
    }
    if !trusted_keys().contains(&envelope.key) {
        return Err(MusterError::Security(format!(
            "adapter definitions are signed by {}, which is not a trusted publisher key",
            signing::fingerprint(&envelope.key)
        )));
    }
    signing::verify(
        &envelope.key,
        &signed_message(&envelope.definitions),
        &envelope.signature,
    )
    .map_err(|_| {
        MusterError::Security(
            "adapter definitions signature does not verify; nothing was changed".into(),
        )
    })?;
    Ok((Definitions::parse(&envelope.definitions)?, envelope.key))
}

// ---------------------------------------------------------------------------
// The definitions in use by this process
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// Compiled into this binary.
    Embedded,
    /// Downloaded and verified; `key` signed them.
    Downloaded { key: String },
}

#[derive(Debug)]
pub struct Active {
    pub definitions: Definitions,
    pub source: Source,
    /// Modification time of the cache file this was loaded from: a
    /// long-running process (`muster mcp`, `muster ui`) reloads when another
    /// process adopts newer definitions.
    cache_mtime: Option<SystemTime>,
}

static STATE_DIR: OnceLock<PathBuf> = OnceLock::new();
static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();
static ACTIVE: RwLock<Option<Arc<Active>>> = RwLock::new(None);
/// Agent id -> (serial of the definitions and installed version it was resolved
/// for, layout).
type LayoutCache = BTreeMap<&'static str, (u64, Option<Version>, Option<Arc<ResolvedLayout>>)>;
static LAYOUTS: Mutex<LayoutCache> = Mutex::new(BTreeMap::new());
/// Executable as invoked -> (what it resolves to, its modification time and
/// size, muster.lock's modification time; the version found).
type Stamp = (PathBuf, Option<SystemTime>, u64, Option<SystemTime>);
type VersionCache = BTreeMap<PathBuf, (Stamp, Option<Version>)>;
static VERSIONS: Mutex<VersionCache> = Mutex::new(BTreeMap::new());

/// Where this process finds downloaded definitions and `muster.lock`. Unit
/// tests never set it, so they always see the compiled-in copy.
pub fn configure(state_dir: &Path, config_dir: &Path) {
    if !cfg!(test) {
        let _ = STATE_DIR.set(state_dir.to_path_buf());
        let _ = CONFIG_DIR.set(config_dir.to_path_buf());
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    crate::platform::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
}

fn cache_mtime() -> Option<SystemTime> {
    STATE_DIR.get().and_then(|dir| mtime(&dir.join(CACHE_FILE)))
}

fn embedded() -> Definitions {
    Definitions::parse(EMBEDDED).expect("compiled-in adapter definitions are valid")
}

pub fn active() -> Arc<Active> {
    let on_disk = cache_mtime();
    if let Some(active) = ACTIVE.read().expect("definitions lock").as_ref() {
        if active.cache_mtime == on_disk {
            return active.clone();
        }
    }
    let mut slot = ACTIVE.write().expect("definitions lock");
    if slot.as_ref().is_some_and(|a| a.cache_mtime != on_disk) {
        *slot = None;
        LAYOUTS.lock().expect("layouts lock").clear();
    }
    slot.get_or_insert_with(|| Arc::new(load(on_disk))).clone()
}

fn load(cache_mtime: Option<SystemTime>) -> Active {
    let embedded = embedded();
    if let Some(Ok((definitions, key))) = STATE_DIR.get().and_then(|dir| read_cache(dir)) {
        if definitions.serial > embedded.serial {
            return Active {
                definitions,
                source: Source::Downloaded { key },
                cache_mtime,
            };
        }
    }
    Active {
        definitions: embedded,
        source: Source::Embedded,
        cache_mtime,
    }
}

/// The cached envelope, verified again (`None` = no cache).
fn read_cache(state_dir: &Path) -> Option<Result<(Definitions, String), MusterError>> {
    let text = crate::platform::fs::read_to_string(state_dir.join(CACHE_FILE)).ok()?;
    Some(open(&text))
}

/// Why the cached definitions are not used, when they exist but fail to
/// verify or parse (for `doctor`).
pub fn cache_problem(state_dir: &Path) -> Option<String> {
    match read_cache(state_dir)? {
        Ok(_) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// Forget what this process loaded (after a download).
fn reload() {
    *ACTIVE.write().expect("definitions lock") = None;
    LAYOUTS.lock().expect("layouts lock").clear();
}

/// Executable of an installed agent: Muster's pinned bin dir first, then PATH.
pub fn executable(binary: &str) -> Option<PathBuf> {
    crate::installer::bin_dir()
        .ok()
        .map(|dir| dir.join(binary))
        .filter(|path| crate::platform::is_file(&path))
        .or_else(|| crate::machine::find_executable(binary))
}

/// Executable name of `adapter`'s agent: the `bin` pinned in `muster.lock`,
/// else the adapter's default.
pub fn binary_name(adapter: &Adapter) -> String {
    CONFIG_DIR
        .get()
        .and_then(|dir| crate::installer::Lock::load_or_default(dir).ok())
        .and_then(|lock| {
            lock.agents
                .get(adapter.id)
                .map(|pin| crate::installer::default_bin(adapter.id, pin).to_owned())
        })
        .unwrap_or_else(|| adapter.binary.to_owned())
}

/// Installed version of `adapter`'s agent. Read again whenever the
/// executable changes (an agent installed or upgraded during this process).
pub fn installed_version(adapter: &Adapter) -> Option<Version> {
    let exe = executable(&binary_name(adapter))?;
    // A symlink switched to another release is another file, and the pin can
    // name the version of a silent executable.
    let real = crate::platform::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
    let lock = CONFIG_DIR
        .get()
        .and_then(|dir| mtime(&dir.join("muster.lock")));
    let stamp = (
        real.clone(),
        mtime(&real),
        crate::platform::fs::metadata(&real)
            .map(|m| m.len())
            .unwrap_or_default(),
        lock,
    );
    if let Some((seen, version)) = VERSIONS.lock().expect("versions lock").get(&exe) {
        if *seen == stamp {
            return *version;
        }
    }
    let version = crate::machine::version_output(&exe)
        .ok()
        .and_then(|line| parse_version(&line))
        .or_else(|| pinned_version(adapter));
    VERSIONS
        .lock()
        .expect("versions lock")
        .insert(exe, (stamp, version));
    version
}

/// The version pinned in `muster.lock`, when the installed executable is
/// that pin's artifact (same checksum fallback as the installer's).
fn pinned_version(adapter: &Adapter) -> Option<Version> {
    let lock = crate::installer::Lock::load_or_default(CONFIG_DIR.get()?).ok()?;
    let pin = lock.agents.get(adapter.id)?;
    let bin_dir = crate::installer::bin_dir().ok()?;
    crate::installer::installed_version(adapter.id, pin, &bin_dir)
        .ok()
        .flatten()
        .and_then(|v| parse_series(&v).map(|(v, _)| v))
}

/// Every path (user or project) this file had in the logical layout or in
/// any layout of the definitions in use, relative to its base.
pub fn known_locations(adapter: &Adapter, file: &ManagedFile, project: bool) -> Vec<&'static str> {
    let mut found: Vec<&'static str> = if project {
        file.project.into_iter().collect()
    } else {
        vec![file.path]
    };
    if let Some(agent) = active().definitions.agent(adapter.id) {
        for layout in &agent.layouts {
            if let Some(over) = layout.files.get(file.path) {
                let path = if project { &over.project } else { &over.path };
                if let Some(path) = path {
                    if !found.contains(&path.as_str()) {
                        found.push(leak(path));
                    }
                }
            }
        }
    }
    found
}

/// The native layout of `adapter`'s installed version; `None` = the logical
/// layout as is (no layouts, no installed agent, or no matching range).
pub fn layout(adapter: &Adapter) -> Option<Arc<ResolvedLayout>> {
    let active = active();
    let agent = active.definitions.agent(adapter.id)?;
    if agent.layouts.is_empty() {
        return None;
    }
    let installed = installed_version(adapter);
    let serial = active.definitions.serial;
    if let Some((of, version, cached)) = LAYOUTS.lock().expect("layouts lock").get(adapter.id) {
        if *of == serial && *version == installed {
            return cached.clone();
        }
    }
    let resolved = installed.and_then(|version| {
        agent
            .layouts
            .iter()
            .rev()
            .find(|l| range_matches(&l.versions, version).unwrap_or(false))
            .map(|l| Arc::new(ResolvedLayout::new(l, version)))
    });
    LAYOUTS
        .lock()
        .expect("layouts lock")
        .insert(adapter.id, (serial, installed, resolved.clone()));
    resolved
}

/// The adapter that declares `file` (user paths are unique per adapter).
fn owner(file: &ManagedFile) -> Option<&'static Adapter> {
    ADAPTERS.iter().copied().find(|a| {
        a.files
            .iter()
            .any(|f| f.base == file.base && f.path == file.path)
    })
}

pub(super) fn native_path(file: &ManagedFile) -> &'static str {
    owner(file)
        .and_then(layout)
        .and_then(|l| l.path(file.path))
        .unwrap_or(file.path)
}

pub(super) fn native_project(file: &ManagedFile) -> Option<&'static str> {
    let project = file.project?;
    Some(
        owner(file)
            .and_then(layout)
            .and_then(|l| l.project(file.path))
            .unwrap_or(project),
    )
}

// ---------------------------------------------------------------------------
// Translation between the logical and native layouts
// ---------------------------------------------------------------------------

/// A [`Layout`] picked for one installed version, with paths as `'static`
/// strings like the rest of the adapter tables (leaked once per process).
#[derive(Debug, Clone)]
pub struct ResolvedLayout {
    pub versions: String,
    pub version: Version,
    pub note: Option<String>,
    files: BTreeMap<String, (Option<&'static str>, Option<&'static str>)>,
    dirs: Vec<(&'static str, &'static str)>,
    rewrites: Vec<Rewrite>,
}

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

impl ResolvedLayout {
    pub fn new(layout: &Layout, version: Version) -> Self {
        Self {
            versions: layout.versions.clone(),
            version,
            note: layout.note.clone(),
            files: layout
                .files
                .iter()
                .map(|(logical, over)| {
                    (
                        logical.clone(),
                        (
                            over.path.as_deref().map(leak),
                            over.project.as_deref().map(leak),
                        ),
                    )
                })
                .collect(),
            dirs: layout
                .dirs
                .iter()
                .map(|(from, to)| (leak(from), leak(to)))
                .collect(),
            rewrites: layout.rewrites.clone(),
        }
    }

    pub fn path(&self, logical: &str) -> Option<&'static str> {
        self.files.get(logical).and_then(|(path, _)| *path)
    }

    pub fn project(&self, logical: &str) -> Option<&'static str> {
        self.files.get(logical).and_then(|(_, project)| *project)
    }

    /// Native directory for a logical one (skills, subagents).
    pub fn dir(&self, logical: &'static str) -> &'static str {
        self.dirs
            .iter()
            .find(|(from, _)| *from == logical)
            .map_or(logical, |(_, to)| to)
    }

    /// A render-time path under a moved directory, rewritten.
    pub fn tree_path(&self, path: &str) -> Option<String> {
        self.dirs.iter().find_map(|(from, to)| {
            path.strip_prefix(from)
                .filter(|rest| rest.starts_with('/'))
                .map(|rest| format!("{to}{rest}"))
        })
    }

    fn rewrites_for<'a>(
        &'a self,
        file: &'a ManagedFile,
        project: bool,
    ) -> impl DoubleEndedIterator<Item = &'a Rewrite> + 'a {
        self.rewrites
            .iter()
            .filter(move |r| r.file() == file.path && r.scope().applies(project))
    }

    /// Rendered (logical) contents -> what the agent reads.
    pub fn to_native(
        &self,
        file: &ManagedFile,
        project: bool,
        text: &str,
    ) -> Result<String, MusterError> {
        let rewrites: Vec<_> = self.rewrites_for(file, project).collect();
        translate(file, text, &rewrites, true)
    }

    /// The agent's file -> the logical contents render expects.
    pub fn to_logical(
        &self,
        file: &ManagedFile,
        project: bool,
        text: &str,
    ) -> Result<String, MusterError> {
        let rewrites: Vec<_> = self.rewrites_for(file, project).rev().collect();
        translate(file, text, &rewrites, false)
    }

    /// Native ownership for logical `owned` keys of a rendered file: each key
    /// where it moved, plus every part of it a rewrite moved out of it, so
    /// removing the entry later removes those parts too.
    pub fn native_owned(
        &self,
        file: &ManagedFile,
        project: bool,
        logical: &str,
        owned: &[Vec<String>],
    ) -> Vec<Vec<String>> {
        let rewrites: Vec<&Rewrite> = self.rewrites_for(file, project).collect();
        let tracked = match file.format {
            FileFormat::Json => serde_json::from_str::<Value>(logical)
                .ok()
                .map(|v| track_moves(JsonTree(v), &rewrites, owned)),
            FileFormat::Toml => logical
                .parse::<toml_edit::DocumentMut>()
                .ok()
                .map(|d| track_moves(TomlTree(d), &rewrites, owned)),
            _ => None,
        };
        tracked.unwrap_or_else(|| {
            owned
                .iter()
                .map(|key| self.native_key(file, project, key))
                .collect()
        })
    }

    /// Logical parents whose entries move elsewhere (non-wildcard `from`s).
    pub fn moved_parents(&self, file: &ManagedFile, project: bool) -> Vec<Vec<String>> {
        self.rewrites_for(file, project)
            .filter_map(|r| match r {
                Rewrite::Move { from, .. } if !from.iter().any(|s| s == "*") => Some(from.clone()),
                _ => None,
            })
            .collect()
    }

    /// Where a logical key path (one Muster owns) lives in the agent's file,
    /// so ownership records name exactly the moved entries, never the whole
    /// table they moved into.
    pub fn native_key(&self, file: &ManagedFile, project: bool, key: &[String]) -> Vec<String> {
        let mut key = key.to_vec();
        for rewrite in self.rewrites_for(file, project) {
            let Rewrite::Move { from, to, .. } = rewrite else {
                continue;
            };
            if key.len() < from.len() || !from.iter().zip(&key).all(|(p, k)| p == "*" || p == k) {
                continue;
            }
            let mut bound = from
                .iter()
                .zip(&key)
                .filter(|(p, _)| *p == "*")
                .map(|(_, k)| k.clone())
                .collect::<Vec<_>>()
                .into_iter();
            let mut moved: Vec<String> = to
                .iter()
                .map(|seg| {
                    if seg == "*" {
                        bound.next().unwrap_or_default()
                    } else {
                        seg.clone()
                    }
                })
                .collect();
            moved.extend_from_slice(&key[from.len()..]);
            key = moved;
        }
        key
    }
}

/// Entries the user wrote under `parent` in a file the installed agent no
/// longer reads (Muster's own entries, `owned`, are cleaned up separately).
pub fn left_behind(
    format: FileFormat,
    text: &str,
    parent: &[String],
    owned: &[Vec<String>],
) -> Vec<String> {
    let keys = match format {
        FileFormat::Json => serde_json::from_str::<Value>(text)
            .ok()
            .map(JsonTree)
            .map(|t| t.keys(parent)),
        FileFormat::Toml => text
            .parse::<toml_edit::DocumentMut>()
            .ok()
            .map(TomlTree)
            .map(|t| t.keys(parent)),
        _ => None,
    };
    keys.unwrap_or_default()
        .into_iter()
        .filter(|k| {
            let mut path = parent.to_vec();
            path.push(k.clone());
            !owned.contains(&path)
        })
        .collect()
}

fn translate(
    file: &ManagedFile,
    text: &str,
    rewrites: &[&Rewrite],
    forward: bool,
) -> Result<String, MusterError> {
    if rewrites.is_empty() || text.trim().is_empty() {
        return Ok(text.to_owned());
    }
    let unparsable = |why: String| MusterError::InvalidConfig {
        message: format!(
            "cannot translate {} for this agent version: {why}; file left untouched",
            file.path
        ),
        path: Some(file.path.to_owned()),
    };
    match file.format {
        FileFormat::Json => {
            let mut tree = JsonTree(
                serde_json::from_str::<Value>(text).map_err(|e| unparsable(e.to_string()))?,
            );
            if !tree.0.is_object() {
                return Err(unparsable("expected a JSON object".into()));
            }
            if !apply(&mut tree, rewrites, forward).map_err(unparsable)? {
                return Ok(text.to_owned());
            }
            let mut out = serde_json::to_string_pretty(&tree.0).expect("JSON serializes");
            out.push('\n');
            Ok(out)
        }
        FileFormat::Toml => {
            let mut tree = TomlTree(
                text.parse::<toml_edit::DocumentMut>()
                    .map_err(|e| unparsable(e.to_string()))?,
            );
            if !apply(&mut tree, rewrites, forward).map_err(unparsable)? {
                return Ok(text.to_owned());
            }
            Ok(tree.0.to_string())
        }
        _ => Ok(text.to_owned()),
    }
}

/// Apply rewrites in one direction; whether anything changed. A value in
/// the way of a move (a scalar where an object must go) stops the
/// translation instead of being overwritten.
fn apply<T: Tree>(tree: &mut T, rewrites: &[&Rewrite], forward: bool) -> Result<bool, String> {
    let mut changed = false;
    for rewrite in rewrites {
        match rewrite {
            Rewrite::Move {
                from, to, values, ..
            } => {
                let (src, dst) = if forward { (from, to) } else { (to, from) };
                let values: BTreeMap<&str, &str> = if forward {
                    values
                        .iter()
                        .map(|(a, b)| (a.as_str(), b.as_str()))
                        .collect()
                } else {
                    values
                        .iter()
                        .map(|(a, b)| (b.as_str(), a.as_str()))
                        .collect()
                };
                for concrete in expand(tree, src) {
                    let bindings: Vec<&String> = src
                        .iter()
                        .zip(&concrete)
                        .filter(|(pattern, _)| *pattern == "*")
                        .map(|(_, key)| key)
                        .collect();
                    let mut bound = bindings.into_iter();
                    let target: Vec<String> = dst
                        .iter()
                        .map(|seg| {
                            if seg == "*" {
                                bound.next().cloned().unwrap_or_default()
                            } else {
                                seg.clone()
                            }
                        })
                        .collect();
                    if target == concrete {
                        // Same place: only the value spelling can change.
                        if let Some(old) = tree.get_str(&concrete) {
                            if let Some(new) = values.get(old.as_str()) {
                                tree.set_str(&concrete, new);
                                changed = true;
                            }
                        }
                        continue;
                    }
                    let blocked = tree
                        .node(&concrete)
                        .and_then(|node| tree.blocked(&target, node));
                    if let Some(blocked) = blocked {
                        return Err(format!(
                            "`{}` holds a value where `{}` must go",
                            blocked.join("."),
                            target.join(".")
                        ));
                    }
                    if let Some(mut node) = tree.take(&concrete) {
                        T::map_str(&mut node, &values);
                        tree.put(&target, node);
                        changed = true;
                    }
                }
            }
            Rewrite::Set { path, value, .. } => {
                let (parent, key) = path.split_at(path.len() - 1);
                if forward {
                    for concrete in expand(tree, parent) {
                        let mut at = concrete.clone();
                        at.push(key[0].clone());
                        if tree.is_object(&concrete) && !tree.exists(&at) {
                            tree.insert_scalar(&at, value);
                            changed = true;
                        }
                    }
                } else {
                    for concrete in expand(tree, path) {
                        if tree.equals(&concrete, value) {
                            tree.take(&concrete);
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    Ok(changed)
}

/// Concrete key paths matching `pattern` in `tree` (`*` = every key).
fn expand<T: Tree>(tree: &T, pattern: &[String]) -> Vec<Vec<String>> {
    let mut found = vec![Vec::new()];
    for seg in pattern {
        let mut next = Vec::new();
        for prefix in found {
            if seg == "*" {
                for key in tree.keys(&prefix) {
                    let mut p = prefix.clone();
                    p.push(key);
                    next.push(p);
                }
            } else {
                let mut p = prefix;
                p.push(seg.clone());
                if tree.exists(&p) {
                    next.push(p);
                }
            }
        }
        found = next;
    }
    found
}

/// Where each owned key and every part moved out of it end up once the moves
/// run in order over `tree` (the logical document), as one flat list.
fn track_moves<T: Tree>(
    mut tree: T,
    rewrites: &[&Rewrite],
    owned: &[Vec<String>],
) -> Vec<Vec<String>> {
    let mut tracked: Vec<Vec<Vec<String>>> = owned.iter().map(|k| vec![k.clone()]).collect();
    for rewrite in rewrites {
        if let Rewrite::Move { from, to, .. } = rewrite {
            for source in expand(&tree, from) {
                let mut bound = source
                    .iter()
                    .zip(from)
                    .filter(|(_, p)| *p == "*")
                    .map(|(k, _)| k.clone());
                let dest: Vec<String> = to
                    .iter()
                    .map(|seg| {
                        if seg == "*" {
                            bound.next().unwrap_or_default()
                        } else {
                            seg.clone()
                        }
                    })
                    .collect();
                if dest == source {
                    continue;
                }
                for paths in &mut tracked {
                    let mut added = Vec::new();
                    for path in paths.iter_mut() {
                        if path.starts_with(&source) {
                            let mut moved = dest.clone();
                            moved.extend_from_slice(&path[source.len()..]);
                            *path = moved;
                        } else if source.starts_with(path) {
                            added.push(dest.clone());
                        }
                    }
                    paths.extend(added);
                }
            }
        }
        if apply(&mut tree, &[*rewrite], true).is_err() {
            break;
        }
    }
    let mut out: Vec<Vec<String>> = Vec::new();
    for path in tracked.into_iter().flatten() {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// The few tree operations rewrites need, over JSON and TOML documents.
trait Tree {
    type Node;
    fn keys(&self, path: &[String]) -> Vec<String>;
    fn exists(&self, path: &[String]) -> bool;
    fn is_object(&self, path: &[String]) -> bool;
    fn take(&mut self, path: &[String]) -> Option<Self::Node>;
    /// Insert at `path`, creating parents; objects merge (incoming wins).
    /// Callers check [`Tree::blocked`] first.
    fn put(&mut self, path: &[String], node: Self::Node);
    fn node(&self, path: &[String]) -> Option<&Self::Node>;
    /// Where `incoming` and `existing` disagree (a different value, or an
    /// object meeting a scalar), as a path below `at`; objects merge.
    fn conflict(
        existing: &Self::Node,
        incoming: &Self::Node,
        at: &mut Vec<String>,
    ) -> Option<Vec<String>>;
    /// The first key on the way to `path` that holds something `put` would
    /// have to overwrite: a non-object parent, or a value that differs from
    /// what is being moved there (at any depth).
    fn blocked(&self, path: &[String], incoming: &Self::Node) -> Option<Vec<String>> {
        for end in 1..path.len() {
            let prefix = &path[..end];
            if self.exists(prefix) && !self.is_object(prefix) {
                return Some(prefix.to_vec());
            }
        }
        let existing = self.node(path)?;
        Self::conflict(existing, incoming, &mut path.to_vec())
    }
    fn get_str(&self, path: &[String]) -> Option<String>;
    fn set_str(&mut self, path: &[String], value: &str);
    fn map_str(node: &mut Self::Node, values: &BTreeMap<&str, &str>);
    fn equals(&self, path: &[String], value: &Value) -> bool;
    fn insert_scalar(&mut self, path: &[String], value: &Value);
}

struct JsonTree(Value);

impl JsonTree {
    fn get(&self, path: &[String]) -> Option<&Value> {
        path.iter().try_fold(&self.0, |node, key| node.get(key))
    }

    fn get_mut(&mut self, path: &[String]) -> Option<&mut Value> {
        path.iter()
            .try_fold(&mut self.0, |node, key| node.get_mut(key))
    }
}

fn json_merge(existing: &mut Value, incoming: Value) {
    match (existing, incoming) {
        (Value::Object(existing), Value::Object(incoming)) => {
            for (k, v) in incoming {
                match existing.get_mut(&k) {
                    Some(child) => json_merge(child, v),
                    None => {
                        existing.insert(k, v);
                    }
                }
            }
        }
        (existing, incoming) => *existing = incoming,
    }
}

impl Tree for JsonTree {
    type Node = Value;

    fn node(&self, path: &[String]) -> Option<&Value> {
        self.get(path)
    }

    fn conflict(existing: &Value, incoming: &Value, at: &mut Vec<String>) -> Option<Vec<String>> {
        match (existing, incoming) {
            (Value::Object(e), Value::Object(i)) => i.iter().find_map(|(k, v)| {
                let child = e.get(k)?;
                at.push(k.clone());
                let found = Self::conflict(child, v, at);
                at.pop();
                found
            }),
            (e, i) if e == i => None,
            _ => Some(at.clone()),
        }
    }

    fn keys(&self, path: &[String]) -> Vec<String> {
        self.get(path)
            .and_then(Value::as_object)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn exists(&self, path: &[String]) -> bool {
        self.get(path).is_some()
    }

    fn is_object(&self, path: &[String]) -> bool {
        self.get(path).is_some_and(Value::is_object)
    }

    fn take(&mut self, path: &[String]) -> Option<Value> {
        let (key, parent) = path.split_last()?;
        self.get_mut(parent)?.as_object_mut()?.remove(key)
    }

    fn put(&mut self, path: &[String], node: Value) {
        let Some((key, parent)) = path.split_last() else {
            return;
        };
        let mut at = &mut self.0;
        for seg in parent {
            if !at.is_object() {
                *at = Value::Object(Default::default());
            }
            at = at
                .as_object_mut()
                .expect("object")
                .entry(seg.clone())
                .or_insert_with(|| Value::Object(Default::default()));
        }
        if !at.is_object() {
            *at = Value::Object(Default::default());
        }
        let map = at.as_object_mut().expect("object");
        match map.get_mut(key) {
            Some(existing) => json_merge(existing, node),
            None => {
                map.insert(key.clone(), node);
            }
        }
    }

    fn get_str(&self, path: &[String]) -> Option<String> {
        self.get(path).and_then(Value::as_str).map(str::to_owned)
    }

    fn set_str(&mut self, path: &[String], value: &str) {
        if let Some(node) = self.get_mut(path) {
            *node = Value::String(value.to_owned());
        }
    }

    fn map_str(node: &mut Value, values: &BTreeMap<&str, &str>) {
        if let Some(new) = node.as_str().and_then(|old| values.get(old)) {
            *node = Value::String((*new).to_owned());
        }
    }

    fn equals(&self, path: &[String], value: &Value) -> bool {
        self.get(path) == Some(value)
    }

    fn insert_scalar(&mut self, path: &[String], value: &Value) {
        self.put(path, value.clone());
    }
}

struct TomlTree(toml_edit::DocumentMut);

impl TomlTree {
    fn get(&self, path: &[String]) -> Option<&toml_edit::Item> {
        let (first, rest) = path.split_first()?;
        rest.iter().try_fold(self.0.get(first)?, |item, key| {
            item.as_table_like()?.get(key)
        })
    }

    fn get_mut(&mut self, path: &[String]) -> Option<&mut toml_edit::Item> {
        let (first, rest) = path.split_first()?;
        rest.iter().try_fold(self.0.get_mut(first)?, |item, key| {
            item.as_table_like_mut()?.get_mut(key)
        })
    }

    fn table_mut(&mut self, path: &[String]) -> Option<&mut dyn toml_edit::TableLike> {
        if path.is_empty() {
            return Some(self.0.as_table_mut());
        }
        self.get_mut(path)?.as_table_like_mut()
    }
}

fn toml_scalar(value: &Value) -> Option<toml_edit::Item> {
    match value {
        Value::String(s) => Some(toml_edit::value(s.clone())),
        Value::Bool(b) => Some(toml_edit::value(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(toml_edit::value)
            .or_else(|| n.as_f64().map(toml_edit::value)),
        _ => None,
    }
}

fn toml_merge(existing: &mut toml_edit::Item, incoming: toml_edit::Item) {
    if existing.is_table_like() && incoming.is_table_like() {
        let existing = existing.as_table_like_mut().expect("table");
        if let Some(incoming) = incoming.as_table_like() {
            for (k, v) in incoming.iter() {
                match existing.get_mut(k) {
                    Some(child) => toml_merge(child, v.clone()),
                    None => {
                        existing.insert(k, v.clone());
                    }
                }
            }
        }
    } else {
        *existing = incoming;
    }
}

/// A value or an array of tables, as comparable text.
fn toml_node_text(item: &toml_edit::Item) -> Option<String> {
    match item {
        toml_edit::Item::ArrayOfTables(tables) => {
            let mut array = tables.clone().into_array();
            array.fmt();
            Some(array.to_string())
        }
        _ => toml_scalar_text(item),
    }
}

fn toml_scalar_text(item: &toml_edit::Item) -> Option<String> {
    item.as_value()
        .map(|v| v.clone().decorated("", "").to_string())
}

impl Tree for TomlTree {
    type Node = toml_edit::Item;

    fn node(&self, path: &[String]) -> Option<&toml_edit::Item> {
        self.get(path)
    }

    fn conflict(
        existing: &toml_edit::Item,
        incoming: &toml_edit::Item,
        at: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        match (existing.as_table_like(), incoming.as_table_like()) {
            (Some(e), Some(i)) => i.iter().find_map(|(k, v)| {
                let child = e.get(k)?;
                at.push(k.to_owned());
                let found = Self::conflict(child, v, at);
                at.pop();
                found
            }),
            (None, None) => match (toml_node_text(existing), toml_node_text(incoming)) {
                (Some(a), Some(b)) if a == b => None,
                _ => Some(at.clone()),
            },
            _ => Some(at.clone()),
        }
    }

    fn keys(&self, path: &[String]) -> Vec<String> {
        let table = if path.is_empty() {
            Some(self.0.as_table() as &dyn toml_edit::TableLike)
        } else {
            self.get(path).and_then(toml_edit::Item::as_table_like)
        };
        table
            .map(|t| t.iter().map(|(k, _)| k.to_owned()).collect())
            .unwrap_or_default()
    }

    fn exists(&self, path: &[String]) -> bool {
        self.get(path).is_some_and(|item| !item.is_none())
    }

    fn is_object(&self, path: &[String]) -> bool {
        path.is_empty() || self.get(path).is_some_and(toml_edit::Item::is_table_like)
    }

    fn take(&mut self, path: &[String]) -> Option<toml_edit::Item> {
        let (key, parent) = path.split_last()?;
        self.table_mut(parent)?.remove(key)
    }

    fn put(&mut self, path: &[String], node: toml_edit::Item) {
        let Some((key, parent)) = path.split_last() else {
            return;
        };
        let mut table: &mut dyn toml_edit::TableLike = self.0.as_table_mut();
        for seg in parent {
            if !table.get(seg).is_some_and(toml_edit::Item::is_table_like) {
                let mut new = toml_edit::Table::new();
                new.set_implicit(true);
                table.insert(seg, toml_edit::Item::Table(new));
            }
            table = table
                .get_mut(seg)
                .and_then(toml_edit::Item::as_table_like_mut)
                .expect("table just ensured");
        }
        // An inline table converts a standard table it receives to inline.
        match table.get_mut(key) {
            Some(existing) if !existing.is_none() => toml_merge(existing, node),
            _ => {
                table.insert(key, node);
            }
        }
    }

    fn get_str(&self, path: &[String]) -> Option<String> {
        self.get(path)
            .and_then(toml_edit::Item::as_str)
            .map(str::to_owned)
    }

    fn set_str(&mut self, path: &[String], value: &str) {
        if let Some(item) = self.get_mut(path) {
            *item = toml_edit::value(value);
        }
    }

    fn map_str(node: &mut toml_edit::Item, values: &BTreeMap<&str, &str>) {
        if let Some(new) = node.as_str().and_then(|old| values.get(old)) {
            *node = toml_edit::value(*new);
        }
    }

    fn equals(&self, path: &[String], value: &Value) -> bool {
        let Some(item) = self.get(path) else {
            return false;
        };
        match value {
            Value::String(s) => item.as_str() == Some(s),
            Value::Bool(b) => item.as_bool() == Some(*b),
            Value::Number(n) => {
                n.as_i64().is_some_and(|n| item.as_integer() == Some(n))
                    || n.as_f64().is_some_and(|n| item.as_float() == Some(n))
            }
            _ => false,
        }
    }

    fn insert_scalar(&mut self, path: &[String], value: &Value) {
        if let Some(item) = toml_scalar(value) {
            self.put(path, item);
        }
    }
}

// ---------------------------------------------------------------------------
// Updates
// ---------------------------------------------------------------------------

/// Where the published envelope lives (the release origin can be pointed at
/// a test server or directory, as for `muster self update`).
pub(crate) fn url() -> Result<(String, crate::installer::FetchPolicy), MusterError> {
    let (origin, policy) = crate::commands::self_update::origin()?;
    Ok((
        format!("{origin}/releases/download/{RELEASE_TAG}/{ASSET}"),
        policy,
    ))
}

fn now() -> u64 {
    crate::platform::time::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Status {
    checked_at: u64,
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn read_status(state_dir: &Path) -> Option<Status> {
    serde_json::from_str(&crate::platform::fs::read_to_string(state_dir.join(STATUS_FILE)).ok()?)
        .ok()
}

fn write_status(state_dir: &Path, status: &Status) {
    if crate::lock::create_private_dir(state_dir).is_ok() {
        let _ = write_atomic(
            &state_dir.join(STATUS_FILE),
            &serde_json::to_string(status).expect("status serializes"),
        );
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<(), MusterError> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp-{}", crate::platform::process::id()));
    let tmp = PathBuf::from(tmp);
    crate::platform::fs::write(&tmp, text)
        .and_then(|()| crate::platform::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = crate::platform::fs::remove_file(&tmp);
            MusterError::Operational(format!("cannot write {}: {e}", path.display()))
        })
}

/// Download the published definitions and adopt them when they verify and
/// are newer than the ones in use. Never makes things older.
pub fn update(state_dir: &Path, dry_run: bool) -> Result<Value, MusterError> {
    let result = fetch_and_adopt(state_dir, dry_run);
    if !dry_run {
        write_status(
            state_dir,
            &Status {
                checked_at: now(),
                ok: result.is_ok(),
                error: result.as_ref().err().map(ToString::to_string),
            },
        );
    }
    result
}

fn fetch_and_adopt(state_dir: &Path, dry_run: bool) -> Result<Value, MusterError> {
    let (url, policy) = url()?;
    let bytes = crate::installer::fetch_with(&url, policy)?;
    if bytes.len() > MAX_BYTES {
        return Err(MusterError::Security(format!(
            "adapter definitions from {url} exceed {MAX_BYTES} bytes; ignored"
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| MusterError::Security(format!("{url} is not UTF-8 text; ignored")))?;
    let (definitions, key) = open(&text)?;
    let current = active();
    let previous = current.definitions.serial;
    let newer = definitions.serial > previous;
    if newer && !dry_run {
        crate::lock::create_private_dir(state_dir)?;
        write_atomic(&state_dir.join(CACHE_FILE), &text)?;
        reload();
    }
    Ok(json!({
        "url": url,
        "updated": newer && !dry_run,
        "update_available": newer,
        "serial": definitions.serial,
        "previous_serial": previous,
        "published": definitions.published,
        "signer": signing::fingerprint(&key),
        "dry_run": dry_run,
    }))
}

/// `muster sync`'s check: at most daily (hourly after a failure), never
/// fatal, off with `MUSTER_ADAPTER_DEFINITIONS_UPDATE=off`.
pub fn refresh_if_due(state_dir: &Path) -> (Option<Value>, Option<Diagnostic>) {
    if crate::platform::env::var(UPDATE_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("off")) {
        return (None, None);
    }
    if let Some(status) = read_status(state_dir) {
        let wait = if status.ok { REFRESH_SECS } else { RETRY_SECS };
        if now().saturating_sub(status.checked_at) < wait {
            return (None, None);
        }
    }
    match update(state_dir, false) {
        Ok(value) => (Some(value), None),
        Err(error) => (
            None,
            Some(
                Diagnostic::new(
                    Severity::Warning,
                    "adapter_definitions_update_failed",
                    format!("could not update adapter definitions: {error}; the ones in use stay"),
                )
                .with_suggestion("run `muster agents definitions update` to retry"),
            ),
        ),
    }
}

/// Status of the definitions for `muster agents definitions` and `doctor`.
pub fn describe(state_dir: &Path) -> Value {
    let active = active();
    let status = read_status(state_dir);
    let agents: Vec<Value> = ADAPTERS
        .iter()
        .filter_map(|adapter| {
            let agent = active.definitions.agent(adapter.id)?;
            let layout = layout(adapter);
            Some(json!({
                "id": adapter.id,
                "min_version": agent.min_version,
                "tested": agent.tested,
                "layouts": agent.layouts.iter().map(|l| &l.versions).collect::<Vec<_>>(),
                "active_layout": layout.as_ref().map(|l| json!({
                    "versions": l.versions,
                    "installed_version": format_version(l.version),
                    "note": l.note,
                })),
            }))
        })
        .collect();
    json!({
        "serial": active.definitions.serial,
        "published": active.definitions.published,
        "source": active.source,
        "embedded_serial": embedded().serial,
        "last_check": status.map(|s| json!({
            "checked_at": s.checked_at,
            "ok": s.ok,
            "error": s.error,
        })),
        "cache_problem": cache_problem(state_dir),
        "agents": agents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{claude, codex, hermes};

    fn layout(json: Value) -> ResolvedLayout {
        let layout: Layout = serde_json::from_value(json).unwrap();
        ResolvedLayout::new(&layout, (3, 0, 0))
    }

    fn mcp_file() -> &'static ManagedFile {
        claude::ADAPTER.file(".claude.json")
    }

    #[test]
    fn compiled_in_definitions_cover_every_adapter() {
        let definitions = embedded();
        assert_eq!(definitions.schema, SCHEMA);
        for adapter in ADAPTERS {
            let agent = definitions.agent(adapter.id).expect("definition");
            assert!(parse_series(&agent.min_version).is_some(), "{}", adapter.id);
        }
        assert!(TRUSTED_KEYS
            .iter()
            .all(|k| signing::parse_public(k).is_ok()));
    }

    #[test]
    fn versions_ranges_and_tested_series() {
        assert_eq!(parse_version("2.1.0 (Claude Code)"), Some((2, 1, 0)));
        assert_eq!(
            parse_version("Hermes Agent v0.23.6 (2026.9.24)"),
            Some((0, 23, 6))
        );
        assert_eq!(parse_version("built 2026"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert!(range_matches(">=3.0.0 <4", (3, 5, 1)).unwrap());
        assert!(!range_matches(">=3.0.0, <4", (4, 0, 0)).unwrap());
        assert!(range_matches("*", (0, 0, 1)).unwrap());
        assert!(range_matches("~3", (3, 0, 0)).is_err());
        assert!(range_matches("", (3, 0, 0)).is_err());
        let tested = Tested {
            min: "1.0.0".into(),
            max: "2.1".into(),
        };
        assert!(tested.contains((2, 1, 999)));
        assert!(!tested.contains((2, 2, 0)));
        assert!(!tested.contains((0, 9, 0)));
        assert_eq!(tested.describe(), "1.0.0 to 2.1.x");
        let exact = Tested {
            min: "0.1".into(),
            max: "0.174.2".into(),
        };
        assert!(exact.contains((0, 174, 2)) && !exact.contains((0, 174, 3)));
    }

    #[test]
    fn json_rewrites_round_trip_and_keep_user_keys() {
        let layout = layout(json!({
            "versions": ">=3",
            "rewrites": [
                {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["mcp", "servers"]},
                {"op": "move", "file": ".claude.json", "from": ["mcp", "servers", "*", "type"],
                 "to": ["mcp", "servers", "*", "transport"], "values": {"http": "streamable-http"}},
                {"op": "set", "file": ".claude.json", "path": ["mcp", "version"], "value": 2}
            ]
        }));
        let logical =
            r#"{"theme":"dark","mcpServers":{"a":{"type":"http","url":"u"},"b":{"command":"x"}}}"#;
        let native = layout.to_native(mcp_file(), false, logical).unwrap();
        let parsed: Value = serde_json::from_str(&native).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert!(parsed.get("mcpServers").is_none());
        assert_eq!(
            parsed["mcp"]["servers"]["a"]["transport"],
            "streamable-http"
        );
        assert!(parsed["mcp"]["servers"]["a"].get("type").is_none());
        assert_eq!(parsed["mcp"]["servers"]["b"]["command"], "x");
        assert_eq!(parsed["mcp"]["version"], 2);
        let back: Value =
            serde_json::from_str(&layout.to_logical(mcp_file(), false, &native).unwrap()).unwrap();
        assert_eq!(
            back["mcpServers"],
            serde_json::from_str::<Value>(logical).unwrap()["mcpServers"]
        );
        assert!(back["mcp"].get("version").is_none());
        // A file with nothing to translate is returned byte for byte.
        let untouched = "{ \"theme\":  \"dark\" }";
        assert_eq!(
            layout.to_logical(mcp_file(), false, untouched).unwrap(),
            untouched
        );
        // Scopes: a user-only rewrite leaves project files alone.
        let user_only = self::layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["servers"], "scope": "user"}
        ]}));
        assert_eq!(
            user_only.to_native(mcp_file(), true, logical).unwrap(),
            logical
        );
    }

    #[test]
    fn old_format_entries_merge_into_the_new_location() {
        let layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["servers"]}
        ]}));
        // The user's file still has an entry under the old key and one under
        // the new key: render sees both, the native file keeps both under the new key.
        let native = r#"{"mcpServers":{"old":{"command":"o"}},"servers":{"new":{"command":"n"}}}"#;
        let logical: Value =
            serde_json::from_str(&layout.to_logical(mcp_file(), false, native).unwrap()).unwrap();
        assert_eq!(logical["mcpServers"]["old"]["command"], "o");
        assert_eq!(logical["mcpServers"]["new"]["command"], "n");
        let out: Value = serde_json::from_str(
            &layout
                .to_native(mcp_file(), false, &logical.to_string())
                .unwrap(),
        )
        .unwrap();
        assert!(out.get("mcpServers").is_none());
        assert_eq!(out["servers"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn toml_rewrites_keep_comments() {
        let file = codex::ADAPTER.file(".codex/config.toml");
        let layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".codex/config.toml", "from": ["mcp_servers"], "to": ["mcp", "servers"]},
            {"op": "set", "file": ".codex/config.toml", "path": ["mcp", "servers", "*", "enabled"], "value": true}
        ]}));
        let logical = "# mine\nmodel = \"m\"\n\n[mcp_servers.a]\ncommand = \"x\"\n";
        let native = layout.to_native(file, false, logical).unwrap();
        assert!(native.contains("# mine"), "{native}");
        let doc: toml::Table = native.parse().unwrap();
        assert_eq!(doc["mcp"]["servers"]["a"]["command"].as_str(), Some("x"));
        assert_eq!(doc["mcp"]["servers"]["a"]["enabled"].as_bool(), Some(true));
        assert!(doc.get("mcp_servers").is_none());
        let back: toml::Table = layout
            .to_logical(file, false, &native)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(back["mcp_servers"]["a"]["command"].as_str(), Some("x"));
        assert!(back["mcp_servers"]["a"].get("enabled").is_none());
    }

    #[test]
    fn moved_files_and_directories() {
        let layout = layout(json!({
            "versions": ">=3",
            "files": {".claude.json": {"path": ".claude/mcp.json"}},
            "dirs": {".claude/skills": ".claude/agent-skills"}
        }));
        assert_eq!(layout.path(".claude.json"), Some(".claude/mcp.json"));
        assert_eq!(layout.project(".claude.json"), None);
        assert_eq!(layout.dir(".claude/skills"), ".claude/agent-skills");
        assert_eq!(layout.dir(".claude/agents"), ".claude/agents");
        assert_eq!(
            layout.tree_path(".claude/skills/x/SKILL.md").as_deref(),
            Some(".claude/agent-skills/x/SKILL.md")
        );
        assert_eq!(layout.tree_path(".claude/skillsets/x"), None);
    }

    fn with_layout(layout: Value) -> String {
        let mut definitions: Value = serde_json::from_str(EMBEDDED).unwrap();
        definitions["agents"]["claude"]["layouts"] = json!([layout]);
        definitions.to_string()
    }

    #[test]
    fn invalid_layouts_are_rejected() {
        let rejected = |layout: Value, why: &str| {
            let error = Definitions::parse(&with_layout(layout))
                .unwrap_err()
                .to_string();
            assert!(error.contains(why), "{error}");
        };
        rejected(
            json!({"versions": ">=3", "files": {".nope.json": {"path": "x"}}}),
            "manages no file",
        );
        rejected(
            json!({"versions": ">=3", "files": {".claude.json": {"path": "../x"}}}),
            "unsafe path",
        );
        rejected(
            json!({"versions": ">=3", "files": {".claude.json": {"path": "/etc/x"}}}),
            "unsafe path",
        );
        rejected(json!({"versions": "~3"}), "invalid version comparator");
        rejected(
            json!({"versions": "*", "rewrites": [{"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["s"]}]}),
            "shares its project file",
        );
        rejected(
            json!({"versions": "*", "rewrites": [{"op": "move", "file": ".claude/CLAUDE.md", "from": ["a"], "to": ["b"], "scope": "user"}]}),
            "not JSON or TOML",
        );
        rejected(
            json!({"versions": "*", "rewrites": [{"op": "move", "file": ".claude.json", "from": ["*"], "to": ["b"], "scope": "user"}]}),
            "same number of `*`",
        );
        rejected(json!({"versions": "*", "format": "yaml"}), "unknown field");
        let mut newer: Value = serde_json::from_str(EMBEDDED).unwrap();
        newer["schema"] = json!(SCHEMA + 1);
        assert!(Definitions::parse(&newer.to_string())
            .unwrap_err()
            .to_string()
            .contains("update Muster"));
        newer["schema"] = json!(SCHEMA);
        newer["min_muster"] = json!("99.0.0");
        assert!(Definitions::parse(&newer.to_string())
            .unwrap_err()
            .to_string()
            .contains("need Muster 99.0.0"));
        let mut missing: Value = serde_json::from_str(EMBEDDED).unwrap();
        missing["agents"]
            .as_object_mut()
            .unwrap()
            .remove(hermes::ADAPTER.id);
        assert!(Definitions::parse(&missing.to_string()).is_err());
    }

    #[test]
    fn moves_never_overwrite_values_in_their_way() {
        let json_layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["network", "servers"]}
        ]}));
        let error = json_layout
            .to_native(
                mcp_file(),
                false,
                r#"{"network":"disabled","mcpServers":{"a":{}}}"#,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("`network` holds a value"), "{error}");
        let file = codex::ADAPTER.file(".codex/config.toml");
        let toml_layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".codex/config.toml", "from": ["mcp_servers"], "to": ["mcp", "servers"]}
        ]}));
        let error = toml_layout
            .to_native(
                file,
                false,
                "mcp = \"off\"\n[mcp_servers.a]\ncommand = \"x\"\n",
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("`mcp` holds a value"), "{error}");
    }

    #[test]
    fn owned_keys_follow_their_moves() {
        let layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["network", "servers"]}
        ]}));
        let key = |k: &[&str]| k.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            layout.native_key(mcp_file(), false, &key(&["mcpServers", "files"])),
            key(&["network", "servers", "files"])
        );
        assert_eq!(
            layout.native_key(mcp_file(), false, &key(&["theme"])),
            key(&["theme"])
        );
    }

    #[test]
    fn files_cannot_move_onto_shared_or_other_agents_files() {
        let rejected = |agent: &str, layout: Value| {
            let mut definitions: Value = serde_json::from_str(EMBEDDED).unwrap();
            definitions["agents"][agent]["layouts"] = json!([layout]);
            let error = Definitions::parse(&definitions.to_string())
                .unwrap_err()
                .to_string();
            assert!(error.contains("another agent"), "{error}");
        };
        rejected(
            "cursor",
            json!({"versions": "*", "files": {".cursor/mcp.json": {"project": ".mcp.json"}}}),
        );
        rejected(
            "cursor",
            json!({"versions": "*", "files": {".cursor/mcp.json": {"project": "opencode.json"}}}),
        );
        rejected(
            "claude",
            json!({"versions": "*", "files": {".claude.json": {"path": ".codex/hooks.json"}}}),
        );
        // Two agents moving a file to the same new place.
        let mut definitions: Value = serde_json::from_str(EMBEDDED).unwrap();
        definitions["agents"]["claude"]["layouts"] =
            json!([{"versions": "*", "files": {".claude.json": {"path": "migrated.json"}}}]);
        definitions["agents"]["cursor"]["layouts"] =
            json!([{"versions": "*", "files": {".cursor/mcp.json": {"path": "migrated.json"}}}]);
        let error = Definitions::parse(&definitions.to_string())
            .unwrap_err()
            .to_string();
        assert!(error.contains("would be both"), "{error}");
        // `~/.config/x` and `$XDG_CONFIG_HOME/x` are one file by default.
        let mut definitions: Value = serde_json::from_str(EMBEDDED).unwrap();
        definitions["agents"]["claude"]["layouts"] = json!([{"versions": "*",
            "files": {".claude.json": {"path": ".config/migrated.json"}}}]);
        definitions["agents"]["opencode"]["layouts"] = json!([{"versions": "*",
            "files": {"opencode/opencode.json": {"path": "migrated.json"}}}]);
        let error = Definitions::parse(&definitions.to_string())
            .unwrap_err()
            .to_string();
        assert!(error.contains("would be both"), "{error}");
        // Another spelling of a path never slips past those checks.
        for spelling in [
            ".cursor//mcp.json",
            "./.cursor/mcp.json",
            ".cursor/mcp.json/",
        ] {
            let mut definitions: Value = serde_json::from_str(EMBEDDED).unwrap();
            definitions["agents"]["claude"]["layouts"] =
                json!([{"versions": "*", "files": {".claude.json": {"path": spelling}}}]);
            let error = Definitions::parse(&definitions.to_string())
                .unwrap_err()
                .to_string();
            assert!(error.contains("unsafe path"), "{spelling}: {error}");
        }
    }

    #[test]
    fn ownership_follows_moves_in_order() {
        let layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["servers"]},
            {"op": "move", "file": ".claude.json", "from": ["servers", "*", "command"], "to": ["commands", "*"]}
        ]}));
        let key = |k: &[&str]| k.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let owned = layout.native_owned(
            mcp_file(),
            false,
            r#"{"mcpServers":{"files":{"command":"npx","args":[]}}}"#,
            &[key(&["mcpServers", "files"])],
        );
        assert_eq!(
            owned,
            vec![key(&["servers", "files"]), key(&["commands", "files"])]
        );
    }

    #[test]
    fn toml_arrays_of_tables_never_merge_over_different_ones() {
        let file = codex::ADAPTER.file(".codex/config.toml");
        let layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".codex/config.toml", "from": ["legacy"], "to": ["new"]}
        ]}));
        let error = layout
            .to_native(
                file,
                false,
                "[[legacy.items]]\na = 1\n\n[[new.items]]\na = 2\n",
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("holds a value"), "{error}");
        let same = layout
            .to_native(
                file,
                false,
                "[[legacy.items]]\na = 1\n\n[[new.items]]\na = 1\n",
            )
            .unwrap();
        assert!(!same.contains("legacy"), "{same}");
    }

    #[test]
    fn moves_never_merge_over_a_child_of_another_kind() {
        let layout = layout(json!({"versions": "*", "rewrites": [
            {"op": "move", "file": ".claude.json", "from": ["mcpServers"], "to": ["servers"]}
        ]}));
        let error = layout
            .to_native(
                mcp_file(),
                false,
                r#"{"servers":{"a":"user-string"},"mcpServers":{"a":{"command":"x"}}}"#,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("holds a value"), "{error}");
        // Same kinds merge, and the user's entries stay.
        let merged = layout
            .to_native(
                mcp_file(),
                false,
                r#"{"servers":{"m":{"command":"m"}},"mcpServers":{"a":{"command":"x"}}}"#,
            )
            .unwrap();
        let merged: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(merged["servers"]["m"]["command"], "m");
        assert_eq!(merged["servers"]["a"]["command"], "x");
    }

    #[test]
    fn envelopes_verify_only_with_a_trusted_key_and_intact_text() {
        let signer = Signer::from_seed(&[7u8; 32]);
        let envelope = sign(&signer, EMBEDDED).unwrap();
        // Not a trusted key (unit tests never read the debug-only test key).
        assert!(open(&envelope)
            .unwrap_err()
            .to_string()
            .contains("not a trusted publisher key"));
        let mut tampered: Envelope = serde_json::from_str(&envelope).unwrap();
        tampered.definitions = tampered
            .definitions
            .replace("\"serial\": 1", "\"serial\": 9");
        let message = signed_message(&tampered.definitions);
        assert!(signing::verify(&tampered.key, &message, &tampered.signature).is_err());
        assert!(
            sign(&signer, "{\"schema\": 1}").is_err(),
            "invalid definitions are never signed"
        );
    }
}
