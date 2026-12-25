//! Whether every agent pinned in `muster.lock` is installed as the exact
//! artifact it names, without launching it or hashing it on every run.
//!
//! The converged stat cache may only be used while this holds. The lookup
//! (Muster's bin dir, then `PATH`) and `muster.lock` are read again each time,
//! so a removed, shadowed or relinked executable is noticed by looking for it.
//! Only the checksum of an executable is remembered, for as long as the file at
//! its real path keeps the same identity, size and times.
//!
//! The version an agent reports may come from other files, which nothing here
//! watches: a script, a wrapper or a version manager's shim can report another
//! one tomorrow without changing. So only a native executable that is the pinned
//! artifact counts, and none known to run code from elsewhere (`LAUNCHERS`).

use crate::context::Context;

#[cfg(all(feature = "native", unix))]
pub(super) use remembered::{still_installed, verify};

/// No file identity to compare here: with a pin, every run plans in full.
#[cfg(not(all(feature = "native", unix)))]
pub(super) fn verify(ctx: &Context) -> bool {
    crate::installer::Lock::load_or_default(&ctx.config_dir).is_ok_and(|l| l.agents.is_empty())
}

#[cfg(not(all(feature = "native", unix)))]
pub(super) fn still_installed(ctx: &Context) -> bool {
    verify(ctx)
}

#[cfg(all(feature = "native", unix))]
mod remembered {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};

    use super::Context;
    use crate::installer;

    const FILE: &str = "pinned-agents.json";

    /// Native executables that run code kept in other files. Copilot unpacks
    /// itself in the user's cache folder and can run a newer copy from there.
    const LAUNCHERS: [&str; 1] = ["copilot"];

    /// Whether this system runs the file itself (ELF, or Mach-O on macOS), not
    /// an interpreter that reads it.
    fn is_native(path: &Path) -> Option<bool> {
        let mut magic = [0; 4];
        std::fs::File::open(path)
            .ok()?
            .read_exact(&mut magic)
            .ok()?;
        Some(if cfg!(target_os = "macos") {
            // 64-bit, 32-bit and universal files.
            [
                [0xcf, 0xfa, 0xed, 0xfe],
                [0xce, 0xfa, 0xed, 0xfe],
                [0xca, 0xfe, 0xba, 0xbe],
                [0xca, 0xfe, 0xba, 0xbf],
            ]
            .contains(&magic)
        } else {
            magic == *b"\x7fELF"
        })
    }

    #[derive(Clone, PartialEq, Serialize, Deserialize)]
    struct Stamp {
        dev: u64,
        ino: u64,
        size: u64,
        mtime: (i64, i64),
        /// Also changes when a replacement keeps the old modification time.
        ctime: (i64, i64),
    }

    impl Stamp {
        fn read(path: &Path) -> Option<Self> {
            let m = std::fs::metadata(path).ok()?;
            Some(Self {
                dev: m.dev(),
                ino: m.ino(),
                size: m.size(),
                mtime: (m.mtime(), m.mtime_nsec()),
                ctime: (m.ctime(), m.ctime_nsec()),
            })
        }

        /// Changed so recently (or in the future) that one more change could
        /// leave the same stamp. Same margins as the stat cache's, with two
        /// seconds where times have no fraction.
        fn is_racy(&self) -> bool {
            let (secs, nanos) = self.ctime;
            let margin = if nanos == 0 { 2000 } else { 50 };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            secs.saturating_mul(1000)
                .saturating_add(nanos / 1_000_000 + margin)
                >= now
        }
    }

    #[derive(Clone, Serialize, Deserialize)]
    struct Hashed {
        #[serde(flatten)]
        stamp: Stamp,
        sha256: String,
    }

    /// Real path of an executable -> what it held.
    type Known = BTreeMap<PathBuf, Hashed>;

    /// Full check, for a run that computed the plan: hashes what is new and
    /// remembers it for [`still_installed`].
    pub(in crate::engine) fn verify(ctx: &Context) -> bool {
        check(ctx, true).unwrap_or(false)
    }

    /// Whether what [`verify`] found still holds. Never hashes.
    pub(in crate::engine) fn still_installed(ctx: &Context) -> bool {
        check(ctx, false).unwrap_or(false)
    }

    /// `None`: something is missing or cannot be told.
    fn check(ctx: &Context, may_hash: bool) -> Option<bool> {
        let lock = installer::Lock::load_or_default(&ctx.config_dir).ok()?;
        if lock.agents.is_empty() {
            return Some(true);
        }
        let bin_dir = installer::bin_dir().ok()?;
        let platform = crate::machine::platform();
        // All of them before any checksum: one that never counts would have the
        // others hashed again on every run.
        let mut installed = Vec::new();
        for (agent, pin) in &lock.agents {
            let artifact = pin.resolve_artifact(&platform)?;
            let exe = installer::installed_executable(agent, pin, &bin_dir).ok()??;
            let real = std::fs::canonicalize(exe).ok()?;
            let stamp = Stamp::read(&real)?;
            let launcher = [agent.as_str(), installer::default_bin(agent, pin)]
                .iter()
                .any(|name| LAUNCHERS.contains(name));
            if launcher || !is_native(&real)? {
                return Some(false);
            }
            installed.push((real, stamp, artifact.sha256));
        }
        let file = ctx.state_dir.join(FILE);
        let known: Known = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let mut current = Known::new();
        let mut hashed_any = false;
        let mut pinned = true;
        for (real, stamp, sha256) in installed {
            let hashed = match known.get(&real) {
                Some(hashed) if hashed.stamp == stamp => hashed.clone(),
                _ if may_hash => {
                    hashed_any = true;
                    hash(&real, stamp)?
                }
                _ => return None,
            };
            pinned &= hashed.sha256.eq_ignore_ascii_case(&sha256);
            current.insert(real, hashed);
        }
        if hashed_any {
            // Kept for other contents too, so that they are read only once.
            crate::vault::write_atomic(&file, &serde_json::to_vec(&current).ok()?).ok()?;
        }
        Some(pinned)
    }

    /// Checksum of the file that `stamp` describes, unless it could change, or
    /// did change while it was read, without another stamp.
    fn hash(path: &Path, stamp: Stamp) -> Option<Hashed> {
        if stamp.is_racy() {
            return None;
        }
        let mut hasher = Sha256::new();
        std::io::copy(&mut std::fs::File::open(path).ok()?, &mut hasher).ok()?;
        let sha256 = format!("{:x}", hasher.finalize());
        (Stamp::read(path)? == stamp).then_some(Hashed { stamp, sha256 })
    }
}
