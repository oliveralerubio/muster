//! Compact binary stat-cache (`<state>/converged-cache.bin`) for sub-15ms
//! no-op `sync`, `plan`, and `status` when every watched source and target
//! file's metadata `(dev, ino, mtime, size, mode)` is unchanged.
//!
//! Safety invariants:
//! - Agents pinned in `muster.lock` are the one exception to the list below: the
//!   cache is written and used while each is installed as the pinned artifact,
//!   which every run checks (`engine::pinned`).
//! - Never bypasses `trust::guard` (Ed25519 signature, governance digest, and
//!   vault hashes still run in full before this cache is consulted).
//! - Only written for Global target runs that converged with 0 changes, 0
//!   approvals, 0 installs, no pinned agent binaries in `muster.lock`, and no
//!   dynamic external secret providers (`env://`, `op://`, `bws://`, etc.).
//! - Everything a plan reads is part of the key: the files below, sources the
//!   manifest places elsewhere, what a symlink points to, and what comes from
//!   `PATH` (the agent executables, whose version decides the layout of their
//!   files, and how the built-in MCP server is started).
//! - Describes the files as the plan read them: nothing is cached when one of
//!   them changed or went away after the plan started.
//! - Uses a Git-style racy-clean guard: 50ms separation on nanosecond
//!   filesystems and 1-second separation on coarse-second filesystems.
//! - Files that recent and known all the same (written by the sync that kept the
//!   cache, see [`super::repeat`], or changed right before the plan) are
//!   checked by digest.
//! - Contains zero secret values (only redacted JSON plan output, diagnostics,
//!   path stat tuples and digests).
//! - A file its agent saves too (`engine::agent_files`) may differ in anything
//!   but the keys Muster owns.

#[cfg(not(feature = "native"))]
use std::path::PathBuf;

use serde_json::Value;

#[cfg(not(feature = "native"))]
use crate::context::Context;
#[cfg(not(feature = "native"))]
use crate::engine::agent_files::OwnedKeys;
#[cfg(not(feature = "native"))]
use crate::errors::MusterError;
use crate::output::Diagnostic;

pub(crate) struct FastHit {
    pub plan_json: Value,
    pub plan_diagnostics: Vec<Diagnostic>,
    pub apply_diagnostics: Vec<Diagnostic>,
}

#[cfg(not(feature = "native"))]
pub(crate) fn try_load(_ctx: &Context, _dry_run: bool) -> Option<FastHit> {
    None
}

/// The moment a plan starts, before it reads anything.
#[cfg(not(feature = "native"))]
pub(crate) struct Started;

#[cfg(not(feature = "native"))]
impl Started {
    pub(crate) fn now(_ctx: &Context) -> Self {
        Self
    }
}

#[cfg(not(feature = "native"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn save(
    _ctx: &Context,
    _generation: u64,
    _plan_json: &Value,
    _plan_diagnostics: &[Diagnostic],
    _apply_diagnostics: &[Diagnostic],
    _target_paths: &[PathBuf],
    _extra_watched: &[PathBuf],
    _agent_files: &[OwnedKeys],
    _started: &Started,
) -> Result<(), MusterError> {
    Ok(())
}

#[cfg(feature = "native")]
mod native {
    use std::collections::{HashMap, HashSet};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::Value;
    use sha2::{Digest, Sha256};

    use crate::context::Context;
    use crate::errors::MusterError;
    use crate::output::Diagnostic;

    use super::FastHit;
    use crate::engine::agent_files::OwnedKeys;
    use crate::engine::{store, Roots};

    /// Format version. `02` added the Muster binary to the watched paths and
    /// `03` the inputs from `PATH`, `04` the digests and `05` those of the
    /// files agents save, so older caches are dropped once.
    const MAGIC: &[u8; 8] = b"MSTRSC05";
    const CACHE_FILE: &str = "converged-cache.bin";

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileStamp {
        exists: bool,
        dev: u64,
        ino: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
        size: u64,
        mode: u32,
    }

    impl FileStamp {
        #[cfg(unix)]
        fn read(path: &Path) -> Option<Self> {
            use std::os::unix::fs::MetadataExt;
            match std::fs::symlink_metadata(path) {
                Ok(m) => Some(Self {
                    exists: true,
                    dev: m.dev(),
                    ino: m.ino(),
                    mtime_sec: m.mtime(),
                    mtime_nsec: m.mtime_nsec() as u32,
                    size: m.size(),
                    mode: m.mode(),
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Self {
                    exists: false,
                    dev: 0,
                    ino: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    size: 0,
                    mode: 0,
                }),
                Err(_) => None,
            }
        }

        #[cfg(not(unix))]
        fn read(_path: &Path) -> Option<Self> {
            None
        }

        fn is_symlink(&self) -> bool {
            self.mode & 0o170_000 == 0o120_000
        }

        /// Whether both are a regular file with the same mode, which keeps other
        /// users out: a sync has to close any other one after every save.
        fn same_private_file(&self, other: &Self) -> bool {
            let private = self.mode & 0o170_077 == 0o100_000;
            self.exists && private && self.mode == other.mode
        }
    }

    /// The moment a plan starts, before it reads anything.
    pub(crate) struct Started {
        ms: i64,
        environment: String,
        /// Files changed around or after that moment whose contents are known.
        known: HashMap<PathBuf, (FileStamp, Sha)>,
        /// Those among them that a sync wrote after this plan read its files.
        written: HashSet<PathBuf>,
        /// What the config repo's folder holds.
        names: Option<Sha>,
    }

    impl Started {
        pub(crate) fn now(ctx: &Context) -> Self {
            let mut started = Self {
                ms: now_unix_ms(),
                environment: environment(),
                known: HashMap::new(),
                written: HashSet::new(),
                names: digest(&ctx.config_dir),
            };
            // A pull right before this plan leaves sources this recent.
            for path in source_paths(ctx).unwrap_or_default() {
                if started.unchanged(&path).is_none() {
                    let stamp = FileStamp::read(&path);
                    if let Some((stamp, sha256)) = stamp.zip(digest(&path)) {
                        started.known.insert(path, (stamp, sha256));
                    }
                }
            }
            started
        }

        /// Muster just wrote `path`: whether it holds what has this SHA-256.
        pub(crate) fn wrote(&mut self, path: &Path, sha256: Sha) -> bool {
            match FileStamp::read(path) {
                Some(stamp) if !stamp.is_symlink() && digest(path) == Some(sha256) => {
                    self.written.insert(path.to_path_buf());
                    self.known.insert(path.to_path_buf(), (stamp, sha256));
                    true
                }
                _ => false,
            }
        }

        /// Muster replaced a file in `config_dir`: whether that added or
        /// removed nothing else.
        pub(crate) fn kept_names(&mut self, config_dir: &Path) -> bool {
            let known = FileStamp::read(config_dir).zip(self.names);
            let same = known.is_some() && digest(config_dir) == self.names;
            self.known
                .extend(known.map(|known| (config_dir.to_path_buf(), known)));
            same
        }

        /// Current stamp of `path`, unless it changed since then. The ctime
        /// tells: no program can set it back.
        fn unchanged(&self, path: &Path) -> Option<FileStamp> {
            if let Some((stamp, _)) = self.known.get(path) {
                return Some(stamp.clone());
            }
            #[cfg(unix)]
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                use std::os::unix::fs::MetadataExt;
                let coarse = if meta.ctime_nsec() == 0 { 1000 } else { 50 };
                let ms = meta.ctime() * 1000 + meta.ctime_nsec() / 1_000_000;
                if ms + coarse >= self.ms {
                    return None;
                }
            }
            FileStamp::read(path)
        }
    }

    type Sha = [u8; 32];

    /// Bytes of a regular file; `None` for anything else: reading a FIFO, say,
    /// would wait for a writer.
    pub(crate) fn read_regular(path: &Path) -> Option<Vec<u8>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        // Opening a FIFO waits too, and it may take the file's place at any time.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let mut file = options.open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes).ok()?;
        Some(bytes)
    }

    /// SHA-256 of a regular file's bytes or of a folder's entry names.
    fn digest(path: &Path) -> Option<Sha> {
        if let Ok(entries) = std::fs::read_dir(path) {
            let mut names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
            names.sort();
            let mut hasher = Sha256::new();
            for name in names {
                hasher.update(name.as_encoded_bytes());
                hasher.update([0]);
            }
            return Some(hasher.finalize().into());
        }
        read_regular(path).map(|bytes| Sha256::digest(bytes).into())
    }

    struct WatchedEntry {
        path: PathBuf,
        stamp: FileStamp,
    }

    fn cache_path(state_dir: &Path) -> PathBuf {
        state_dir.join(CACHE_FILE)
    }

    fn now_unix_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Plan inputs that come from `PATH` instead of from watched files.
    fn environment() -> String {
        use crate::adapters::definitions::{binary_name, executable};
        let mut text = crate::engine::builtin_mcp_command().unwrap_or_default();
        for adapter in crate::adapters::ADAPTERS {
            let exe = executable(&binary_name(adapter));
            let stamp = exe
                .as_deref()
                .and_then(|exe| FileStamp::read(&std::fs::canonicalize(exe).ok()?));
            text.push_str(&format!("\n{exe:?} {stamp:?}"));
        }
        text
    }

    fn put_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn put_u64(buf: &mut Vec<u8>, v: u64) {
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn put_i64(buf: &mut Vec<u8>, v: i64) {
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) {
        put_u32(buf, b.len() as u32);
        buf.extend_from_slice(b);
    }

    struct Reader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl<'a> Reader<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, pos: 0 }
        }

        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            if self.pos.checked_add(n)? > self.data.len() {
                return None;
            }
            let s = &self.data[self.pos..self.pos + n];
            self.pos += n;
            Some(s)
        }

        fn u8(&mut self) -> Option<u8> {
            Some(self.take(1)?[0])
        }

        fn u32(&mut self) -> Option<u32> {
            let b: [u8; 4] = self.take(4)?.try_into().ok()?;
            Some(u32::from_le_bytes(b))
        }

        fn u64(&mut self) -> Option<u64> {
            let b: [u8; 8] = self.take(8)?.try_into().ok()?;
            Some(u64::from_le_bytes(b))
        }

        fn i64(&mut self) -> Option<i64> {
            let b: [u8; 8] = self.take(8)?.try_into().ok()?;
            Some(i64::from_le_bytes(b))
        }

        fn bytes(&mut self) -> Option<&'a [u8]> {
            let len = self.u32()? as usize;
            self.take(len)
        }

        fn digests(&mut self) -> Option<HashMap<&'a Path, &'a [u8]>> {
            let count = self.u32()?;
            (0..count)
                .map(|_| Some((Path::new(self.str()?), self.take(32)?)))
                .collect()
        }

        fn str(&mut self) -> Option<&'a str> {
            std::str::from_utf8(self.bytes()?).ok()
        }
    }

    /// `dir` and everything below it. False when an entry is a symlink to
    /// another folder: Muster may read what is in there (an overlay, say), and
    /// neither the link nor that folder changes with an edit to a file in it.
    fn collect_tree_paths(dir: &Path, out: &mut Vec<PathBuf>) -> bool {
        out.push(dir.to_path_buf());
        let Ok(entries) = std::fs::read_dir(dir) else {
            return true;
        };
        let mut children: Vec<(PathBuf, bool)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            children.push((path, is_dir));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, is_dir) in children {
            if is_dir {
                if !collect_tree_paths(&path, out) {
                    return false;
                }
            } else if path.is_dir() {
                return false;
            } else {
                out.push(path);
            }
        }
        true
    }

    /// The symlinks among the folders that `paths` go through, however many
    /// lead to one another, and the folders inside `config_dir`. Switching one
    /// of them puts another file, maybe an old one, at the same path.
    fn folders_on_the_way(paths: &[PathBuf], config_dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut passed = std::collections::HashSet::new();
        let mut todo: Vec<PathBuf> = paths
            .iter()
            .filter_map(|path| path.parent().map(Path::to_path_buf))
            .collect();
        todo.dedup();
        while let Some(folder) = todo.pop() {
            for dir in folder.ancestors() {
                if !passed.insert(dir.to_path_buf()) {
                    break;
                }
                let link = std::fs::read_link(dir).ok();
                if link.is_some() || (dir != config_dir && dir.starts_with(config_dir)) {
                    found.push(dir.to_path_buf());
                }
                todo.extend(link.map(|to| dir.parent().unwrap_or(dir).join(to)));
            }
        }
        found
    }

    pub(crate) fn try_load(ctx: &Context, dry_run: bool) -> Option<FastHit> {
        let latest_gen = store::numbers(&ctx.state_dir).ok()?.last().copied()?;
        load(ctx, dry_run, latest_gen, None)
    }

    /// The answer stored for generation `base`, whatever changed since, for a
    /// plan that `started` with the same agents and `PATH`.
    pub(crate) fn last_answer(ctx: &Context, base: u64, started: &Started) -> Option<FastHit> {
        load(ctx, false, base, Some(started))
    }

    fn load(
        ctx: &Context,
        dry_run: bool,
        latest_gen: u64,
        unchecked: Option<&Started>,
    ) -> Option<FastHit> {
        let raw = std::fs::read(cache_path(&ctx.state_dir)).ok()?;
        let mut r = Reader::new(&raw);
        if r.take(8)? != MAGIC {
            return None;
        }
        let generation = r.u64()?;
        let cache_written_ms = r.i64()?;
        let exe_str = r.str()?;
        let cfg_str = r.str()?;
        let home_str = r.str()?;
        let xdg_str = r.str()?;
        let environment_str = r.str()?;

        if latest_gen != generation {
            return None;
        }
        let current_exe = std::env::current_exe().ok()?;
        if current_exe.to_str()? != exe_str {
            return None;
        }
        let roots = Roots::from_env().ok()?;
        if ctx.config_dir.to_str()? != cfg_str
            || roots.home.to_str()? != home_str
            || roots.xdg_config.to_str()? != xdg_str
            || unchecked.map_or_else(environment, |s| s.environment.clone()) != environment_str
        {
            return None;
        }

        let plan_bytes = r.bytes()?;
        let plan_diags_bytes = r.bytes()?;
        let apply_diags_bytes = r.bytes()?;
        let agent_files: Vec<OwnedKeys> = serde_json::from_slice(r.bytes()?).ok()?;
        let digests = r.digests()?;
        let count = if unchecked.is_some() {
            0
        } else {
            r.u32()? as usize
        };
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let path = PathBuf::from(r.str()?);
            let exists = r.u8()? != 0;
            let dev = r.u64()?;
            let ino = r.u64()?;
            let mtime_sec = r.i64()?;
            let mtime_nsec = r.u32()?;
            let size = r.u64()?;
            let mode = r.u32()?;
            entries.push(WatchedEntry {
                path,
                stamp: FileStamp {
                    exists,
                    dev,
                    ino,
                    mtime_sec,
                    mtime_nsec,
                    size,
                    mode,
                },
            });
        }

        let ok = AtomicBool::new(true);
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().min(6))
            .unwrap_or(1);
        let check_entry = |entry: &WatchedEntry| -> bool {
            let Some(cur) = FileStamp::read(&entry.path) else {
                return false;
            };
            if cur != entry.stamp {
                // Saved by its agent: only Muster's keys in it have to hold.
                return cur.same_private_file(&entry.stamp)
                    && agent_files
                        .iter()
                        .any(|file| file.is_for(&entry.path) && file.hold());
            }
            if let Some(sha256) = digests.get(entry.path.as_path()) {
                return digest(&entry.path).is_some_and(|now| now[..] == **sha256);
            }
            if cur.exists {
                if cur.mtime_nsec == 0 {
                    if cur.mtime_sec >= cache_written_ms / 1000 {
                        return false;
                    }
                } else {
                    let mtime_ms = cur.mtime_sec * 1000 + (cur.mtime_nsec as i64) / 1_000_000;
                    if mtime_ms + 50 >= cache_written_ms {
                        return false;
                    }
                }
            }
            true
        };
        if workers > 1 && entries.len() >= 64 {
            let chunk_size = entries.len().div_ceil(workers);
            std::thread::scope(|s| {
                for chunk in entries.chunks(chunk_size) {
                    let ok_ref = &ok;
                    s.spawn(move || {
                        for entry in chunk {
                            if !ok_ref.load(Ordering::Relaxed) {
                                return;
                            }
                            if !check_entry(entry) {
                                ok_ref.store(false, Ordering::Relaxed);
                                return;
                            }
                        }
                    });
                }
            });
        } else {
            for entry in &entries {
                if !check_entry(entry) {
                    return None;
                }
            }
        }
        if !ok.load(Ordering::Relaxed) {
            return None;
        }

        let mut plan_json: Value = serde_json::from_slice(plan_bytes).ok()?;
        plan_json["dry_run"] = Value::Bool(dry_run);
        let plan_diagnostics: Vec<Diagnostic> = serde_json::from_slice(plan_diags_bytes).ok()?;
        let apply_diagnostics: Vec<Diagnostic> = serde_json::from_slice(apply_diags_bytes).ok()?;
        Some(FastHit {
            plan_json,
            plan_diagnostics,
            apply_diagnostics,
        })
    }

    /// What a global plan reads at fixed places; `None` when that cannot be
    /// told (see [`collect_tree_paths`]).
    fn source_paths(ctx: &Context) -> Option<Vec<PathBuf>> {
        let mut paths: Vec<PathBuf> = Vec::with_capacity(256);
        paths.push(ctx.config_dir.clone());
        paths.push(ctx.config_dir.join(crate::manifest::FILE_NAME));
        paths.push(ctx.config_dir.join(crate::skills::lock::FILE_NAME));
        paths.push(ctx.config_dir.join("AGENTS.md"));
        paths.push(ctx.config_dir.join("muster.lock"));
        paths.push(ctx.config_dir.join("fleet.state.json"));
        for adapter in crate::adapters::ADAPTERS {
            paths.push(ctx.config_dir.join(format!("AGENTS.{}.md", adapter.id)));
        }
        paths.push(ctx.state_dir.join("machine"));
        paths.push(ctx.state_dir.join("codex-hook-trust.json"));
        paths.push(ctx.state_dir.join("adapter-definitions.json"));
        paths.push(ctx.state_dir.join("adapter-definitions-status.json"));
        paths.push(ctx.state_dir.join(store::PREAPPROVED));
        paths.push(ctx.state_dir.join(store::PREAPPROVED_CARRIED));
        for sub in [
            "skills",
            "skill-overlays",
            "subagents",
            "files",
            "vault",
            "layers",
        ] {
            if !collect_tree_paths(&ctx.config_dir.join(sub), &mut paths) {
                return None;
            }
        }
        // A new Muster binary may render the same inputs differently.
        paths.extend(std::env::current_exe());
        Some(paths)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn save(
        ctx: &Context,
        generation: u64,
        plan_json: &Value,
        plan_diagnostics: &[Diagnostic],
        apply_diagnostics: &[Diagnostic],
        target_paths: &[PathBuf],
        extra_watched: &[PathBuf],
        agent_files: &[OwnedKeys],
        started: &Started,
    ) -> Result<(), MusterError> {
        let Some(exe) = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
        else {
            return Ok(());
        };
        let Some(cfg) = ctx.config_dir.to_str() else {
            return Ok(());
        };
        let Ok(roots) = Roots::from_env() else {
            return Ok(());
        };
        let (Some(home), Some(xdg)) = (roots.home.to_str(), roots.xdg_config.to_str()) else {
            return Ok(());
        };

        // The plan read what was there before.
        if extra_watched.iter().any(|p| started.written.contains(p)) {
            return Ok(());
        }
        let Some(mut paths) = source_paths(ctx) else {
            return Ok(());
        };
        paths.push(store::metadata_path(&ctx.state_dir, generation));
        for path in extra_watched {
            if ctx.config_dir.starts_with(path) {
                paths.push(path.clone());
            } else if !collect_tree_paths(path, &mut paths) {
                return Ok(());
            }
        }
        paths.extend(target_paths.iter().cloned());
        paths.sort();
        paths.dedup();

        // Racy files are told by when the plan started, not by when it ended.
        let cache_written_ms = started.ms;
        if now_unix_ms() < cache_written_ms {
            return Ok(());
        }
        let mut stamps: Vec<Option<FileStamp>> = vec![None; paths.len()];
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().min(6))
            .unwrap_or(1);
        if workers > 1 && paths.len() >= 64 {
            let chunk_size = paths.len().div_ceil(workers);
            std::thread::scope(|s| {
                for (p_chunk, s_chunk) in
                    paths.chunks(chunk_size).zip(stamps.chunks_mut(chunk_size))
                {
                    s.spawn(move || {
                        for (p, slot) in p_chunk.iter().zip(s_chunk.iter_mut()) {
                            *slot = started.unchanged(p);
                        }
                    });
                }
            });
        } else {
            for (p, slot) in paths.iter().zip(stamps.iter_mut()) {
                *slot = started.unchanged(p);
            }
        }

        // A plan that finds nothing to do read every installed file.
        let targets: std::collections::HashSet<_> = target_paths.iter().collect();
        let gone = |stamp: &Option<FileStamp>| stamp.as_ref().is_none_or(|s| !s.exists);
        if paths
            .iter()
            .zip(&stamps)
            .any(|(path, stamp)| gone(stamp) && targets.contains(path))
        {
            return Ok(());
        }
        // The stamp of a symlink is its own: watch what it points to as well.
        let mut next = 0;
        while let Some(path) = paths.get(next) {
            if stamps[next].as_ref().is_some_and(FileStamp::is_symlink) {
                let Ok(target) = std::fs::read_link(path) else {
                    return Ok(());
                };
                let target = path.parent().unwrap_or(path).join(target);
                if started.written.contains(&target) {
                    return Ok(());
                }
                if !paths.contains(&target) {
                    stamps.push(started.unchanged(&target).filter(|s| s.exists));
                    paths.push(target);
                }
            }
            next += 1;
        }
        for folder in folders_on_the_way(&paths, &ctx.config_dir) {
            if !paths.contains(&folder) {
                stamps.push(started.unchanged(&folder).filter(|s| s.exists));
                paths.push(folder);
            }
        }

        let plan_bytes = serde_json::to_vec(plan_json)
            .map_err(|e| MusterError::Operational(format!("serialize stat cache plan: {e}")))?;
        let plan_diags_bytes = serde_json::to_vec(plan_diagnostics)
            .map_err(|e| MusterError::Operational(format!("serialize stat cache diags: {e}")))?;
        let apply_diags_bytes = serde_json::to_vec(apply_diagnostics)
            .map_err(|e| MusterError::Operational(format!("serialize stat cache diags: {e}")))?;
        let agent_files_bytes = serde_json::to_vec(agent_files)
            .map_err(|e| MusterError::Operational(format!("serialize stat cache keys: {e}")))?;

        let mut buf = Vec::with_capacity(
            plan_bytes.len() + plan_diags_bytes.len() + apply_diags_bytes.len() + paths.len() * 96,
        );
        buf.extend_from_slice(MAGIC);
        put_u64(&mut buf, generation);
        put_i64(&mut buf, cache_written_ms);
        put_bytes(&mut buf, exe.as_bytes());
        put_bytes(&mut buf, cfg.as_bytes());
        put_bytes(&mut buf, home.as_bytes());
        put_bytes(&mut buf, xdg.as_bytes());
        put_bytes(&mut buf, started.environment.as_bytes());
        put_bytes(&mut buf, &plan_bytes);
        put_bytes(&mut buf, &plan_diags_bytes);
        put_bytes(&mut buf, &apply_diags_bytes);
        put_bytes(&mut buf, &agent_files_bytes);
        put_u32(&mut buf, started.known.len() as u32);
        for (path, (_, sha256)) in &started.known {
            let Some(path) = path.to_str() else {
                return Ok(());
            };
            put_bytes(&mut buf, path.as_bytes());
            buf.extend_from_slice(sha256);
        }

        let mut valid_count = 0u32;
        for (p, st) in paths.iter().zip(stamps.iter()) {
            if p.to_str().is_some() && st.is_some() {
                valid_count += 1;
            } else {
                return Ok(());
            }
        }
        put_u32(&mut buf, valid_count);
        for (p, st) in paths.iter().zip(stamps) {
            let st = st.unwrap();
            put_bytes(&mut buf, p.to_str().unwrap().as_bytes());
            buf.push(u8::from(st.exists));
            put_u64(&mut buf, st.dev);
            put_u64(&mut buf, st.ino);
            put_i64(&mut buf, st.mtime_sec);
            put_u32(&mut buf, st.mtime_nsec);
            put_u64(&mut buf, st.size);
            put_u32(&mut buf, st.mode);
        }

        let dst = cache_path(&ctx.state_dir);
        let tmp = ctx
            .state_dir
            .join(format!("{CACHE_FILE}.tmp-{}", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        if let Ok(mut f) = opts.open(&tmp) {
            if f.write_all(&buf).is_ok() {
                let _ = std::fs::rename(&tmp, &dst);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Ok(())
    }
    /// Lightweight check used by `pin_local_edits`: verifies only the watched
    /// entries inside `ctx.config_dir` (skipping the thousands of agent target
    /// files) and checks `skipped_skills` is empty without building a full JSON DOM.
    pub(crate) fn is_skills_clean(ctx: &Context) -> bool {
        let Ok(raw) = std::fs::read(cache_path(&ctx.state_dir)) else {
            return false;
        };
        let mut r = Reader::new(&raw);
        if r.take(8) != Some(MAGIC) {
            return false;
        }
        let (Some(generation), Some(cache_written_ms), Some(exe_str), Some(cfg_str)) =
            (r.u64(), r.i64(), r.str(), r.str())
        else {
            return false;
        };
        if r.str().is_none() || r.str().is_none() || r.str().is_none() {
            return false;
        }
        let Some(latest_gen) = store::numbers(&ctx.state_dir)
            .ok()
            .and_then(|n| n.last().copied())
        else {
            return false;
        };
        if latest_gen != generation {
            return false;
        }
        if std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(|s| s == exe_str))
            != Some(true)
            || ctx.config_dir.to_str() != Some(cfg_str)
        {
            return false;
        }
        let Some(plan_bytes) = r.bytes() else {
            return false;
        };
        if r.bytes().is_none() || r.bytes().is_none() || r.bytes().is_none() {
            return false;
        }
        let (Some(digests), Some(count)) = (r.digests(), r.u32()) else {
            return false;
        };
        #[derive(serde::Deserialize)]
        struct SkippedOnly {
            #[serde(default)]
            skipped_skills: Vec<serde::de::IgnoredAny>,
        }
        let Ok(parsed) = serde_json::from_slice::<SkippedOnly>(plan_bytes) else {
            return false;
        };
        if !parsed.skipped_skills.is_empty() {
            return false;
        }
        let mut checked = 0usize;
        for _ in 0..count {
            let (
                Some(path_str),
                Some(exists_b),
                Some(dev),
                Some(ino),
                Some(mtime_sec),
                Some(mtime_nsec),
                Some(size),
                Some(mode),
            ) = (
                r.str(),
                r.u8(),
                r.u64(),
                r.u64(),
                r.i64(),
                r.u32(),
                r.u64(),
                r.u32(),
            )
            else {
                return false;
            };
            if !path_str.starts_with(cfg_str) {
                continue;
            }
            let expected = FileStamp {
                exists: exists_b != 0,
                dev,
                ino,
                mtime_sec,
                mtime_nsec,
                size,
                mode,
            };
            let Some(cur) = FileStamp::read(Path::new(path_str)) else {
                return false;
            };
            if cur != expected {
                return false;
            }
            if let Some(sha256) = digests.get(Path::new(path_str)) {
                if digest(Path::new(path_str)).is_none_or(|now| now[..] != **sha256) {
                    return false;
                }
                checked += 1;
                continue;
            }
            if cur.exists {
                if cur.mtime_nsec == 0 {
                    if cur.mtime_sec >= cache_written_ms / 1000 {
                        return false;
                    }
                } else {
                    let mtime_ms = cur.mtime_sec * 1000 + (cur.mtime_nsec as i64) / 1_000_000;
                    if mtime_ms + 50 >= cache_written_ms {
                        return false;
                    }
                }
            }
            checked += 1;
        }
        checked > 0
    }
}

#[cfg(feature = "native")]
pub(crate) use native::{is_skills_clean, last_answer, read_regular, save, try_load, Started};

#[cfg(not(feature = "native"))]
pub(crate) fn is_skills_clean(_ctx: &crate::context::Context) -> bool {
    false
}
