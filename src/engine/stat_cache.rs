//! Compact binary stat-cache (`<state>/converged-cache.bin`) for sub-15ms
//! no-op `sync`, `plan`, and `status` when every watched source and target
//! file's metadata `(dev, ino, mtime, size, mode)` is unchanged.
//!
//! Safety invariants:
//! - Never bypasses `trust::guard` (Ed25519 signature, governance digest, and
//!   vault hashes still run in full before this cache is consulted).
//! - Only written for Global target runs whose files are converged: a run that
//!   found nothing to do, or a sync that wrote every change and read each
//!   written file back. Never with failures, pending approvals or installs,
//!   pinned agent binaries in `muster.lock`, or dynamic external secret
//!   providers (`env://`, `op://`, `bws://`, etc.).
//! - Every stamp is taken before its file is read ([`Seen`]), never when the
//!   cache is written, so an edit made in between does not match it.
//! - What a plan reads from outside those files (`PATH` and the installed agent
//!   executables, whose version decides their native layout) must match too.
//! - Uses a Git-style racy-clean guard: a file modified within 50ms of its
//!   stamp (2 seconds on filesystems with whole-second times) could change
//!   again without a new stamp, so its digest is stored and checked too.
//! - Ignored while the clock is behind the time the cache was written.
//! - Contains zero secret values (only redacted JSON plan output, diagnostics,
//!   path stat tuples and digests of recently written files).

use std::path::PathBuf;

use serde_json::Value;

use crate::manifest::Manifest;
use crate::output::Diagnostic;

pub(crate) struct FastHit {
    pub plan_json: Value,
    pub plan_diagnostics: Vec<Diagnostic>,
    pub apply_diagnostics: Vec<Diagnostic>,
}

/// A converged run, ready to be written once the command finished its own
/// bookkeeping in the config repo.
pub(crate) struct Converged {
    pub generation: u64,
    /// The plan of the next run, as JSON.
    pub plan_json: Vec<u8>,
    pub plan_diagnostics: Vec<Diagnostic>,
    pub apply_diagnostics: Vec<Diagnostic>,
    pub sources: Sources,
    pub targets: Vec<(PathBuf, Seen)>,
    /// The manifest the plan was computed from.
    pub manifest: Manifest,
}

#[cfg(not(feature = "native"))]
mod portable {
    use std::path::Path;

    use super::{Converged, FastHit};
    use crate::context::Context;

    #[derive(Clone)]
    pub(crate) struct Seen;

    pub(crate) struct Sources;

    impl Sources {
        pub(crate) fn observe(_ctx: &Context) -> Option<Self> {
            None
        }
        pub(crate) fn watch_file(&mut self, _path: &Path) {}
        pub(crate) fn watch_tree(&mut self, _dir: &Path) {}
        pub(crate) fn describes(&self, _generation: Option<u64>) -> bool {
            false
        }
        pub(crate) fn applied(&mut self, _ctx: &Context, _generation: u64) {}
    }

    pub(crate) fn read_text(path: &Path) -> std::io::Result<(Option<String>, Option<Seen>)> {
        match crate::platform::fs::read_to_string(path) {
            Ok(text) => Ok((Some(text), None)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((None, None)),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn try_load(_ctx: &Context, _dry_run: bool) -> Option<FastHit> {
        None
    }

    pub(crate) fn is_skills_clean(_ctx: &Context) -> bool {
        false
    }

    impl Converged {
        pub(crate) fn save(self, _ctx: &Context) {}
    }
}

#[cfg(not(feature = "native"))]
pub(crate) use portable::{is_skills_clean, read_text, try_load, Seen, Sources};

#[cfg(feature = "native")]
mod native {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::Value;
    use sha2::{Digest, Sha256};

    use crate::context::Context;
    use crate::manifest::{self, Manifest};
    use crate::output::Diagnostic;

    use super::{Converged, FastHit};
    use crate::engine::{store, Roots};

    /// Format version. `02` added the Muster binary to the watched paths and
    /// `03` the digests of racy files, so older caches are dropped once.
    const MAGIC: &[u8; 8] = b"MSTRSC03";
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

        /// Whether the file could still change without changing this stamp,
        /// taken at `now_ms`: its mtime is too recent for the clock behind it
        /// (whole seconds, up to two on FAT), or in the future.
        fn is_racy(&self, now_ms: i64) -> bool {
            if !self.exists {
                false
            } else if self.mtime_nsec == 0 {
                self.mtime_sec.saturating_add(1) >= now_ms / 1000
            } else {
                let mtime_ms = self
                    .mtime_sec
                    .saturating_mul(1000)
                    .saturating_add(i64::from(self.mtime_nsec) / 1_000_000);
                mtime_ms.saturating_add(50) >= now_ms
            }
        }

        /// The stamp of `path` and whether a later edit could go unnoticed
        /// without a digest of what is about to be read. A symlink's stamp is
        /// the link's, never its target's.
        fn before_reading(path: &Path) -> Option<(Self, bool)> {
            let stamp = Self::read(path)?;
            let is_symlink = stamp.mode & 0o170_000 == 0o120_000;
            let needs_digest = is_symlink || stamp.is_racy(now_unix_ms());
            Some((stamp, needs_digest))
        }
    }

    type Sha = [u8; 32];

    /// What a path held when Muster read it: the stamp from just before the
    /// read and, when the stamp alone cannot reveal a later edit (a racy mtime
    /// or a symlink, whose stamp is the link's), a digest of what was read.
    #[derive(Clone)]
    pub(crate) struct Seen {
        stamp: FileStamp,
        sha256: Option<Box<Sha>>,
    }

    impl Seen {
        fn new((stamp, needs_digest): (FileStamp, bool), digest: impl FnOnce() -> Sha) -> Self {
            let sha256 = needs_digest.then(|| Box::new(digest()));
            Self { stamp, sha256 }
        }

        /// `None` when the path cannot be examined.
        fn observe(path: &Path) -> Option<Self> {
            FileStamp::before_reading(path).map(|stamp| Self::new(stamp, || digest(path)))
        }

        /// Whether `path` still holds what was seen, for a cache written at
        /// `written_ms`.
        fn holds(&self, path: &Path, written_ms: i64) -> bool {
            FileStamp::read(path).is_some_and(|now| now == self.stamp)
                && match &self.sha256 {
                    Some(seen) => digest(path) == **seen,
                    None => !self.stamp.is_racy(written_ms),
                }
        }
    }

    /// SHA-256 of a file's bytes or of a directory's entry names. All zeros
    /// when it is neither or cannot be read, which lasts until it can.
    fn digest(path: &Path) -> Sha {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => names_digest(&children(path)),
            Ok(meta) if meta.is_file() => std::fs::read(path)
                .map(|bytes| Sha256::digest(bytes).into())
                .unwrap_or_default(),
            _ => Sha::default(),
        }
    }

    /// Entries of `dir`, sorted, and whether each one is a directory.
    fn children(dir: &Path) -> Vec<(PathBuf, bool)> {
        let mut children: Vec<_> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
                (entry.path(), is_dir)
            })
            .collect();
        children.sort();
        children
    }

    fn names_digest(children: &[(PathBuf, bool)]) -> Sha {
        let mut hasher = Sha256::new();
        for (path, is_dir) in children {
            hasher.update(path.file_name().unwrap_or_default().as_encoded_bytes());
            hasher.update([0, u8::from(*is_dir)]);
        }
        hasher.finalize().into()
    }

    /// Plan inputs that are not watched files: how the built-in MCP server is
    /// started (`muster` or a full path, depending on `PATH`) and the agent
    /// executables, whose version chooses the layout their files get.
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

    /// Contents of `path` (`None` when it does not exist) and what was seen.
    pub(crate) fn read_text(path: &Path) -> std::io::Result<(Option<String>, Option<Seen>)> {
        let stamp = FileStamp::before_reading(path);
        let text = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let digest = || text.as_ref().map(|t| Sha256::digest(t).into());
        let seen = stamp.map(|stamp| Seen::new(stamp, || digest().unwrap_or_default()));
        Ok((text, seen))
    }

    /// Everything a global plan reads besides the installed files.
    pub(crate) struct Sources {
        entries: Vec<(PathBuf, Seen)>,
        generation: Option<(u64, PathBuf, Seen)>,
        environment: String,
        /// Entry names of the config repo: Muster's own commit bookkeeping
        /// touches that directory, but never adds or removes a name.
        config_names: Sha,
        config_dir: PathBuf,
        /// Something could not be examined: never cache this run.
        unusable: bool,
    }

    impl Sources {
        /// Must run before the plan reads any of these files.
        pub(crate) fn observe(ctx: &Context) -> Option<Self> {
            let config_dir = &ctx.config_dir;
            let mut sources = Self {
                entries: Vec::with_capacity(256),
                generation: None,
                environment: environment(),
                config_names: Sha::default(),
                config_dir: config_dir.clone(),
                unusable: false,
            };
            sources.watch_file(config_dir);
            sources.config_names = names_digest(&children(config_dir));
            for name in [
                manifest::FILE_NAME,
                crate::skills::lock::FILE_NAME,
                "AGENTS.md",
                "muster.lock",
                "fleet.state.json",
            ] {
                sources.watch_file(&config_dir.join(name));
            }
            for adapter in crate::adapters::ADAPTERS {
                sources.watch_file(&config_dir.join(format!("AGENTS.{}.md", adapter.id)));
            }
            for name in [
                "machine",
                "codex-hook-trust.json",
                "adapter-definitions.json",
                "adapter-definitions-status.json",
                store::PREAPPROVED,
                store::PREAPPROVED_CARRIED,
            ] {
                sources.watch_file(&ctx.state_dir.join(name));
            }
            // A new Muster binary may render the same inputs differently.
            sources.watch_file(&std::env::current_exe().ok()?);
            for sub in [
                "skills",
                "skill-overlays",
                "subagents",
                "files",
                "vault",
                "layers",
            ] {
                sources.watch_tree(&config_dir.join(sub));
            }
            if let Some(&latest) = store::numbers(&ctx.state_dir).ok()?.last() {
                sources.see_generation(ctx, latest);
            }
            Some(sources)
        }

        fn watched(&self, path: &Path) -> bool {
            self.entries.iter().any(|(p, _)| p == path)
        }

        fn push(&mut self, path: PathBuf, seen: Option<Seen>) {
            match seen {
                Some(seen) => self.entries.push((path, seen)),
                None => self.unusable = true,
            }
        }

        /// Watch one more path, before it is read.
        pub(crate) fn watch_file(&mut self, path: &Path) {
            if !self.watched(path) {
                self.push(path.to_path_buf(), Seen::observe(path));
            }
        }

        /// Watch a directory and everything below it, before it is read.
        pub(crate) fn watch_tree(&mut self, dir: &Path) {
            if dir == self.config_dir {
                // Would include `.git`, which every commit changes.
                self.unusable = true;
            }
            if self.watched(dir) {
                return;
            }
            let mut files = Vec::new();
            self.walk(dir.to_path_buf(), &mut files);
            for (path, seen) in files
                .iter()
                .zip(in_parallel(&files, |path| Seen::observe(path)))
            {
                self.push(path.clone(), seen);
            }
        }

        fn walk(&mut self, dir: PathBuf, files: &mut Vec<PathBuf>) {
            // Stamped before it is listed: a file added later changes it.
            let stamp = FileStamp::before_reading(&dir);
            let listed = children(&dir);
            let seen = stamp.map(|stamp| Seen::new(stamp, || names_digest(&listed)));
            self.push(dir, seen);
            for (path, is_dir) in listed {
                if is_dir {
                    self.walk(path, files);
                } else {
                    files.push(path);
                }
            }
        }

        fn see_generation(&mut self, ctx: &Context, number: u64) {
            let path = store::metadata_path(&ctx.state_dir, number);
            match Seen::observe(&path) {
                Some(seen) => self.generation = Some((number, path, seen)),
                None => self.unusable = true,
            }
        }

        /// Whether these are the sources of a plan based on `generation`.
        pub(crate) fn describes(&self, generation: Option<u64>) -> bool {
            !self.unusable && self.generation.as_ref().map(|(n, ..)| *n) == generation
        }

        /// This process just recorded `generation` with every current approval
        /// in it, so the pre-approvals it pruned decide nothing any more.
        pub(crate) fn applied(&mut self, ctx: &Context, generation: u64) {
            self.see_generation(ctx, generation);
            for name in [store::PREAPPROVED, store::PREAPPROVED_CARRIED] {
                self.replace(&ctx.state_dir.join(name));
            }
        }

        fn replace(&mut self, path: &Path) {
            self.entries.retain(|(p, _)| p != path);
            self.push(path.to_path_buf(), Seen::observe(path));
        }

        /// Accept the one change a sync makes to the sources after planning:
        /// `team::record_applied` stores when this machine last applied its
        /// profile. Any other difference in the manifest was not planned.
        fn accept_bookkeeping(&mut self, ctx: &Context, planned: &Manifest) -> Option<()> {
            let path = ctx.config_dir.join(manifest::FILE_NAME);
            let (text, seen) = read_text(&path).ok()?;
            let seen = seen?;
            let slot = self.entries.iter().position(|(p, _)| *p == path)?;
            if self.entries[slot].1.stamp == seen.stamp {
                return Some(());
            }
            let mut current = Manifest::parse(&text?, manifest::FILE_NAME).ok()?;
            let own = crate::machine::load_name(&ctx.state_dir)?;
            let before = planned.machines.get(&own)?;
            let after = current.machines.get_mut(&own)?;
            after.applied_profile.clone_from(&before.applied_profile);
            after.last_sync.clone_from(&before.last_sync);
            if current != *planned {
                return None;
            }
            self.entries[slot].1 = seen;
            self.replace(&ctx.config_dir);
            (names_digest(&children(&ctx.config_dir)) == self.config_names && !self.unusable)
                .then_some(())
        }
    }

    /// `f` of every item, on a few threads when there are many.
    fn in_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
        if workers <= 1 || items.len() < 64 {
            return items.iter().map(f).collect();
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = items
                .chunks(items.len().div_ceil(workers))
                .map(|chunk| scope.spawn(|| chunk.iter().map(&f).collect::<Vec<_>>()))
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().expect("stat worker panicked"))
                .collect()
        })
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

        fn str(&mut self) -> Option<&'a str> {
            std::str::from_utf8(self.bytes()?).ok()
        }
    }

    fn put_seen(buf: &mut Vec<u8>, path: &str, seen: &Seen) {
        let st = &seen.stamp;
        put_bytes(buf, path.as_bytes());
        buf.push(u8::from(st.exists));
        put_u64(buf, st.dev);
        put_u64(buf, st.ino);
        put_i64(buf, st.mtime_sec);
        put_u32(buf, st.mtime_nsec);
        put_u64(buf, st.size);
        put_u32(buf, st.mode);
        buf.push(u8::from(seen.sha256.is_some()));
        if let Some(sha256) = &seen.sha256 {
            buf.extend_from_slice(&**sha256);
        }
    }

    impl<'a> Reader<'a> {
        fn seen(&mut self) -> Option<(&'a Path, Seen)> {
            let path = Path::new(self.str()?);
            let stamp = FileStamp {
                exists: self.u8()? != 0,
                dev: self.u64()?,
                ino: self.u64()?,
                mtime_sec: self.i64()?,
                mtime_nsec: self.u32()?,
                size: self.u64()?,
                mode: self.u32()?,
            };
            let sha256 = match self.u8()? {
                0 => None,
                _ => Some(Box::new(self.take(32)?.try_into().ok()?)),
            };
            Some((path, Seen { stamp, sha256 }))
        }
    }

    pub(crate) fn try_load(ctx: &Context, dry_run: bool) -> Option<FastHit> {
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

        let latest_gen = store::numbers(&ctx.state_dir).ok()?.last().copied()?;
        if latest_gen != generation || now_unix_ms() < cache_written_ms {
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
            || environment() != environment_str
        {
            return None;
        }

        let plan_bytes = r.bytes()?;
        let plan_diags_bytes = r.bytes()?;
        let apply_diags_bytes = r.bytes()?;
        let count = r.u32()? as usize;
        let mut entries = Vec::with_capacity(count.min(raw.len()));
        for _ in 0..count {
            entries.push(r.seen()?);
        }
        let ok = AtomicBool::new(true);
        in_parallel(&entries, |(path, seen)| {
            if ok.load(Ordering::Relaxed) && !seen.holds(path, cache_written_ms) {
                ok.store(false, Ordering::Relaxed);
            }
        });
        if !ok.into_inner() {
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

    impl Converged {
        /// Best effort: without a cache the next run computes a full plan.
        pub(crate) fn save(self, ctx: &Context) {
            let _ = self.write(ctx);
        }

        fn write(mut self, ctx: &Context) -> Option<()> {
            self.sources.accept_bookkeeping(ctx, &self.manifest)?;
            let exe = std::env::current_exe().ok()?;
            let roots = Roots::from_env().ok()?;
            let plan_diagnostics = serde_json::to_vec(&self.plan_diagnostics).ok()?;
            let apply_diagnostics = serde_json::to_vec(&self.apply_diagnostics).ok()?;
            let (number, path, seen) = self.sources.generation.take()?;
            if number != self.generation {
                return None;
            }
            let mut entries = self.sources.entries;
            entries.push((path, seen));
            entries.append(&mut self.targets);

            let mut buf = Vec::with_capacity(self.plan_json.len() + 4096 + entries.len() * 160);
            buf.extend_from_slice(MAGIC);
            put_u64(&mut buf, self.generation);
            put_i64(&mut buf, now_unix_ms());
            for root in [&exe, &ctx.config_dir, &roots.home, &roots.xdg_config] {
                put_bytes(&mut buf, root.to_str()?.as_bytes());
            }
            put_bytes(&mut buf, self.sources.environment.as_bytes());
            put_bytes(&mut buf, &self.plan_json);
            put_bytes(&mut buf, &plan_diagnostics);
            put_bytes(&mut buf, &apply_diagnostics);
            put_u32(&mut buf, entries.len() as u32);
            for (path, seen) in &entries {
                put_seen(&mut buf, path.to_str()?, seen);
            }

            let tmp = ctx
                .state_dir
                .join(format!("{CACHE_FILE}.tmp-{}", std::process::id()));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut file = opts.open(&tmp).ok()?;
            if file.write_all(&buf).is_ok() {
                std::fs::rename(&tmp, cache_path(&ctx.state_dir)).ok()
            } else {
                std::fs::remove_file(&tmp).ok()
            }
        }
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
        if latest_gen != generation || now_unix_ms() < cache_written_ms {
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
        if r.bytes().is_none() || r.bytes().is_none() {
            return false;
        }
        let Some(count) = r.u32() else {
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
            let Some((path, seen)) = r.seen() else {
                return false;
            };
            if !path.starts_with(cfg_str) {
                continue;
            }
            if !seen.holds(path, cache_written_ms) {
                return false;
            }
            checked += 1;
        }
        checked > 0
    }
}

#[cfg(feature = "native")]
pub(crate) use native::{is_skills_clean, read_text, try_load, Seen, Sources};
