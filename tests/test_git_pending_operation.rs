//! `muster sync` must leave alone a merge, rebase or cherry-pick that the
//! user has not finished in the config repo, and an index with conflicts.
//! Before this guard, `sync --push` ran `git add -A` (marking the conflict as
//! resolved), committed the conflict markers, pushed them and installed them;
//! plain `sync` also concluded the merge. Every case here builds a new
//! conflict with the real binary and real Git against a local bare remote,
//! then checks that the repo, the remote and the applied files stay
//! byte-for-byte identical.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use support::MusterEnv;

const MANIFEST: &str = "version = 1\n\n[agents]\nenabled = [\"claude\"]\n\n[agents.instructions]\nsource = \"AGENTS.md\"\n";

/// One simulated machine: temp HOME, config repo, local bare remote.
struct Fixture {
    env: MusterEnv,
    /// Where the config repo's history is built (the config dir itself, or
    /// the primary checkout when the config dir is a linked worktree).
    primary: PathBuf,
    remote: Option<PathBuf>,
}

impl Fixture {
    fn config(&self) -> PathBuf {
        self.env.config_dir()
    }

    /// `git` in `dir` with the fixture's isolated HOME and no system config.
    fn git_output(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("HOME", self.env.path())
            .env("XDG_CONFIG_HOME", self.env.path().join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .expect("run git")
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git_output(dir, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `git` expected to fail (a command that stops on a conflict).
    fn git_conflict(&self, dir: &Path, args: &[&str]) {
        let out = self.git_output(dir, args);
        assert!(
            !out.status.success(),
            "git {args:?} was expected to stop on a conflict"
        );
    }

    fn identity(&self, dir: &Path) {
        self.git(dir, &["config", "user.name", "Muster Test"]);
        self.git(dir, &["config", "user.email", "test@muster.invalid"]);
    }

    fn write(&self, dir: &Path, content: &str) {
        std::fs::write(dir.join("AGENTS.md"), content).unwrap();
    }

    /// Step 1 of the scenario: `base` committed and pushed on main, a
    /// `lateral` branch that says `side`, main that says `main`. With
    /// `linked_worktree`, the config dir is a `git worktree add` of a repo
    /// kept elsewhere.
    fn new(with_remote: bool, linked_worktree: bool) -> Self {
        let env = MusterEnv::new();
        let primary = if linked_worktree {
            env.path().join("primary")
        } else {
            env.config_dir()
        };
        let remote = with_remote.then(|| env.path().join("remote.git"));
        let fixture = Fixture {
            env,
            primary,
            remote,
        };
        let primary = fixture.primary.clone();
        std::fs::create_dir_all(&primary).unwrap();
        fixture.git(&primary, &["init", "--quiet", "--initial-branch=main"]);
        fixture.identity(&primary);
        std::fs::write(primary.join("muster.toml"), MANIFEST).unwrap();
        fixture.write(&primary, "base\n");
        fixture.git(&primary, &["add", "-A"]);
        fixture.git(&primary, &["commit", "--quiet", "-m", "base"]);
        if let Some(remote) = &fixture.remote {
            let remote_text = remote.to_str().unwrap();
            fixture.git(
                &fixture.env.path(),
                &[
                    "init",
                    "--quiet",
                    "--bare",
                    "--initial-branch=main",
                    remote_text,
                ],
            );
            fixture.git(&primary, &["remote", "add", "origin", remote_text]);
            fixture.git(&primary, &["push", "--quiet", "-u", "origin", "main"]);
        }
        let config = fixture.config();
        if linked_worktree {
            // main moves to the linked worktree; the primary parks elsewhere.
            fixture.git(&primary, &["switch", "--quiet", "-c", "parking"]);
            fixture.git(
                &primary,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    config.to_str().unwrap(),
                    "main",
                ],
            );
        }
        // A first, clean sync installs `base` so later checks compare a real
        // applied file.
        let first = fixture.env.run(&["sync", "--yes"]).output().unwrap();
        assert!(
            first.status.success(),
            "initial sync failed: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert!(fixture.applied_instructions().contains("base"));
        fixture.git(&config, &["switch", "--quiet", "-c", "lateral"]);
        fixture.write(&config, "side\n");
        fixture.git(&config, &["commit", "--quiet", "-am", "side"]);
        fixture.git(&config, &["switch", "--quiet", "main"]);
        fixture.write(&config, "main\n");
        fixture.git(&config, &["commit", "--quiet", "-am", "main"]);
        fixture
    }

    fn applied_instructions(&self) -> String {
        std::fs::read_to_string(self.env.path().join(".claude/AGENTS.md")).unwrap_or_default()
    }

    /// Everything the checks compare before and after a refused sync.
    fn snapshot(&self) -> Snapshot {
        let config = self.config();
        let heads = ["HEAD", "MERGE_HEAD", "REBASE_HEAD", "CHERRY_PICK_HEAD"]
            .iter()
            .map(|name| {
                let out = self.git_output(&config, &["rev-parse", "--verify", "--quiet", name]);
                format!("{name}={}", String::from_utf8_lossy(&out.stdout).trim())
            })
            .collect();
        let remote_main = self.remote.as_ref().map(|remote| {
            self.git(remote, &["rev-parse", "refs/heads/main"])
                .trim()
                .to_owned()
        });
        Snapshot {
            heads,
            stage: self.git(&config, &["ls-files", "--stage"]),
            file: std::fs::read(config.join("AGENTS.md")).unwrap(),
            remote_main,
            applied: tree(&self.env.path().join(".claude")),
        }
    }

    /// Runs `sync <flags>` and asserts it refused, named `operation` and
    /// changed nothing.
    fn assert_refused(&self, flags: &[&str], operation: &str) {
        let before = self.snapshot();
        let mut args = vec!["--format", "json", "sync", "--yes"];
        args.extend_from_slice(flags);
        let (out, envelope) = self.env.run_json(&args);
        assert!(
            !out.status.success(),
            "sync {flags:?} must fail while {operation} is pending: {}",
            envelope.raw
        );
        let message = envelope.diagnostics().to_string();
        assert!(
            message.contains(operation),
            "sync {flags:?} must name {operation}: {message}"
        );
        assert!(
            message.contains("muster left it untouched"),
            "sync {flags:?}: {message}"
        );
        assert_eq!(
            before,
            self.snapshot(),
            "sync {flags:?} changed the repo, the remote or the applied files"
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    heads: Vec<String>,
    stage: String,
    file: Vec<u8>,
    remote_main: Option<String>,
    applied: BTreeMap<PathBuf, Vec<u8>>,
}

/// Every regular file under `root` with its bytes.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                files.insert(path, bytes);
            }
        }
    }
    files
}

const SYNC_MODES: [&[&str]; 3] = [&[], &["--push"], &["--pull"]];

fn fresh_merge_conflict(with_remote: bool, linked_worktree: bool) -> Fixture {
    let fixture = Fixture::new(with_remote, linked_worktree);
    let config = fixture.config();
    fixture.git_conflict(&config, &["merge", "lateral"]);
    let status = fixture.git(&config, &["status", "--porcelain"]);
    assert!(status.contains("UU AGENTS.md"), "precondition: {status}");
    fixture
}

#[test]
fn sync_refuses_an_unresolved_merge_in_every_mode() {
    for flags in SYNC_MODES {
        let fixture = fresh_merge_conflict(true, false);
        fixture.assert_refused(flags, "a merge");
        let message = {
            let (_, envelope) = fixture.env.run_json(&["--format", "json", "sync", "--yes"]);
            envelope.diagnostics().to_string()
        };
        assert!(message.contains("AGENTS.md"), "names the file: {message}");
    }
}

#[test]
fn sync_refuses_a_merge_whose_resolution_is_staged() {
    for flags in SYNC_MODES {
        let fixture = fresh_merge_conflict(true, false);
        let config = fixture.config();
        fixture.write(&config, "resolved\n");
        fixture.git(&config, &["add", "AGENTS.md"]);
        assert!(
            fixture.git(&config, &["ls-files", "--unmerged"]).is_empty(),
            "precondition: the index has no conflicts left"
        );
        fixture.assert_refused(flags, "a merge");
    }
}

#[test]
fn sync_refuses_a_stopped_rebase() {
    for flags in SYNC_MODES {
        let fixture = Fixture::new(true, false);
        let config = fixture.config();
        fixture.git_conflict(&config, &["rebase", "lateral"]);
        fixture.assert_refused(flags, "a rebase");
    }
}

#[test]
fn sync_refuses_a_stopped_apply_backend_rebase() {
    let fixture = Fixture::new(true, false);
    let config = fixture.config();
    fixture.git_conflict(&config, &["rebase", "--apply", "lateral"]);
    fixture.assert_refused(&["--push"], "a rebase");
}

#[test]
fn sync_refuses_a_stopped_cherry_pick() {
    for flags in SYNC_MODES {
        let fixture = Fixture::new(true, false);
        let config = fixture.config();
        fixture.git_conflict(&config, &["cherry-pick", "lateral"]);
        fixture.assert_refused(flags, "a cherry-pick");
    }
}

#[test]
fn sync_refuses_a_merge_in_a_linked_worktree() {
    for flags in SYNC_MODES {
        let fixture = fresh_merge_conflict(true, true);
        assert!(
            fixture.config().join(".git").is_file(),
            "precondition: the config dir is a linked worktree"
        );
        fixture.assert_refused(flags, "a merge");
    }
}

/// Without a remote, plain `sync` would still apply the conflicted
/// AGENTS.md to the agents.
#[test]
fn sync_without_a_remote_does_not_apply_a_conflicted_file() {
    for flags in SYNC_MODES {
        let fixture = fresh_merge_conflict(false, false);
        fixture.assert_refused(flags, "a merge");
        assert!(fixture.applied_instructions().contains("base"));
        assert!(!fixture.applied_instructions().contains("<<<<<<<"));
    }
}

/// Once the user finishes the merge the usual way, the next sync publishes
/// and installs the chosen resolution.
#[test]
fn sync_push_publishes_the_resolution_after_the_merge_is_committed() {
    let fixture = fresh_merge_conflict(true, false);
    let config = fixture.config();
    fixture.assert_refused(&["--push"], "a merge");
    fixture.write(&config, "resolved by the user\n");
    fixture.git(&config, &["add", "AGENTS.md"]);
    fixture.git(&config, &["commit", "--quiet", "--no-edit"]);
    let out = fixture
        .env
        .run(&["sync", "--yes", "--push"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sync --push after the merge: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let remote = fixture.remote.as_ref().unwrap();
    assert_eq!(
        fixture.git(remote, &["show", "main:AGENTS.md"]),
        "resolved by the user\n"
    );
    assert_eq!(
        fixture.git(remote, &["rev-parse", "main"]),
        fixture.git(&config, &["rev-parse", "HEAD"])
    );
    let applied = fixture.applied_instructions();
    assert!(applied.contains("resolved by the user"), "{applied}");
    assert!(!applied.contains("<<<<<<<"), "{applied}");
}

/// The guard leaves the automatic commit of ordinary edits in place.
#[test]
fn sync_push_still_commits_ordinary_uncommitted_edits() {
    let fixture = Fixture::new(true, false);
    let config = fixture.config();
    fixture.write(&config, "edited without a commit\n");
    let (out, envelope) = fixture
        .env
        .run_json(&["--format", "json", "sync", "--yes", "--push"]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["transport"]["committed"], true);
    let remote = fixture.remote.as_ref().unwrap();
    assert_eq!(
        fixture.git(remote, &["show", "main:AGENTS.md"]),
        "edited without a commit\n"
    );
    assert!(fixture.git(&config, &["status", "--porcelain"]).is_empty());
    assert!(fixture
        .applied_instructions()
        .contains("edited without a commit"));
}
