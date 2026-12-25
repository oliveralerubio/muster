//! Thin wrapper over the `git` binary for the config repo (commit, remote,
//! push, pull). Git is the spec's only external dependency.

#[cfg(not(feature = "native"))]
use crate::platform::memgit::Output;
use std::path::{Path, PathBuf};
#[cfg(feature = "native")]
use std::process::{Command, Output};

use crate::errors::MusterError;

const REMOTE: &str = "origin";

/// Outcome of [`pull`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulled {
    /// The remote has no branch yet; nothing to pull.
    Empty,
    /// Local history now contains the remote branch (fast-forward or rebase).
    Updated,
    /// Local history was unrelated to the remote (a machine joining an existing
    /// fleet): it was saved under `backup` and replaced by the remote branch.
    Joined { backup: &'static str },
}

const JOIN_BACKUP_REF: &str = "refs/muster/pre-join";
/// What [`prefetch`] saw the remote serve. Nothing else reads these refs.
#[cfg(feature = "native")]
const INCOMING: &str = "refs/muster/incoming/";

pub fn is_repo(dir: &Path) -> bool {
    crate::platform::exists(&dir.join(".git"))
}

/// A Git operation the user started in the config repo and has not finished,
/// or an index that still holds conflicts. While one exists, muster must not
/// stage, commit, pull, push or apply: `git add -A` would mark the conflicts
/// as resolved and a commit or rebase would conclude or discard the
/// operation for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOperation {
    /// The operation in progress, e.g. "a merge"; `None` when only the index
    /// has conflicts (for instance after a conflicting `git stash pop`).
    pub operation: Option<&'static str>,
    /// How the user finishes or cancels it with Git.
    pub finish: &'static str,
    /// Paths with unmerged index entries.
    pub unmerged: Vec<String>,
    /// For a stopped rebase, the commit it replays onto (its `onto` file).
    pub rebase_onto: Option<String>,
}

impl PendingOperation {
    pub fn message(&self, dir: &Path) -> String {
        let conflicts = if self.unmerged.is_empty() {
            String::new()
        } else {
            format!(" with unresolved conflicts in {}", self.unmerged.join(", "))
        };
        let what = match self.operation {
            Some(operation) => format!("has {operation} in progress{conflicts}"),
            None => format!("has an index{conflicts}"),
        };
        format!(
            "the config repo at {} {what}; muster left it untouched. {}, then run `muster sync` again",
            dir.display(),
            self.finish
        )
    }
}

/// Git state files that mark an unfinished operation, checked in this order.
/// Each name is resolved with [`git_path`], so linked worktrees and a
/// relocated `GIT_DIR` are covered.
const OPERATION_MARKERS: [(&str, &str, &str); 6] = [
    (
        "rebase-merge",
        "a rebase",
        "Finish it with `git rebase --continue` or cancel it with `git rebase --abort`",
    ),
    (
        "rebase-apply",
        "a rebase",
        "Finish it with `git rebase --continue` or cancel it with `git rebase --abort`",
    ),
    (
        "MERGE_HEAD",
        "a merge",
        "Resolve the files, `git add` them and run `git commit`, or cancel with `git merge --abort`",
    ),
    (
        "CHERRY_PICK_HEAD",
        "a cherry-pick",
        "Finish it with `git cherry-pick --continue` or cancel it with `git cherry-pick --abort`",
    ),
    (
        "REVERT_HEAD",
        "a revert",
        "Finish it with `git revert --continue` or cancel it with `git revert --abort`",
    ),
    (
        "sequencer",
        "a cherry-pick or revert sequence",
        "Finish it with `git cherry-pick --continue` (or `git revert --continue`), or cancel it with `--abort`",
    ),
];

/// Resolve `.git` directory and common directory in pure Rust when standard
/// layout applies (no `GIT_DIR` / `GIT_COMMON_DIR` override). Returns `None`
/// if git env overrides are set or `.git` cannot be resolved cleanly.
#[cfg(feature = "native")]
fn fast_git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_COMMON_DIR").is_some() {
        return None;
    }
    let dot_git = dir.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else if meta.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let rest = text.trim().strip_prefix("gitdir:")?.trim();
        let p = PathBuf::from(rest);
        if p.is_absolute() {
            p
        } else {
            dir.join(p)
        }
    } else {
        return None;
    };
    let commondir_file = git_dir.join("commondir");
    let common_dir = if let Ok(rel) = std::fs::read_to_string(&commondir_file) {
        let rel = rel.trim();
        if rel.is_empty() {
            git_dir.clone()
        } else {
            let p = PathBuf::from(rel);
            if p.is_absolute() {
                p
            } else {
                git_dir.join(p)
            }
        }
    } else {
        git_dir.clone()
    };
    Some((git_dir, common_dir))
}

/// Fast pure-Rust check for whether `.git/index` has any unmerged entries
/// (stage != 0). Returns `Some(false)` when proven clean, `Some(true)` if an
/// unmerged entry is present, or `None` to fall back to `git ls-files`.
#[cfg(feature = "native")]
fn fast_index_has_unmerged(git_dir: &Path) -> Option<bool> {
    let index_path = git_dir.join("index");
    let bytes = match std::fs::read(&index_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    if bytes.len() < 12 || &bytes[0..4] != b"DIRC" {
        return None;
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 && version != 3 {
        return None;
    }
    let count = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let mut pos = 12usize;
    for _ in 0..count {
        if pos + 62 > bytes.len() {
            return None;
        }
        let flags = u16::from_be_bytes([bytes[pos + 60], bytes[pos + 61]]);
        let stage = (flags >> 12) & 0x3;
        if stage != 0 {
            return Some(true);
        }
        let extended = version == 3 && (flags & 0x4000) != 0;
        let name_start = pos + if extended { 64 } else { 62 };
        if name_start >= bytes.len() {
            return None;
        }
        let nul_rel = bytes[name_start..].iter().position(|&b| b == 0)?;
        let entry_len = (name_start - pos) + nul_rel + 1;
        let padded = (entry_len + 7) & !7;
        pos += padded;
    }
    Some(false)
}

/// The unfinished Git operation or index conflict in `dir`, if any. Uses a
/// pure-Rust fast check on clean native repos and falls back to Git whenever
/// conflicts exist or non-standard git env/index formats are present.
pub fn pending_operation(dir: &Path) -> Result<Option<PendingOperation>, MusterError> {
    if !is_repo(dir) {
        return Ok(None);
    }
    #[cfg(feature = "native")]
    if let Some((git_dir, _common_dir)) = fast_git_dirs(dir) {
        if fast_index_has_unmerged(&git_dir) == Some(false) {
            let mut found = None;
            for marker in &OPERATION_MARKERS {
                let path = git_dir.join(marker.0);
                if path.exists() {
                    found = Some((marker, path));
                    break;
                }
            }
            if found.is_none() {
                return Ok(None);
            }
            let rebase_onto = |state: &Path| {
                std::fs::read_to_string(state.join("onto"))
                    .ok()
                    .map(|onto| onto.trim().to_owned())
            };
            let pending = match found {
                Some((("rebase-apply", _, _), path)) if path.join("applying").exists() => {
                    Some(PendingOperation {
                        operation: Some("a `git am`"),
                        finish:
                            "Finish it with `git am --continue` or cancel it with `git am --abort`",
                        unmerged: Vec::new(),
                        rebase_onto: None,
                    })
                }
                Some((&(marker, operation, finish), path)) => Some(PendingOperation {
                    operation: Some(operation),
                    finish,
                    unmerged: Vec::new(),
                    rebase_onto: marker
                        .starts_with("rebase-")
                        .then(|| rebase_onto(&path))
                        .flatten(),
                }),
                None => None,
            };
            return Ok(pending);
        }
    }
    let listed = run(dir, &["ls-files", "--unmerged", "-z"])?;
    if !listed.status.success() {
        return Err(MusterError::Operational(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        )));
    }
    let mut unmerged: Vec<String> = Vec::new();
    // Each record is "<mode> <object> <stage>\t<path>".
    for record in String::from_utf8_lossy(&listed.stdout).split('\0') {
        if let Some((_, path)) = record.split_once('\t') {
            if !unmerged.iter().any(|seen| seen == path) {
                unmerged.push(path.to_owned());
            }
        }
    }
    let mut found = None;
    for marker in &OPERATION_MARKERS {
        let path = git_path(dir, marker.0)?;
        if crate::platform::exists(&path) {
            found = Some((marker, path));
            break;
        }
    }
    // A stopped rebase records the commit it replays onto.
    let rebase_onto = |state: &Path| {
        crate::platform::fs::read_to_string(state.join("onto"))
            .ok()
            .map(|onto| onto.trim().to_owned())
    };
    let pending = match found {
        // `git am` keeps its state in `rebase-apply` too, plus an `applying` file.
        Some((("rebase-apply", _, _), path)) if crate::platform::exists(&path.join("applying")) => {
            Some(PendingOperation {
                operation: Some("a `git am`"),
                finish: "Finish it with `git am --continue` or cancel it with `git am --abort`",
                unmerged,
                rebase_onto: None,
            })
        }
        Some((&(marker, operation, finish), path)) => Some(PendingOperation {
            operation: Some(operation),
            finish,
            unmerged,
            rebase_onto: marker
                .starts_with("rebase-")
                .then(|| rebase_onto(&path))
                .flatten(),
        }),
        None if !unmerged.is_empty() => Some(PendingOperation {
            operation: None,
            finish: "Resolve the files and `git add` them",
            unmerged,
            rebase_onto: None,
        }),
        None => None,
    };
    Ok(pending)
}

/// Where Git keeps `name` for the repository in `dir`
/// (`git rev-parse --git-path`): a linked worktree's own git dir, or the
/// common one for shared files. Git prints the path followed by one newline;
/// the bytes before it are the path exactly, even with newlines or non-UTF-8
/// bytes in it. A relative path is relative to `dir`.
pub(crate) fn git_path(dir: &Path, name: &str) -> Result<PathBuf, MusterError> {
    let out = run(dir, &["rev-parse", "--git-path", name])?;
    if !out.status.success() {
        return Err(MusterError::Operational(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let bytes = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
    #[cfg(unix)]
    let path = PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes));
    #[cfg(not(unix))]
    let path = PathBuf::from(String::from_utf8_lossy(bytes).into_owned());
    Ok(dir.join(path))
}

/// Refuses with a diagnostic naming the operation when the user has an
/// unfinished Git operation or index conflict in `dir`.
pub fn ensure_no_pending_operation(dir: &Path) -> Result<(), MusterError> {
    match pending_operation(dir)? {
        Some(pending) => Err(MusterError::Operational(pending.message(dir))),
        None => Ok(()),
    }
}

/// Stages everything and commits when the config dir is a git repo with
/// changes. Returns whether a commit was created. Refuses while the user has
/// an unfinished Git operation or index conflict ([`pending_operation`]).
pub fn commit_if_configured(dir: &Path, message: &str) -> Result<bool, MusterError> {
    if !is_repo(dir) {
        return Ok(false);
    }
    ensure_no_pending_operation(dir)?;
    check(dir, &["add", "-A"])?;
    if run(dir, &["diff", "--cached", "--quiet"])?.status.success() {
        return Ok(false);
    }
    let mut args: Vec<&str> = Vec::new();
    // Fresh machines often have no git identity; never fail a fleet operation on it.
    if !has_config(dir, "user.email") {
        args.extend([
            "-c",
            "user.name=Muster",
            "-c",
            "user.email=muster@localhost",
        ]);
    }
    args.extend(["commit", "--quiet", "-m", message]);
    check(dir, &args)?;
    Ok(true)
}

/// Pure-Rust fast check for `[remote "origin"]` with a `url =` entry in
/// `.git/config`. Returns `None` if config includes or env overrides exist so
/// the caller falls back to `git remote get-url origin`.
#[cfg(feature = "native")]
fn fast_has_remote_origin(dir: &Path) -> Option<bool> {
    if std::env::var_os("GIT_CONFIG").is_some()
        || std::env::var_os("GIT_CONFIG_GLOBAL").is_some()
        || std::env::var_os("GIT_CONFIG_PARAMETERS").is_some()
        || std::env::var_os("GIT_CONFIG_COUNT").is_some()
    {
        return None;
    }
    let (_, common_dir) = fast_git_dirs(dir)?;
    let text = std::fs::read_to_string(common_dir.join("config")).ok()?;
    let mut in_origin = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("[include") {
                return None;
            }
            in_origin = line == format!("[remote \"{REMOTE}\"]");
            continue;
        }
        if in_origin {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim().eq_ignore_ascii_case("url") && !v.trim().is_empty() {
                    return Some(true);
                }
            }
        }
    }
    if common_dir.join("remotes").join(REMOTE).exists()
        || common_dir.join("branches").join(REMOTE).exists()
    {
        return None;
    }
    Some(false)
}

pub fn has_remote(dir: &Path) -> bool {
    if !is_repo(dir) {
        return false;
    }
    #[cfg(feature = "native")]
    if let Some(has) = fast_has_remote_origin(dir) {
        return has;
    }
    run(dir, &["remote", "get-url", REMOTE]).is_ok_and(|o| o.status.success())
}

/// URL of the `origin` remote.
pub fn remote_url(dir: &Path) -> Result<String, MusterError> {
    require_repo(dir)?;
    let out = run(dir, &["remote", "get-url", REMOTE])?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(MusterError::Usage(
            "no remote configured; run `muster sync --remote <url>` first".into(),
        ))
    }
}

/// Creates `dir` and a git repository in it when there is none yet. New
/// repositories start on `main`: fleet bundles (and every other muster repo)
/// publish `refs/heads/main`, and `git pull` integrates `origin/<current
/// branch>`, so the host's configured default branch would silently never
/// match what the fleet serves.
pub fn init_repo(dir: &Path) -> Result<(), MusterError> {
    crate::platform::fs::create_dir_all(dir)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?;
    if is_repo(dir) {
        return Ok(());
    }
    if check(dir, &["init", "--quiet", "--initial-branch=main"]).is_ok() {
        return Ok(());
    }
    // Older git without --initial-branch: plain init, then point the unborn
    // HEAD at the fleet branch.
    check(dir, &["init", "--quiet"])?;
    check(dir, &["symbolic-ref", "HEAD", "refs/heads/main"])
}

/// Adds or updates the `origin` remote. Like [`push`] and [`pull`], refuses
/// while the user has an unfinished Git operation ([`pending_operation`]).
pub fn set_remote(dir: &Path, url: &str) -> Result<(), MusterError> {
    require_repo(dir)?;
    ensure_no_pending_operation(dir)?;
    if has_remote(dir) {
        check(dir, &["remote", "set-url", REMOTE, url])
    } else {
        check(dir, &["remote", "add", REMOTE, url])
    }
}

/// Pushes the current branch to `origin` (no-op without local commits).
pub fn push(dir: &Path) -> Result<(), MusterError> {
    require_remote(dir)?;
    ensure_no_pending_operation(dir)?;
    if !has_commits(dir) {
        return Ok(());
    }
    let branch = current_branch(dir)?;
    let refspec = format!("HEAD:refs/heads/{branch}");
    check_network(dir, &["push", "--quiet", "-u", REMOTE, &refspec])
}

/// What one fetch of this process saw. It comes from that fetch's own output:
/// `FETCH_HEAD` and the refs can be rewritten by any other git meanwhile.
pub(crate) struct Served {
    /// [`remote_settings`] from before the fetch.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    settings: String,
    /// `<commit> <branch>` for each branch.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    branches: Vec<String>,
}

/// `git fetch origin`. `None` when git is too old (before 2.41) to say what
/// the remote served; it then refuses the option before connecting.
fn fetch(dir: &Path) -> Result<Option<Served>, MusterError> {
    #[cfg(feature = "native")]
    {
        let settings = remote_settings(dir)?;
        let args = ["fetch", "--porcelain", "--verbose", REMOTE];
        let out = run_network(dir, &args)?;
        if out.status.code() != Some(USAGE_ERROR) {
            let branches = served_branches(&out.stdout, &format!("refs/remotes/{REMOTE}/"));
            succeeded(&args, out)?;
            return Ok(Some(Served { settings, branches }));
        }
    }
    check_network(dir, &["fetch", "--quiet", REMOTE])?;
    Ok(None)
}

/// Exit code of git for an option it does not know.
#[cfg(feature = "native")]
const USAGE_ERROR: i32 = 129;

/// The branches in the output of `git fetch --porcelain --verbose`, one
/// `<flag> <old commit> <new commit> <local ref>` per line.
#[cfg(feature = "native")]
fn served_branches(porcelain: &[u8], prefix: &str) -> Vec<String> {
    String::from_utf8_lossy(porcelain)
        .lines()
        // `-` was pruned and `!` refused.
        .filter(|line| !line.starts_with(['-', '!']))
        .filter_map(|line| {
            let mut fields = line.get(2..)?.splitn(3, ' ').skip(1);
            let commit = fields.next()?;
            let branch = fields.next()?.strip_prefix(prefix)?;
            Some(format!("{commit} {branch}"))
        })
        .collect()
}

/// The settings that decide what `origin` is and what a push sends there, as
/// `<key>\n<value>` entries ending in a NUL.
#[cfg(feature = "native")]
fn remote_settings(dir: &Path) -> Result<String, MusterError> {
    let keys = r"^(remote\.origin\.|url\.|push\.followtags$)";
    let out = run(dir, &["config", "-z", "--get-regexp", keys])?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether a [`push`] after the [`pull_served`] that returned `served` would
/// change nothing: the remote had exactly this commit as its copy of the
/// branch, the upstream is already set, and pushes go where it fetched from.
/// When in doubt, `false`: git then decides as always.
#[cfg(feature = "native")]
pub(crate) fn nothing_to_push(dir: &Path, served: &Served) -> bool {
    check_nothing_to_push(dir, served).unwrap_or(false)
}

/// The in-memory git has no connections to save.
#[cfg(not(feature = "native"))]
pub(crate) fn nothing_to_push(_: &Path, _: &Served) -> bool {
    false
}

#[cfg(feature = "native")]
fn check_nothing_to_push(dir: &Path, served: &Served) -> Result<bool, MusterError> {
    let branch = current_branch(dir)?;
    let head = head_commit(dir)?;
    let mut urls = 0;
    let mut refspecs = Vec::new();
    for entry in served.settings.split_terminator('\0') {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        match key {
            "remote.origin.url" => urls += 1,
            "remote.origin.fetch" => refspecs.push(value),
            // They send a push somewhere else, or more than this branch.
            "remote.origin.pushurl" | "remote.origin.mirror" | "push.followtags" => {
                return Ok(false)
            }
            _ if key.ends_with(".pushinsteadof") => return Ok(false),
            _ => {}
        }
    }
    let tracking = format!("refs/remotes/{REMOTE}/{branch}");
    let refs = run(
        dir,
        &[
            "for-each-ref",
            "--format=%(objectname) %(upstream)",
            &format!("refs/heads/{branch}"),
            &tracking,
        ],
    )?;
    let refs = String::from_utf8_lossy(&refs.stdout);
    let published = refs.lines().eq([
        format!("{head} {tracking}").as_str(),
        format!("{head} ").as_str(),
    ]);
    Ok(published
        && served.branches.contains(&format!("{head} {branch}"))
        && urls == 1
        && refspecs == ["+refs/heads/*:refs/remotes/origin/*"]
        && remote_settings(dir)? == served.settings)
}

/// Whether `error` is a [`push`] git refused because the remote gained commits
/// this repository has not pulled yet (another machine pushed in between).
pub fn push_was_behind(error: &MusterError) -> bool {
    matches!(error, MusterError::Operational(message)
        if message.starts_with("git push failed")
            && (message.contains("(fetch first)") || message.contains("(non-fast-forward)")))
}

/// Fetches `origin` and integrates its copy of the current branch. When the
/// remote only serves another branch (fleet bundles publish `refs/heads/main`),
/// an unborn repository aligns its HEAD with the remote's branch; a repository
/// with its own history is refused by name instead of silently looking empty.
pub fn pull(dir: &Path) -> Result<Pulled, MusterError> {
    pull_after(None, dir).map(|(pulled, _)| pulled)
}

/// [`pull`] that skips its fetch when [`Prefetched::if_nothing_new`]. Also
/// returns what the remote served, when git can tell.
pub(crate) fn pull_after(
    prefetched: Option<Prefetched>,
    dir: &Path,
) -> Result<(Pulled, Option<Served>), MusterError> {
    require_remote(dir)?;
    ensure_no_pending_operation(dir)?;
    let served = match prefetched {
        Some(prefetched) => prefetched.if_nothing_new(dir)?,
        None => None,
    };
    let served = match served {
        Some(served) => Some(served),
        None => fetch(dir)?,
    };
    integrate(dir).map(|pulled| (pulled, served))
}

/// The local half of a [`pull`]: brings the fetched branch into this one.
fn integrate(dir: &Path) -> Result<Pulled, MusterError> {
    let branch = current_branch(dir)?;
    let upstream = format!("{REMOTE}/{branch}");
    let upstream_ref = format!("refs/remotes/{upstream}");
    if !run(dir, &["rev-parse", "--verify", "--quiet", &upstream_ref])?
        .status
        .success()
    {
        let listing = run(
            dir,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/remotes/{REMOTE}/"),
            ],
        )?;
        let remote_refs = String::from_utf8_lossy(&listing.stdout);
        let remote_branches: Vec<String> = remote_refs
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.ends_with("/HEAD"))
            .map(|line| {
                line.strip_prefix(&format!("refs/remotes/{REMOTE}/"))
                    .unwrap_or(line)
                    .to_owned()
            })
            .collect();
        if remote_branches.is_empty() {
            return Ok(Pulled::Empty);
        }
        let served = remote_branches.join(", ");
        if !has_commits(dir) && remote_branches.len() == 1 {
            // Nothing local to lose: point the unborn HEAD at the branch the
            // remote actually serves (e.g. origin/main) and integrate it.
            let aligned = remote_branches[0]
                .strip_prefix(&format!("{REMOTE}/"))
                .unwrap_or(&remote_branches[0])
                .to_owned();
            check(
                dir,
                &["symbolic-ref", "HEAD", &format!("refs/heads/{aligned}")],
            )?;
            return integrate(dir);
        }
        return Err(MusterError::Operational(format!(
            "the remote serves {served} but this repository is on {branch} with its own \
             history; muster integrates the same branch on both sides (rename the local \
             branch, or publish the fleet on it)"
        )));
    }
    if !has_commits(dir) {
        check(dir, &["reset", "--quiet", "--hard", &upstream])?;
        return Ok(Pulled::Joined {
            backup: JOIN_BACKUP_REF,
        });
    }
    let related = run(dir, &["merge-base", "HEAD", &upstream])?
        .status
        .success();
    if !related {
        check(dir, &["update-ref", JOIN_BACKUP_REF, "HEAD"])?;
        check(dir, &["reset", "--quiet", "--hard", &upstream])?;
        return Ok(Pulled::Joined {
            backup: JOIN_BACKUP_REF,
        });
    }
    let mut args: Vec<&str> = Vec::new();
    if !has_config(dir, "user.email") {
        args.extend([
            "-c",
            "user.name=Muster",
            "-c",
            "user.email=muster@localhost",
        ]);
    }
    args.extend(["rebase", "--quiet", &upstream]);
    if let Err(e) = check(dir, &args) {
        let _ = run(dir, &["rebase", "--abort"]);
        return Err(MusterError::Operational(format!(
            "local changes conflict with {upstream}; resolve manually: {e}"
        )));
    }
    Ok(Pulled::Updated)
}

/// What a [`prefetch`] asked and what it was told.
#[cfg(feature = "native")]
pub(crate) struct Prefetched {
    /// [`remote_settings`] from before the download.
    settings: String,
    /// `<commit> <branch>` for each branch the remote served, from the
    /// output of that very download: other processes can move its refs.
    branches: Result<Vec<String>, MusterError>,
}

/// Downloads what a [`pull`] is about to ask for, without the mutation lock.
/// It only adds objects and moves the refs below [`INCOMING`], so no command
/// sees a difference, and the pull still fetches for itself unless
/// [`Prefetched::if_nothing_new`]. `None` when it could not help.
#[cfg(feature = "native")]
pub(crate) fn prefetch(dir: &Path) -> Option<Prefetched> {
    let settings = remote_settings(dir).ok()?;
    let mut refspecs = settings
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("remote.origin.fetch\n"));
    let usual = "+refs/heads/*:refs/remotes/origin/*";
    if (refspecs.next(), refspecs.next()) != (Some(usual), None) {
        return None;
    }
    let refspec = format!("+refs/heads/*:{INCOMING}*");
    let args = [
        // Maintenance is left to the commands that hold the lock.
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "fetch",
        "--porcelain",
        "--verbose",
        // Another command may be fetching right now, and that file is shared.
        "--no-write-fetch-head",
        "--no-tags",
        "--prune",
        // Empty: the remote-tracking refs stay as they are.
        "--refmap=",
        REMOTE,
        &refspec,
    ];
    let out = run_network(dir, &args).ok()?;
    // git before 2.41 refuses `--porcelain` before connecting.
    if out.status.code() == Some(USAGE_ERROR) {
        return None;
    }
    let branches = served_branches(&out.stdout, INCOMING);
    match succeeded(&args, out) {
        // Its own refs were in the way (a killed download still running).
        Err(e) if e.to_string().contains(INCOMING) => None,
        done => Some(Prefetched {
            settings,
            branches: done.map(|()| branches),
        }),
    }
}

#[cfg(feature = "native")]
impl Prefetched {
    /// What the remote served, if that is exactly what this repository already
    /// had fetched and it still would be asked for the same: fetching again
    /// would change nothing. An error of the download is only the pull's own when
    /// the remote is still the one that caused it.
    fn if_nothing_new(self, dir: &Path) -> Result<Option<Served>, MusterError> {
        if !remote_settings(dir).is_ok_and(|now| now == self.settings) {
            return Ok(None);
        }
        let mut served = self.branches?;
        let prefix = format!("refs/remotes/{REMOTE}/");
        let format = "--format=%(objectname) %(refname)";
        let out = run(dir, &["for-each-ref", format, &prefix])?;
        let refs = String::from_utf8_lossy(&out.stdout);
        let mut tracked: Vec<String> = refs
            .lines()
            .map(|line| line.replacen(&prefix, "", 1))
            .filter(|line| !line.ends_with(" HEAD"))
            .collect();
        served.sort();
        tracked.sort();
        let nothing_new = out.status.success() && !served.is_empty() && served == tracked;
        Ok(nothing_new.then_some(Served {
            settings: self.settings,
            branches: served,
        }))
    }
}

/// The WebAssembly build has no network to wait for.
#[cfg(not(feature = "native"))]
pub(crate) enum Prefetched {}

#[cfg(not(feature = "native"))]
impl Prefetched {
    fn if_nothing_new(self, _: &Path) -> Result<Option<Served>, MusterError> {
        match self {}
    }
}

/// Transports git may use for skill sources: https, ssh and local files only.
const SOURCE_TRANSPORT: [&str; 8] = [
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "protocol.ssh.allow=always",
    "-c",
    "protocol.file.allow=user",
];

/// Shallow copy of `url` at `git_ref` (default: the remote HEAD) in `dest`:
/// `git clone --depth 1` the first time, then `git fetch --depth 1` and a
/// forced checkout of `FETCH_HEAD`. Returns the checked-out commit.
pub fn shallow_fetch(url: &str, git_ref: Option<&str>, dest: &Path) -> Result<String, MusterError> {
    if !is_repo(dest) {
        if crate::platform::exists(&dest) {
            crate::platform::fs::remove_dir_all(dest)
                .map_err(|e| MusterError::Operational(format!("{}: {e}", dest.display())))?;
        }
        let parent = dest.parent().unwrap_or(dest);
        crate::platform::fs::create_dir_all(parent)
            .map_err(|e| MusterError::Operational(format!("{}: {e}", parent.display())))?;
        let dest_text = dest.to_string_lossy();
        let short_name = git_ref.filter(|r| !is_full_ref(r));
        let mut args = SOURCE_TRANSPORT.to_vec();
        args.extend(["clone", "--quiet", "--depth", "1"]);
        if let Some(r) = short_name {
            args.extend(["--branch", r]);
        }
        args.extend(["--", url, &dest_text]);
        check_network(parent, &args)?;
        if git_ref.is_none() || short_name.is_some() {
            return head_commit(dest);
        }
        // Any other ref is fetched below, as every later update does.
    }
    check(dest, &["remote", "set-url", "--", REMOTE, url])?;
    let target = git_ref.unwrap_or("HEAD");
    let mut args = SOURCE_TRANSPORT.to_vec();
    args.extend(["fetch", "--quiet", "--depth", "1", "--", REMOTE, target]);
    check_network(dest, &args)?;
    check(dest, &["checkout", "--quiet", "--force", "FETCH_HEAD"])?;
    head_commit(dest)
}

/// Whether `git clone --branch`, which takes only the short name of a branch or
/// tag, cannot find `git_ref`: a commit id, `HEAD` or a name with its folder.
fn is_full_ref(git_ref: &str) -> bool {
    let commit = matches!(git_ref.len(), 40 | 64) && git_ref.bytes().all(|b| b.is_ascii_hexdigit());
    commit
        || git_ref == "HEAD"
        || ["refs/", "heads/", "tags/"]
            .iter()
            .any(|folder| git_ref.starts_with(folder))
}

/// The commit `HEAD` points at.
pub fn head_commit(dir: &Path) -> Result<String, MusterError> {
    let out = run(dir, &["rev-parse", "HEAD"])?;
    if !out.status.success() {
        return Err(MusterError::Operational(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git --version`, or `None` when git cannot be run.
pub fn version() -> Option<String> {
    #[cfg(not(feature = "native"))]
    return Some("git version 2 (in-memory)".into());
    #[cfg(feature = "native")]
    {
        let out = Command::new("git").arg("--version").output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// Local view of the config repo, without touching the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    /// Paths with uncommitted changes (`git status --porcelain`).
    pub changed: usize,
    pub has_remote: bool,
    /// Commits ahead of / behind the upstream branch as of the last fetch;
    /// `None` when the branch has no upstream.
    pub ahead_behind: Option<(u64, u64)>,
}

pub fn status(dir: &Path) -> Result<RepoStatus, MusterError> {
    require_repo(dir)?;
    let porcelain = run(dir, &["status", "--porcelain"])?;
    if !porcelain.status.success() {
        return Err(MusterError::Operational(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&porcelain.stderr).trim()
        )));
    }
    let changed = String::from_utf8_lossy(&porcelain.stdout).lines().count();
    let counts = run(
        dir,
        &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
    )?;
    let ahead_behind = counts
        .status
        .success()
        .then(|| {
            let text = String::from_utf8_lossy(&counts.stdout).to_string();
            let mut parts = text.split_whitespace().map(|n| n.parse::<u64>().ok());
            Some((parts.next()??, parts.next()??))
        })
        .flatten();
    Ok(RepoStatus {
        changed,
        has_remote: has_remote(dir),
        ahead_behind,
    })
}

/// The fleet branch every Muster repo works on.
pub const MAIN_BRANCH: &str = "main";

/// Whether git can open the repository at all (a damaged `.git` cannot).
pub fn opens(dir: &Path) -> bool {
    run(dir, &["rev-parse", "--git-dir"]).is_ok_and(|o| o.status.success())
}

/// `.git/index.lock` when it exists: a git process holds the index, or one
/// was killed while holding it.
pub fn index_lock(dir: &Path) -> Option<PathBuf> {
    git_path(dir, "index.lock")
        .ok()
        .filter(|p| crate::platform::exists(&p))
}

/// Whether HEAD points at a commit instead of a branch.
pub fn detached(dir: &Path) -> bool {
    has_commits(dir) && !run(dir, &["symbolic-ref", "-q", "HEAD"]).is_ok_and(|o| o.status.success())
}

/// Puts a detached HEAD back on `main` without losing a commit: checks `main`
/// out when it already contains HEAD, or moves `main` forward to HEAD when
/// HEAD contains it. Refuses when both have commits of their own.
pub fn attach_head(dir: &Path) -> Result<(), MusterError> {
    let branch = format!("refs/heads/{MAIN_BRANCH}");
    if !run(dir, &["rev-parse", "--verify", "--quiet", &branch])?
        .status
        .success()
    {
        return check(dir, &["checkout", "--quiet", "-b", MAIN_BRANCH]);
    }
    let contains = |ancestor: &str, descendant: &str| {
        run(dir, &["merge-base", "--is-ancestor", ancestor, descendant])
            .is_ok_and(|o| o.status.success())
    };
    if contains("HEAD", MAIN_BRANCH) {
        check(dir, &["checkout", "--quiet", MAIN_BRANCH])
    } else if contains(MAIN_BRANCH, "HEAD") {
        check(dir, &["checkout", "--quiet", "-B", MAIN_BRANCH])
    } else {
        Err(MusterError::Operational(format!(
            "HEAD and `{MAIN_BRANCH}` both have commits of their own; merge them by hand \
             (`git -C {} merge HEAD` after `git checkout {MAIN_BRANCH}`)",
            dir.display()
        )))
    }
}

/// Cancels the unfinished operation (or index conflict) `pending` describes,
/// putting the repository back where it was before it started.
pub fn abort_operation(dir: &Path, pending: &PendingOperation) -> Result<(), MusterError> {
    let abort: &[&str] = match pending.operation {
        Some("a merge") => &["merge", "--abort"],
        Some("a rebase") => &["rebase", "--abort"],
        Some("a `git am`") => &["am", "--abort"],
        Some("a cherry-pick") | Some("a cherry-pick or revert sequence") => {
            &["cherry-pick", "--abort"]
        }
        Some("a revert") => &["revert", "--abort"],
        _ => &["reset", "--quiet", "--merge"],
    };
    if check(dir, abort).is_err() && pending.operation.is_some() {
        // A sequence started by `git revert` refuses `cherry-pick --abort`.
        check(dir, &["revert", "--abort"])?;
    }
    if !pending.unmerged.is_empty() && pending.operation.is_none() {
        let mut args = vec!["checkout", "HEAD", "--"];
        args.extend(pending.unmerged.iter().map(String::as_str));
        check(dir, &args)?;
    }
    Ok(())
}

/// Re-creates a repository whose `.git` cannot be opened: the old one is
/// moved to `aside`, a new one is fetched from `url` and the working tree is
/// kept as uncommitted changes on top of the remote branch.
pub fn rebuild(dir: &Path, url: &str, aside: &Path) -> Result<(), MusterError> {
    crate::platform::fs::rename(dir.join(".git"), aside)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", aside.display())))?;
    init_repo(dir)?;
    check(dir, &["remote", "add", REMOTE, url])?;
    check_network(dir, &["fetch", "--quiet", REMOTE])?;
    let upstream = format!("{REMOTE}/{MAIN_BRANCH}");
    if run(dir, &["rev-parse", "--verify", "--quiet", &upstream])?
        .status
        .success()
    {
        check(dir, &["reset", "--quiet", "--mixed", &upstream])?;
        check(dir, &["branch", "--quiet", "--set-upstream-to", &upstream])?;
    }
    Ok(())
}

/// The `origin` URL read straight from `.git/config`, for a repository git
/// itself can no longer open.
pub fn remote_url_from_config(dir: &Path) -> Option<String> {
    let text = crate::platform::fs::read_to_string(dir.join(".git/config")).ok()?;
    let mut in_origin = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line == "[remote \"origin\"]";
        } else if in_origin {
            if let Some(url) = line.strip_prefix("url").map(str::trim_start) {
                return url.strip_prefix('=').map(|u| u.trim().to_string());
            }
        }
    }
    None
}

/// Up to `limit` newest commits touching any of `paths`.
pub fn commits_touching_any(dir: &Path, paths: &[&str], limit: usize) -> Vec<String> {
    let limit = format!("-n{limit}");
    let mut args = vec!["log", "--format=%H", limit.as_str(), "--"];
    args.extend_from_slice(paths);
    run(dir, &args)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Tracked files under `paths` whose working-tree copy differs from
/// `commit` (changed, deleted, or absent from `commit`).
pub fn differing_paths(dir: &Path, commit: &str, paths: &[&str]) -> Vec<String> {
    let mut args = vec![
        "--no-optional-locks",
        "diff",
        "--name-only",
        "--no-renames",
        commit,
        "--",
    ];
    args.extend_from_slice(paths);
    run(dir, &args)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Files under `paths` (all when empty) whose index or working copy differs
/// from HEAD, conflicted ones included.
pub fn changed_paths(dir: &Path, paths: &[&str]) -> Vec<String> {
    let mut args = vec![
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=no",
        "--",
    ];
    args.extend_from_slice(paths);
    run(dir, &args)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split('\0')
                .filter_map(|entry| entry.get(3..))
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The staged copy of `rel` when it differs from the working copy (a version
/// only the index holds), `None` otherwise or for an unmerged path.
pub fn staged_only(dir: &Path, rel: &str) -> Option<Vec<u8>> {
    let differs = run(dir, &["--no-optional-locks", "diff", "--quiet", "--", rel])
        .is_ok_and(|o| o.status.code() == Some(1));
    if !differs {
        return None;
    }
    run(dir, &["show", &format!(":0:{rel}")])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout)
}

/// The index file, so a caller can put staged state back exactly.
pub fn index_file(dir: &Path) -> Option<PathBuf> {
    git_path(dir, "index").ok()
}

/// Tracked and untracked (not ignored) files under `paths`.
pub fn listed(dir: &Path, paths: &[&str]) -> Vec<String> {
    let mut args = vec![
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
    ];
    args.extend_from_slice(paths);
    let mut files: Vec<String> = run(dir, &args)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    files.dedup();
    files
}

/// Untracked (and not ignored) files under `paths`.
pub fn untracked(dir: &Path, paths: &[&str]) -> Vec<String> {
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "--"];
    args.extend_from_slice(paths);
    run(dir, &args)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn current_branch(dir: &Path) -> Result<String, MusterError> {
    let out = run(dir, &["symbolic-ref", "--short", "HEAD"])?;
    if !out.status.success() {
        return Err(MusterError::Operational(
            "config repo is on a detached HEAD; check out a branch first".into(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn has_commits(dir: &Path) -> bool {
    run(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok_and(|o| o.status.success())
}

fn has_config(dir: &Path, key: &str) -> bool {
    run(dir, &["config", "--get", key])
        .is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
}

fn require_repo(dir: &Path) -> Result<(), MusterError> {
    if is_repo(dir) {
        Ok(())
    } else {
        Err(MusterError::Operational(format!(
            "{} is not a git repository; run `muster init` first",
            dir.display()
        )))
    }
}

/// Whether `rel_path` (relative to the repo root) has uncommitted local
/// changes: untracked, modified or staged. Used to tell a request that never
/// reached a commit apart from one that is at least recorded locally.
pub fn path_dirty(dir: &Path, rel_path: &str) -> Result<bool, MusterError> {
    require_repo(dir)?;
    let out = run(dir, &["status", "--porcelain", "--", rel_path])?;
    if !out.status.success() {
        return Err(MusterError::Operational(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Whether `rel_path` exists in the last-known state of the fleet remote:
/// the current branch's tracking ref (`origin/<branch>`, updated by every
/// fetch, pull and push), or `@{upstream}` when only that is configured.
/// `Some(true)` = published as of the last sync, `Some(false)` = committed
/// but not on the remote yet, `None` = no remote state is known locally, so
/// publication cannot be determined without the network.
pub fn path_on_upstream(dir: &Path, rel_path: &str) -> Result<Option<bool>, MusterError> {
    require_repo(dir)?;
    let Some(target) = upstream_ref(dir) else {
        return Ok(None);
    };
    let check = run(dir, &["cat-file", "-e", &format!("{target}:{rel_path}")])?;
    Ok(Some(check.status.success()))
}

/// The last-known state of the fleet remote: the current branch's tracking
/// ref (updated by every fetch, pull and push), falling back to
/// `@{upstream}` (set by `git push -u`).
fn upstream_ref(dir: &Path) -> Option<String> {
    let mut candidates = Vec::new();
    if let Ok(branch) = current_branch(dir) {
        candidates.push(format!("refs/remotes/{REMOTE}/{branch}"));
    }
    candidates.push("@{upstream}".to_owned());
    candidates.into_iter().find(|rev| {
        run(dir, &["rev-parse", "--verify", "--quiet", rev]).is_ok_and(|out| out.status.success())
    })
}

/// Whether `rel_path` differs from the last-known state of the fleet remote
/// (committed, staged or not, untracked files included): a change made on
/// this machine and not published yet. Without a remote every change is
/// local; with one whose state is unknown, `None`.
pub fn differs_from_upstream(dir: &Path, rel_path: &str) -> Result<Option<bool>, MusterError> {
    require_repo(dir)?;
    let Some(target) = upstream_ref(dir) else {
        return Ok((!has_remote(dir)).then_some(true));
    };
    let diff = run(dir, &["diff", "--quiet", &target, "--", rel_path])?;
    if diff.status.code() == Some(1) {
        return Ok(Some(true));
    }
    let untracked = run(
        dir,
        &["ls-files", "--others", "--exclude-standard", "--", rel_path],
    )?;
    Ok(Some(!untracked.stdout.is_empty()))
}

fn require_remote(dir: &Path) -> Result<(), MusterError> {
    require_repo(dir)?;
    if has_remote(dir) {
        Ok(())
    } else {
        Err(MusterError::Usage(
            "no remote configured; run `muster sync --remote <url>` first".into(),
        ))
    }
}

/// Some agent shells (Gemini CLI) export `core.sshCommand=""` through
/// `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_<n>`, so every SSH fetch or push fails
/// with "cannot run : No such file or directory". `GIT_SSH_COMMAND` wins over
/// that setting: when it (and `GIT_SSH`) is unset and the override is empty,
/// use plain `ssh`. Call once at startup, before threads exist.
pub fn repair_empty_ssh_command() {
    if let Some(value) = empty_ssh_command_override(|key| crate::platform::env::var(key).ok()) {
        std::env::set_var("GIT_SSH_COMMAND", value);
    }
}

fn empty_ssh_command_override(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |key: &str| var(key).filter(|v| !v.trim().is_empty());
    // `GIT_CONFIG_PARAMETERS` (`git -c`) outranks `GIT_CONFIG_COUNT`: when it
    // names the setting, leave the decision to git.
    let in_parameters = var("GIT_CONFIG_PARAMETERS")
        .is_some_and(|p| parameter_keys(&p).any(|k| k.eq_ignore_ascii_case("core.sshCommand")));
    if set("GIT_SSH_COMMAND").is_some() || in_parameters {
        return None;
    }
    let count: usize = var("GIT_CONFIG_COUNT")?.trim().parse().ok()?;
    let mut empty = false;
    for n in 0..count.min(1000) {
        if var(&format!("GIT_CONFIG_KEY_{n}"))
            .is_some_and(|k| k.trim().eq_ignore_ascii_case("core.sshCommand"))
        {
            // The last occurrence wins, as in git.
            empty = var(&format!("GIT_CONFIG_VALUE_{n}")).is_none_or(|v| v.trim().is_empty());
        }
    }
    // `core.sshCommand` outranks `GIT_SSH`, so an empty one hides it too:
    // run the program `GIT_SSH` names, else plain `ssh`.
    empty.then(|| match set("GIT_SSH") {
        Some(program) => format!("'{}'", program.replace('\'', r"'\''")),
        None => "ssh".to_string(),
    })
}

/// Keys in `GIT_CONFIG_PARAMETERS`: single-quoted `'key'='value'` pairs (or
/// the older `'key=value'`), separated by spaces, with `'\''` for a quote.
fn parameter_keys(parameters: &str) -> impl Iterator<Item = String> + '_ {
    let mut chars = parameters.chars().peekable();
    let quoted = move || -> Option<String> {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next()? != '\'' {
            return None;
        }
        let mut text = String::new();
        loop {
            match chars.next()? {
                '\'' if chars.peek() == Some(&'\\') => {
                    // `'\''`: close, escaped quote, reopen.
                    chars.next();
                    chars.next();
                    chars.next();
                    text.push('\'');
                }
                '\'' => break,
                c => text.push(c),
            }
        }
        // `'key'='value'`: skip the value.
        if chars.peek() == Some(&'=') {
            chars.next();
            let _ = quoted_value(&mut chars);
            return Some(text);
        }
        Some(text.split('=').next().unwrap_or_default().to_string())
    };
    std::iter::from_fn(quoted)
}

fn quoted_value(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
    if chars.next()? != '\'' {
        return None;
    }
    loop {
        match chars.next()? {
            '\'' if chars.peek() == Some(&'\\') => {
                chars.next();
                chars.next();
                chars.next();
            }
            '\'' => return Some(()),
            _ => {}
        }
    }
}

fn run(dir: &Path, args: &[&str]) -> Result<Output, MusterError> {
    run_with(dir, args, &[])
}

fn run_with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Output, MusterError> {
    // The WebAssembly build has no processes: an in-memory git interprets
    // the same arguments (see `platform::memgit`).
    #[cfg(not(feature = "native"))]
    {
        let _ = env;
        Ok(crate::platform::memgit::run(dir, args))
    }
    #[cfg(feature = "native")]
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(env.iter().copied())
        .output()
        .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))
}

fn check(dir: &Path, args: &[&str]) -> Result<(), MusterError> {
    succeeded(args, run(dir, args)?)
}

/// [`check`] for a command that talks to a remote: one that goes silent fails
/// instead of blocking this machine for good.
fn check_network(dir: &Path, args: &[&str]) -> Result<(), MusterError> {
    succeeded(args, run_network(dir, args)?)
}

fn run_network(dir: &Path, args: &[&str]) -> Result<Output, MusterError> {
    #[cfg(feature = "native")]
    let limits = silence_limits(dir, args);
    #[cfg(not(feature = "native"))]
    let limits = [];
    run_with(dir, args, &limits)
}

/// Plain `ssh` plus the limits the user's ssh config leaves unset (`ssh -G`
/// reads it without connecting). They measure silence, not duration: a slow
/// link that still answers is never cut. A jump host's own handshake counts as
/// connecting, so it gets longer. An explicit `ServerAliveInterval 0` reads
/// like the default there and gets the limit too. git appends the arguments.
#[cfg(feature = "native")]
const SSH_WITH_LIMITS: &str = r#"muster_ssh() {
  set_=$(ssh -G "$@" </dev/null 2>/dev/null | tr '\n' ';')
  wait_=30
  case ";$set_" in
    *";proxyjump none;"*|*";proxycommand none;"*) ;;
    *";proxyjump "*|*";proxycommand "*) wait_=60 ;;
  esac
  case ";$set_" in *";serveraliveinterval 0;"*) set -- -o ServerAliveInterval=15 "$@" ;; esac
  case ";$set_" in *";connecttimeout none;"*) set -- -o ConnectTimeout=$wait_ "$@" ;; esac
  exec ssh "$@"
}; muster_ssh"#;

/// Environment that makes git give up on a remote that stays silent for about
/// a minute. Whatever the user configured for ssh or http is left alone.
#[cfg(feature = "native")]
fn silence_limits(dir: &Path, args: &[&str]) -> Vec<(&'static str, &'static str)> {
    let keys = r"^(core\.sshcommand|ssh\.variant)$";
    let configured = match run(dir, &["config", "--name-only", "--get-regexp", keys]) {
        // Exit code 1: none of them is set.
        Ok(out) => out.status.code() != Some(1),
        Err(_) => return Vec::new(),
    };
    let set = |key: &str| std::env::var_os(key).is_some();
    let own_ssh = configured
        || set("GIT_SSH")
        || set("GIT_SSH_VARIANT")
        // Plain `ssh` is what git runs by default.
        || std::env::var_os("GIT_SSH_COMMAND").is_some_and(|command| command != "ssh");
    let mut limits = Vec::new();
    if !own_ssh {
        limits.extend([
            ("GIT_SSH_COMMAND", SSH_WITH_LIMITS),
            ("GIT_SSH_VARIANT", "ssh"),
        ]);
    }
    let own_http = set("GIT_HTTP_LOW_SPEED_LIMIT") || set("GIT_HTTP_LOW_SPEED_TIME");
    if !own_http && http_limits_unset(dir, args) {
        // One byte per second: a server that is still working sends keepalives.
        limits.extend([
            ("GIT_HTTP_LOW_SPEED_LIMIT", "1"),
            ("GIT_HTTP_LOW_SPEED_TIME", "60"),
        ]);
    }
    limits
}

/// Whether `args` talks to http(s) servers for which the user set no limit of
/// their own. `http.<url>.lowSpeedTime` counts only for the servers it names.
#[cfg(feature = "native")]
fn http_limits_unset(dir: &Path, args: &[&str]) -> bool {
    // Both apply the user's `url.<base>.insteadOf` and connect to nobody.
    let urls = if args.contains(&"push") {
        run(dir, &["remote", "get-url", "--push", "--all", REMOTE])
    } else {
        let remote = args.iter().skip_while(|arg| **arg != "--").nth(1);
        run(
            dir,
            &["ls-remote", "--get-url", "--", remote.unwrap_or(&REMOTE)],
        )
    };
    let Some(urls) = urls.ok().filter(|out| out.status.success()) else {
        return false;
    };
    String::from_utf8_lossy(&urls.stdout).lines().all(|url| {
        url.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("http"))
            && run(dir, &["config", "--get-urlmatch", "http", url]).is_ok_and(|out| {
                matches!(out.status.code(), Some(0 | 1))
                    && !String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|setting| setting.starts_with("http.lowspeed"))
            })
    })
}

fn succeeded(args: &[&str], out: Output) -> Result<(), MusterError> {
    if out.status.success() {
        Ok(())
    } else {
        Err(MusterError::Operational(format!(
            "git {} failed: {}",
            args.iter()
                .find(|a| !a.starts_with('-') && !a.contains('='))
                .unwrap_or(&"command"),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// Undoes a pull that produced a state this machine refuses: back to `previous`,
/// or, when the repo had no commits before the pull, back to an empty repo
/// (the files the pull checked out are removed).
pub fn restore_after_pull(dir: &Path, previous: Option<&str>) -> Result<(), MusterError> {
    match previous {
        Some(commit) => check(dir, &["reset", "--quiet", "--hard", commit]),
        None => {
            let listed = run(dir, &["ls-files", "-z"])?;
            for rel in String::from_utf8_lossy(&listed.stdout).split('\0') {
                if !rel.is_empty() {
                    let _ = crate::platform::fs::remove_file(dir.join(rel));
                }
            }
            check(dir, &["update-ref", "-d", "HEAD"])?;
            check(
                dir,
                &["rm", "-r", "--cached", "--quiet", "--ignore-unmatch", "."],
            )
        }
    }
}

/// The commit `HEAD` points at, or `None` for a repo without commits.
pub fn head_commit_opt(dir: &Path) -> Option<String> {
    if has_commits(dir) {
        head_commit(dir).ok()
    } else {
        None
    }
}

/// `path` as of `commit` (`git show <commit>:<path>`), if it existed.
pub fn file_at(dir: &Path, commit: &str, path: &str) -> Option<String> {
    let out = run(dir, &["show", &format!("{commit}:{path}")]).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Hands `visit` the file `path` as of each of `commits`, in order, as
/// [`file_at`] would read it (`None`: git says it is missing), all from one
/// `git cat-file --batch`. `None` when anything else happens, possibly after
/// some calls to `visit`: what it was given is then incomplete.
///
/// Each request carries its commit, which git repeats in the reply, so a file
/// is never taken for the one of another commit. Git splits that line at
/// whitespace, so a path with any gets `None`.
///
/// Every request is written, and git's input closed, by a thread of its own:
/// as with [`file_at`], the only wait is for git to finish its output.
#[cfg(feature = "native")]
pub(crate) fn each_file_at(
    dir: &Path,
    commits: &[&str],
    path: &str,
    visit: &mut dyn FnMut(Option<String>),
) -> Option<()> {
    use std::process::Stdio;
    if path.contains(char::is_whitespace) {
        return None;
    }
    let input: String = commits
        .iter()
        .map(|c| format!("{c}:{path} {c}\n"))
        .collect();
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("cat-file")
        .arg("--batch=%(objectname) %(objecttype) %(objectsize) %(rest)")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    std::thread::scope(|scope| {
        // Fails, instead of panicking, when the system has no thread to give.
        let writer = std::thread::Builder::new().spawn_scoped(scope, move || {
            // A git that stops reading also cuts its output short.
            let _ = stdin.map(|mut pipe| std::io::Write::write_all(&mut pipe, input.as_bytes()));
        });
        let read = writer.ok().and(stdout).and_then(|stdout| {
            read_batch(&mut std::io::BufReader::new(stdout), commits, path, visit)
        });
        if read.is_none() {
            let _ = child.kill();
        }
        let ended_well = child.wait().is_ok_and(|status| status.success());
        read.filter(|()| ended_well)
    })
}

/// The replies to the requests of [`each_file_at`], and nothing after them:
/// `<object> blob <size> <commit>`, the bytes and a newline, or
/// `<commit>:<path> missing`.
#[cfg(feature = "native")]
pub(crate) fn read_batch(
    out: &mut dyn std::io::BufRead,
    commits: &[&str],
    path: &str,
    visit: &mut dyn FnMut(Option<String>),
) -> Option<()> {
    use std::io::Read;
    for commit in commits {
        let mut header = Vec::new();
        out.read_until(b'\n', &mut header).ok()?;
        let header = std::str::from_utf8(&header).ok()?.strip_suffix('\n')?;
        if header == format!("{commit}:{path} missing") {
            visit(None);
            continue;
        }
        let [_, "blob", size, asked] = header.split(' ').collect::<Vec<_>>()[..] else {
            return None;
        };
        if asked != *commit {
            return None;
        }
        let size: u64 = size.parse().ok()?;
        // Grows with what arrives: a damaged object can claim any size.
        let mut bytes = Vec::new();
        (&mut *out).take(size).read_to_end(&mut bytes).ok()?;
        let mut end = [0];
        out.read_exact(&mut end).ok()?;
        if bytes.len() as u64 != size || end != *b"\n" {
            return None;
        }
        visit(Some(String::from_utf8_lossy(&bytes).into_owned()));
    }
    out.fill_buf().ok()?.is_empty().then_some(())
}

/// Every commit touching `path`, oldest first.
pub fn commits_touching_oldest_first(dir: &Path, path: &str) -> Result<Vec<String>, MusterError> {
    let out = run(dir, &["log", "--reverse", "--format=%H", "--", path])?;
    if !out.status.success() {
        return Err(MusterError::Security(format!(
            "cannot read the history of {path}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Up to `limit` newest commits touching `path`.
pub fn commits_touching(dir: &Path, path: &str, limit: usize) -> Vec<String> {
    let limit = format!("-n{limit}");
    run(dir, &["log", "--format=%H", &limit, "--", path])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The commit whose `fleet.state.json` has payload hash `payload_hash`
/// (newest first among the last 100 commits touching it).
pub fn commit_with_state(dir: &Path, payload_hash: &str) -> Option<String> {
    commits_touching(dir, crate::fleet_state::STATE_FILE, 100)
        .into_iter()
        .find(|commit| {
            file_at(dir, commit, crate::fleet_state::STATE_FILE)
                .and_then(|text| serde_json::from_str::<crate::fleet_state::FleetState>(&text).ok())
                .and_then(|state| state.payload_hash().ok())
                .as_deref()
                == Some(payload_hash)
        })
}

/// Makes `paths` (index and working tree) match `commit` exactly, deleting
/// tracked files that `commit` does not have. Non-existent paths in `commit`
/// are cleanly removed from the index and working tree.
pub fn restore_paths(dir: &Path, commit: &str, paths: &[&str]) -> Result<(), MusterError> {
    let source = format!("--source={commit}");
    for path in paths {
        // If path exists in the commit, restore it. Otherwise remove it if present.
        let has_path = run(dir, &["cat-file", "-e", &format!("{commit}:{path}")])
            .is_ok_and(|o| o.status.success());
        if has_path {
            check(
                dir,
                &[
                    "restore",
                    source.as_str(),
                    "--staged",
                    "--worktree",
                    "--",
                    path,
                ],
            )?;
        } else if crate::platform::exists(&dir.join(path)) {
            let _ = check(dir, &["rm", "-rf", "--quiet", "--ignore-unmatch", path]);
        }
    }
    Ok(())
}

/// Up to `limit` newest commits in the config repository as JSON values for
/// audit history inspection. Git author and `Muster-Actor` trailers are
/// explicitly marked `verified: false` so they are never confused with
/// cryptographically verified fleet state signatures (`muster trust show`).
pub fn recent_commits(dir: &Path, limit: usize) -> Vec<serde_json::Value> {
    if !is_repo(dir) || !has_commits(dir) {
        return Vec::new();
    }
    let limit_arg = format!("-n{limit}");
    let format_arg =
        "--format=%H%x1f%cI%x1f%an <%ae>%x1f%s%x1f%(trailers:key=Muster-Actor,valueonly,separator=; )%x1e";
    let Ok(out) = run(dir, &["log", "--no-show-signature", &limit_arg, format_arg]) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .split('\x1e')
        .filter_map(|record| {
            let record = record.trim();
            if record.is_empty() {
                return None;
            }
            let mut parts = record.splitn(5, '\x1f');
            let hash = parts.next()?.trim();
            if hash.is_empty() {
                return None;
            }
            let timestamp = parts.next().unwrap_or("").trim();
            let git_author = parts.next().unwrap_or("").trim();
            let subject = parts.next().unwrap_or("").trim();
            let claimed_actor = parts
                .next()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let short_hash: String = hash.chars().take(7).collect();
            Some(serde_json::json!({
                "commit": hash,
                "short_commit": short_hash,
                "hash": hash,
                "short_hash": short_hash,
                "committed_at": timestamp,
                "timestamp": timestamp,
                "subject": subject,
                "git_author": git_author,
                "muster_actor": claimed_actor,
                "claimed_actor": claimed_actor,
                "verified": false,
            }))
        })
        .collect()
}

#[cfg(test)]
mod ssh_command_tests {
    use super::empty_ssh_command_override;
    use std::collections::HashMap;

    fn with(pairs: &[(&str, &str)]) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        empty_ssh_command_override(|k| map.get(k).cloned())
    }

    #[test]
    fn empty_ssh_command_from_agent_shell_falls_back_to_ssh() {
        let gemini = [
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "credential.helper"),
            ("GIT_CONFIG_VALUE_0", ""),
            ("GIT_CONFIG_KEY_1", "core.sshCommand"),
            ("GIT_CONFIG_VALUE_1", ""),
        ];
        assert_eq!(with(&gemini).as_deref(), Some("ssh"));
        let mut with_program = gemini.to_vec();
        with_program.push(("GIT_SSH", "/opt/my ssh"));
        assert_eq!(with(&with_program).as_deref(), Some("'/opt/my ssh'"));
        let mut overridden = gemini.to_vec();
        overridden.push(("GIT_CONFIG_PARAMETERS", "'core.sshCommand'='ssh -i k'"));
        assert_eq!(with(&overridden), None);
        let mut alias = gemini.to_vec();
        alias.push((
            "GIT_CONFIG_PARAMETERS",
            "'alias.sshcmd'='config core.sshCommand'",
        ));
        assert_eq!(with(&alias).as_deref(), Some("ssh"));
        let mut old_style = gemini.to_vec();
        old_style.push((
            "GIT_CONFIG_PARAMETERS",
            "'color.ui=auto' 'core.sshcommand=ssh -v'",
        ));
        assert_eq!(with(&old_style), None);
    }

    #[test]
    fn explicit_ssh_settings_are_left_alone() {
        assert_eq!(with(&[]), None);
        assert_eq!(
            with(&[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "core.sshCommand"),
                ("GIT_CONFIG_VALUE_0", "ssh -i key"),
            ]),
            None
        );
        assert_eq!(
            with(&[
                ("GIT_SSH_COMMAND", "ssh -p 2222"),
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "core.sshCommand"),
                ("GIT_CONFIG_VALUE_0", ""),
            ]),
            None
        );
    }
}

#[cfg(all(test, feature = "native"))]
mod fast_git_tests {
    use super::*;

    fn build_index_v2(entries: &[(&str, u16)]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"DIRC");
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(name, stage) in entries {
            let start = buf.len();
            // 10 x u32 metadata + 20-byte sha1 = 60 bytes before flags.
            buf.extend_from_slice(&[0u8; 60]);
            let flags: u16 = ((stage & 0x3) << 12) | (name.len().min(0x0fff) as u16);
            buf.extend_from_slice(&flags.to_be_bytes());
            buf.extend_from_slice(name.as_bytes());
            buf.push(0);
            while (buf.len() - start) % 8 != 0 {
                buf.push(0);
            }
        }
        buf
    }

    #[test]
    fn fast_index_parser_detects_clean_vs_conflicted_and_falls_back_on_v4() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("index");
        std::fs::write(&idx, build_index_v2(&[("a.txt", 0), ("sub/b.toml", 0)])).unwrap();
        assert_eq!(fast_index_has_unmerged(dir.path()), Some(false));

        std::fs::write(&idx, build_index_v2(&[("a.txt", 0), ("muster.toml", 2)])).unwrap();
        assert_eq!(fast_index_has_unmerged(dir.path()), Some(true));

        let mut raw = build_index_v2(&[("a.txt", 0)]);
        raw[7] = 4;
        std::fs::write(&idx, raw).unwrap();
        assert_eq!(fast_index_has_unmerged(dir.path()), None);
    }

    #[test]
    fn fast_remote_origin_checks_config_and_falls_back_on_include() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let cfg = git_dir.join("config");
        std::fs::write(&cfg, "[core]\n\tbare = false\n").unwrap();
        assert_eq!(fast_has_remote_origin(dir.path()), Some(false));

        std::fs::write(
            &cfg,
            "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@example.com:a/b.git\n",
        )
        .unwrap();
        assert_eq!(fast_has_remote_origin(dir.path()), Some(true));

        std::fs::write(&cfg, "[include]\n\tpath = extra.cfg\n").unwrap();
        assert_eq!(fast_has_remote_origin(dir.path()), None);
    }
}

#[cfg(all(test, feature = "native"))]
mod batch_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = run(dir, args).unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit_all(dir: &Path) -> String {
        git(dir, &["add", "-A"]);
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(dir, &[&id[..], &["commit", "-qm", "c"]].concat());
        git(dir, &["rev-parse", "HEAD"])
    }

    fn batch(dir: &Path, commits: &[&str], path: &str) -> Option<Vec<Option<String>>> {
        let mut files = Vec::new();
        each_file_at(dir, commits, path, &mut |file| files.push(file))?;
        Some(files)
    }

    /// Every kind of path gives what `git show` gives, or no answer at all.
    #[test]
    fn a_batch_reads_what_git_show_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join("plain"), "one\n\ntwo missing\n").unwrap();
        std::fs::write(dir.join("empty"), "").unwrap();
        std::fs::write(dir.join("no-newline"), "x").unwrap();
        std::fs::write(dir.join("binary"), [0, 255, 10, 13, 0]).unwrap();
        std::fs::write(dir.join("big"), "0123456789abcde\n".repeat(200_000)).unwrap();
        std::fs::write(dir.join("ñ:\"é"), "odd name").unwrap();
        std::os::unix::fs::symlink("plain", dir.join("link")).unwrap();
        let commit = commit_all(dir);
        let absent = "0".repeat(40);
        // More requests than a pipe holds, against replies that do not fit.
        let commits = [commit.as_str(), &absent, &commit].repeat(3);
        for path in [
            "plain",
            "empty",
            "no-newline",
            "binary",
            "big",
            "ñ:\"é",
            "link",
            "gone",
        ] {
            let shown: Vec<_> = commits.iter().map(|c| file_at(dir, c, path)).collect();
            assert_eq!(batch(dir, &commits, path), Some(shown), "{path}");
        }
        let many = vec![commit.as_str(); 5_000];
        assert_eq!(batch(dir, &many, "plain").unwrap().len(), many.len());
        assert_eq!(batch(dir, &[], "plain"), Some(vec![]));

        std::fs::create_dir(dir.join("folder")).unwrap();
        for name in [
            "folder/file",
            "plain ",
            "plain x",
            "plain\tx",
            "a\nb",
            "cr\r",
        ] {
            std::fs::write(dir.join(name), "odd").unwrap();
        }
        let commit = commit_all(dir);
        for path in ["folder", "plain ", "plain x", "plain\tx", "a\nb", "cr\r"] {
            assert_eq!(batch(dir, &[&commit], path), None, "{path:?}");
        }
    }

    /// Only whole files and git's own `missing` line count, and all of them.
    #[test]
    fn replies_cut_at_any_byte_are_refused() {
        let read = |bytes: &[u8]| {
            let mut files = Vec::new();
            read_batch(&mut &bytes[..], &["c", "d"], "p", &mut |f| files.push(f)).map(|()| files)
        };
        let whole = b"0123 blob 5 c\nab\ncd\nd:p missing\n";
        assert_eq!(read(whole), Some(vec![Some("ab\ncd".into()), None]));
        for cut in 0..whole.len() {
            assert_eq!(read(&whole[..cut]), None, "cut at {cut}");
        }
        for first in [
            "d:p missing\n",
            "c:p ambiguous\n",
            "0123 submodule\n",
            "0123 tree 0 c\n\n",
            "0123 blob -1 c\n\n",
            "0123 blob 18446744073709551615 c\nab\n",
            "0123 blob 1 c\nabc\n",
            // The file of another commit, or of nobody knows which.
            "0123 blob 1 d\na\n",
            "0123 blob 1 \na\n",
            "0123 blob 1\na\n",
            "0123 blob 1 c c\na\n",
            "c:p missing\nc:p missing\n",
        ] {
            assert_eq!(read(format!("{first}d:p missing\n").as_bytes()), None);
        }
    }
}
