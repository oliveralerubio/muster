//! The doctor fault catalog: failures provoked on purpose on a healthy
//! machine, each followed by `muster doctor --fix --yes`.
//!
//! For every fault the test checks that plain `muster doctor` reports it with
//! a cause and an exact fix command, then that `--fix` repairs it (no symptom
//! left, no error diagnostic, and the data it guards still works). Each fault
//! declares whether doctor is expected to repair it on its own; the test fails
//! when that changes in either direction, and when fewer than 90 % of the
//! catalog repairs itself. `docs/reference/doctor-faults.md` lists the
//! catalog and its result.

use crate::support;

use assert_cmd::Command;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{Envelope, MusterEnv};

const CLAUDE_VERSION: &str = "echo '2.1.0 (Claude Code)'";
const SECRET: &str = "hunter2";

/// A sandboxed machine (and, for fleet faults, a second one).
struct Lab {
    env: MusterEnv,
    /// `--config` for commands, when the machine under test uses another
    /// machine's config repo (bob in a fleet with alice).
    config: Option<PathBuf>,
    /// The other machine of a two-machine fleet.
    peer: Option<MusterEnv>,
}

impl Lab {
    fn config_dir(&self) -> PathBuf {
        self.config.clone().unwrap_or_else(|| self.env.config_dir())
    }

    fn state_dir(&self) -> PathBuf {
        self.env.path().join(".local/state/muster")
    }

    fn home(&self) -> PathBuf {
        self.env.path()
    }

    fn muster(&self, args: &[&str]) -> Command {
        let mut full: Vec<&str> = Vec::new();
        let config = self.config.as_ref().map(|c| c.to_str().unwrap().to_owned());
        if let Some(config) = &config {
            full.extend(["--config", config.as_str()]);
        }
        full.extend_from_slice(args);
        self.env.run_isolated(&full)
    }

    fn doctor(&self, fix: bool) -> Envelope {
        let mut args = vec!["--format", "json", "--yes", "doctor"];
        if fix {
            args.push("--fix");
        }
        support::json(self.muster(&args)).1
    }

    fn git(&self, args: &[&str]) -> std::process::Output {
        git_in(&self.config_dir(), args)
    }

    fn secret_readable(&self) -> bool {
        let out = self
            .muster(&[
                "--format",
                "json",
                "--yes",
                "secret",
                "get",
                "native://db/password",
                "--agent",
                "claude",
                "--reveal",
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(SECRET)
    }
}

fn git_in(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
        .args(args)
        .output()
        .expect("run git")
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git_in(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn append(path: &Path, text: &str) {
    let mut current = std::fs::read_to_string(path).unwrap();
    current.push_str(text);
    std::fs::write(path, current).unwrap();
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn executable(path: &Path, script: &str) {
    write(path, &format!("#!/bin/sh\n{script}\n"));
    chmod(path, 0o755);
}

fn sha256(path: &Path) -> String {
    let out = std::process::Command::new("sha256sum")
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

fn success(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A healthy, synced machine: claude enabled and pinned in muster.lock (to a
/// local artifact), instructions in the config repo, the built-in skill, an MCP
/// server whose token is a vault secret resolved into claude's config file,
/// and a bare remote everything is pushed to.
fn machine() -> Lab {
    let env = MusterEnv::new();
    env.link_system_exe("git");
    env.fake_exe("claude", CLAUDE_VERSION);
    success(&mut env.run_isolated(&["--format", "json", "--yes", "init"]));
    let lab = Lab {
        env,
        config: None,
        peer: None,
    };
    let config = lab.config_dir();
    success(
        lab.muster(&["--yes", "secret", "add", "db/password", "--value-stdin"])
            .write_stdin(SECRET),
    );
    append(
        &config.join("muster.toml"),
        "\n[agents]\nenabled = [\"claude\"]\n\n[mcp.github]\ncommand = \"npx\"\n\
         args = [\"-y\", \"@modelcontextprotocol/server-github\"]\n\
         env = { GITHUB_TOKEN = \"native://db/password\" }\n",
    );
    success(&mut lab.muster(&[
        "--yes",
        "secret",
        "allow",
        "native://db/password",
        "--entry",
        "claude",
    ]));
    append(
        &config.join("muster.toml"),
        "\n[agents.instructions]\nsource = \"AGENTS.md\"\n",
    );
    write(&config.join("AGENTS.md"), "# Instructions\n\nBe concise.\n");
    let artifact = lab.home().join("artifacts/claude");
    executable(&artifact, CLAUDE_VERSION);
    write(
        &config.join("muster.lock"),
        &format!(
            "[agents.claude]\nversion = \"2.1.0\"\nurl = \"file://{}\"\nsha256 = \"{}\"\n",
            artifact.display(),
            sha256(&artifact)
        ),
    );
    let remote = lab.home().join("remote.git");
    git_ok(
        lab.home().as_path(),
        &["init", "--quiet", "--bare", remote.to_str().unwrap()],
    );
    success(&mut lab.muster(&["--yes", "sync", "--remote", remote.to_str().unwrap()]));
    let baseline = lab.doctor(false);
    let noisy: Vec<&Value> = problems(&baseline);
    assert!(
        noisy.is_empty(),
        "baseline must be healthy: {}",
        baseline.raw
    );
    lab
}

/// Alice (admin) and bob, an approved machine sharing alice's config repo,
/// with a secret group both can read. The lab examines alice.
fn fleet() -> (Lab, MusterEnv) {
    let alice = MusterEnv::new();
    let bob = MusterEnv::new();
    for env in [&alice, &bob] {
        env.link_system_exe("git");
    }
    let (_, init) = alice.run_json(&["--format", "json", "init", "--yes", "--machine", "alice"]);
    let key = init.raw["result"]["recovery_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let config = alice.config_dir();
    success(&mut bob.run_isolated(&[
        "--format",
        "json",
        "--config",
        config.to_str().unwrap(),
        "enroll",
        "--name",
        "bob",
    ]));
    success(
        alice
            .run_isolated(&[
                "--format",
                "json",
                "approve",
                "bob",
                "--recovery-key-stdin",
                "--yes",
            ])
            .write_stdin(key),
    );
    success(
        alice
            .run_isolated(&["--format", "json", "secret", "add", "g1/s", "--value-stdin"])
            .write_stdin(SECRET),
    );
    let lab = Lab {
        env: alice,
        config: None,
        peer: None,
    };
    (lab, bob)
}

fn alice_revoked_bob() -> Lab {
    let (mut lab, bob) = fleet();
    success(&mut lab.muster(&["--format", "json", "revoke", "bob", "--yes"]));
    lab.peer = Some(bob);
    lab
}

/// Error and warning diagnostics.
fn problems(envelope: &Envelope) -> Vec<&Value> {
    envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == "error" || d["severity"] == "warning")
        .collect()
}

fn codes(envelope: &Envelope) -> Vec<String> {
    envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_owned())
        .collect()
}

struct Fault {
    name: &'static str,
    area: &'static str,
    /// Codes that show the fault (any of them).
    symptoms: &'static [&'static str],
    /// Whether `muster doctor --fix` is expected to repair it on its own.
    auto: bool,
    setup: fn() -> Lab,
    induce: fn(&Lab),
    /// Extra proof the repair kept what the fault endangered.
    verify: fn(&Lab) -> bool,
}

fn always(_: &Lab) -> bool {
    true
}

fn secret_ok(lab: &Lab) -> bool {
    lab.secret_readable()
}

fn claude_config(lab: &Lab) -> PathBuf {
    lab.home().join(".claude.json")
}

fn conflict(lab: &Lab, operation: &str) {
    // A side branch and main both change README.md.
    let config = lab.config_dir();
    write(&config.join("README.md"), "base\n");
    git_ok(&config, &["add", "-A"]);
    git_ok(&config, &["commit", "--quiet", "-m", "readme"]);
    git_ok(&config, &["checkout", "--quiet", "-b", "side"]);
    write(&config.join("README.md"), "side\n");
    git_ok(&config, &["commit", "--quiet", "-am", "side"]);
    git_ok(&config, &["checkout", "--quiet", "main"]);
    write(&config.join("README.md"), "main\n");
    git_ok(&config, &["commit", "--quiet", "-am", "main"]);
    let out = match operation {
        "merge" => lab.git(&["merge", "side"]),
        "rebase" => lab.git(&["rebase", "side"]),
        "cherry-pick" => lab.git(&["cherry-pick", "side"]),
        _ => unreachable!(),
    };
    assert!(
        !out.status.success(),
        "{operation} must stop on the conflict"
    );
}

/// Whether a doctor backup holds `rel` with `text` in it.
fn backed_up(lab: &Lab, rel: &str, text: &str) -> bool {
    std::fs::read_dir(lab.state_dir().join("doctor-backups"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|run| {
            std::fs::read_to_string(run.path().join(rel)).is_ok_and(|body| body.contains(text))
        })
}

fn other_clone_commits(lab: &Lab) {
    let clone = lab.home().join("other-clone");
    let remote = lab.home().join("remote.git");
    git_ok(
        lab.home().as_path(),
        &[
            "clone",
            "--quiet",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    write(&clone.join("NOTES.md"), "from another machine\n");
    git_ok(&clone, &["add", "-A"]);
    git_ok(&clone, &["commit", "--quiet", "-m", "notes"]);
    git_ok(&clone, &["push", "--quiet", "origin", "HEAD:main"]);
    git_ok(&lab.config_dir(), &["fetch", "--quiet", "origin"]);
}

fn local_commit(lab: &Lab) {
    let config = lab.config_dir();
    write(&config.join("LOCAL.md"), "local note\n");
    git_ok(&config, &["add", "-A"]);
    git_ok(&config, &["commit", "--quiet", "-m", "local"]);
}

fn faults() -> Vec<Fault> {
    let f = |name, area, symptoms, auto, setup, induce, verify| Fault {
        name,
        area,
        symptoms,
        auto,
        setup,
        induce,
        verify,
    };
    vec![
        // -- permissions
        f(
            "identity readable by other users",
            "permissions",
            &["insecure_permissions"],
            true,
            machine,
            |l| chmod(&l.state_dir().join("identity.txt"), 0o644),
            secret_ok,
        ),
        f(
            "state directory open to other users",
            "permissions",
            &["insecure_permissions"],
            true,
            machine,
            |l| chmod(&l.state_dir(), 0o755),
            always,
        ),
        f(
            "agent config holding a resolved secret readable by others",
            "permissions",
            &["insecure_permissions"],
            true,
            machine,
            |l| chmod(&claude_config(l), 0o644),
            always,
        ),
        f(
            "secret lease file readable by others",
            "permissions",
            &["insecure_permissions"],
            true,
            machine,
            |l| {
                let file = l.state_dir().join("secret-leases.json");
                write(&file, "{\"requests\":[],\"leases\":[]}");
                chmod(&file, 0o644);
            },
            always,
        ),
        f(
            "recovery key file readable by others",
            "permissions",
            &["insecure_permissions"],
            true,
            machine,
            |l| {
                let file = l.state_dir().join("recovery.key");
                write(&file, "AGE-SECRET-KEY-1PLACEHOLDER\n");
                chmod(&file, 0o644);
            },
            always,
        ),
        // -- configuration
        f(
            "muster.toml syntax error (uncommitted edit)",
            "config",
            &["config_invalid", "fleet_state_invalid"],
            true,
            machine,
            |l| append(&l.config_dir().join("muster.toml"), "\n[[[ broken\n"),
            secret_ok,
        ),
        f(
            "muster.toml emptied",
            "config",
            &["config_invalid", "fleet_state_invalid"],
            true,
            machine,
            |l| write(&l.config_dir().join("muster.toml"), ""),
            secret_ok,
        ),
        f(
            "merge conflict markers committed into muster.toml",
            "config",
            &["config_invalid", "fleet_state_invalid"],
            true,
            machine,
            |l| {
                append(
                    &l.config_dir().join("muster.toml"),
                    "\n<<<<<<< HEAD\nx = 1\n=======\nx = 2\n>>>>>>> side\n",
                );
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "bad merge"]);
            },
            secret_ok,
        ),
        f(
            "muster.toml with an invalid value committed",
            "config",
            &["config_invalid", "fleet_state_invalid"],
            true,
            machine,
            |l| {
                let path = l.config_dir().join("muster.toml");
                let text = std::fs::read_to_string(&path).unwrap().replacen(
                    "version = 1",
                    "version = \"one\"",
                    1,
                );
                std::fs::write(&path, text).unwrap();
                git_ok(
                    &l.config_dir(),
                    &["commit", "--quiet", "-am", "bad version"],
                );
            },
            secret_ok,
        ),
        f(
            "muster.toml deleted",
            "config",
            &["config_deleted", "fleet_state_invalid"],
            true,
            machine,
            |l| std::fs::remove_file(l.config_dir().join("muster.toml")).unwrap(),
            secret_ok,
        ),
        f(
            "muster.lock corrupted",
            "config",
            &["invalid_agent_lock"],
            true,
            machine,
            |l| {
                write(
                    &l.config_dir().join("muster.lock"),
                    "[agents.claude\nversion = ",
                )
            },
            always,
        ),
        f(
            "muster.lock with a bad checksum committed",
            "config",
            &["invalid_agent_lock"],
            true,
            machine,
            |l| {
                let path = l.config_dir().join("muster.lock");
                let text = std::fs::read_to_string(&path).unwrap();
                let bad: String = text
                    .lines()
                    .map(|line| {
                        if line.starts_with("sha256") {
                            "sha256 = \"xyz\"".to_owned()
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                std::fs::write(&path, bad).unwrap();
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "bad lock"]);
            },
            always,
        ),
        // -- agents
        f(
            "pinned agent CLI not installed",
            "agents",
            &["missing_binary"],
            true,
            machine,
            |l| std::fs::remove_file(l.env.bin.join("claude")).unwrap(),
            always,
        ),
        f(
            "agent CLI older than the supported minimum",
            "agents",
            &["outdated_binary"],
            true,
            machine,
            |l| l.env.fake_exe("claude", "echo '0.9.0 (Claude Code)'"),
            always,
        ),
        f(
            "pinned agent CLI that no longer runs",
            "agents",
            &["version_unknown"],
            true,
            machine,
            |l| l.env.fake_exe("claude", "exit 1"),
            always,
        ),
        f(
            "dangling link where the pinned agent CLI was",
            "agents",
            &["missing_binary"],
            true,
            machine,
            |l| {
                std::fs::remove_file(l.env.bin.join("claude")).unwrap();
                let link = l.home().join(".local/bin/claude");
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(l.home().join("gone/claude"), link).unwrap();
            },
            always,
        ),
        f(
            "agent CLI installed outside PATH",
            "agents",
            &["missing_binary"],
            true,
            machine,
            |l| {
                std::fs::remove_file(l.env.bin.join("claude")).unwrap();
                std::fs::remove_file(l.config_dir().join("muster.lock")).unwrap();
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "unpin"]);
                executable(&l.home().join(".bun/bin/claude"), CLAUDE_VERSION);
            },
            always,
        ),
        f(
            "enabled agent never installed and not pinned",
            "agents",
            &["missing_binary"],
            true,
            machine,
            |l| {
                std::fs::remove_file(l.env.bin.join("claude")).unwrap();
                std::fs::remove_file(l.config_dir().join("muster.lock")).unwrap();
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "unpin"]);
                // npm stands in for the registry: `install -g` puts the CLI on PATH.
                let target = l.env.bin.join("claude");
                l.env.fake_exe(
                    "npm",
                    &format!(
                        "[ \"$1 $2 $3\" = 'install -g @anthropic-ai/claude-code' ] || exit 1\n\
                         printf '#!/bin/sh\\necho \"2.1.0 (Claude Code)\"\\n' > {0}\n\
                         /bin/chmod +x {0}",
                        target.display()
                    ),
                );
            },
            always,
        ),
        // -- config repo (git)
        f(
            "uncommitted changes in the config repo",
            "git",
            &["repo_dirty"],
            true,
            machine,
            |l| write(&l.config_dir().join("NOTES.md"), "draft\n"),
            always,
        ),
        f(
            "local commits not pushed",
            "git",
            &["repo_unpushed"],
            true,
            machine,
            local_commit,
            always,
        ),
        f(
            "remote commits not pulled",
            "git",
            &["repo_unpulled"],
            true,
            machine,
            other_clone_commits,
            always,
        ),
        f(
            "local and remote history diverged",
            "git",
            &["repo_unpushed", "repo_unpulled"],
            true,
            machine,
            |l| {
                other_clone_commits(l);
                local_commit(l);
            },
            always,
        ),
        f(
            "branch lost its upstream",
            "git",
            &["repo_unpushed"],
            true,
            machine,
            |l| git_ok(&l.config_dir(), &["branch", "--quiet", "--unset-upstream"]),
            always,
        ),
        f(
            "merge stopped on a conflict",
            "git",
            &["git_operation_pending"],
            true,
            machine,
            |l| conflict(l, "merge"),
            secret_ok,
        ),
        f(
            "merge stopped with one conflict resolved and staged",
            "git",
            &["git_operation_pending"],
            true,
            machine,
            |l| {
                let config = l.config_dir();
                for (name, text) in [("README.md", "base\n"), ("NOTES.md", "base\n")] {
                    write(&config.join(name), text);
                }
                git_ok(&config, &["add", "-A"]);
                git_ok(&config, &["commit", "--quiet", "-m", "base"]);
                git_ok(&config, &["checkout", "--quiet", "-b", "side"]);
                write(&config.join("README.md"), "side\n");
                write(&config.join("NOTES.md"), "side\n");
                git_ok(&config, &["commit", "--quiet", "-am", "side"]);
                git_ok(&config, &["checkout", "--quiet", "main"]);
                write(&config.join("README.md"), "main\n");
                write(&config.join("NOTES.md"), "main\n");
                git_ok(&config, &["commit", "--quiet", "-am", "main"]);
                assert!(!l.git(&["merge", "side"]).status.success());
                write(&config.join("README.md"), "resolved by hand\n");
                git_ok(&config, &["add", "README.md"]);
            },
            // The staged resolution is in the doctor backups.
            |l| backed_up(l, "config/README.md", "resolved by hand"),
        ),
        f(
            "merge stopped on a conflict in muster.toml",
            "config",
            &[
                "fleet_state_invalid",
                "git_operation_pending",
                "invalid_config",
            ],
            true,
            machine,
            |l| {
                let config = l.config_dir();
                let path = config.join("muster.toml");
                let base = std::fs::read_to_string(&path).unwrap();
                git_ok(&config, &["checkout", "--quiet", "-b", "side"]);
                write(&path, &format!("{base}\n# side\n"));
                git_ok(&config, &["commit", "--quiet", "-am", "side"]);
                git_ok(&config, &["checkout", "--quiet", "main"]);
                write(&path, &format!("{base}\n# main\n"));
                git_ok(&config, &["commit", "--quiet", "-am", "main"]);
                assert!(!l.git(&["merge", "side"]).status.success());
                let conflicted = std::fs::read_to_string(&path).unwrap();
                write(&path, &format!("{conflicted}# unsaved edit\n"));
            },
            // The conflicted copy, with the edit, is in the doctor backups.
            |l| secret_ok(l) && backed_up(l, "config/muster.toml", "# unsaved edit"),
        ),
        f(
            "rebase stopped on a conflict",
            "git",
            &["git_operation_pending"],
            true,
            machine,
            |l| conflict(l, "rebase"),
            secret_ok,
        ),
        f(
            "cherry-pick stopped on a conflict",
            "git",
            &["git_operation_pending"],
            true,
            machine,
            |l| conflict(l, "cherry-pick"),
            secret_ok,
        ),
        f(
            "stash pop left conflicted files",
            "git",
            &["git_operation_pending"],
            true,
            machine,
            |l| {
                let config = l.config_dir();
                write(&config.join("README.md"), "base\n");
                git_ok(&config, &["add", "-A"]);
                git_ok(&config, &["commit", "--quiet", "-m", "readme"]);
                write(&config.join("README.md"), "stashed\n");
                git_ok(&config, &["stash", "--quiet"]);
                write(&config.join("README.md"), "committed\n");
                git_ok(&config, &["commit", "--quiet", "-am", "change"]);
                assert!(!l.git(&["stash", "pop"]).status.success());
            },
            secret_ok,
        ),
        f(
            "stale index.lock from a killed git",
            "git",
            &["git_index_locked"],
            true,
            machine,
            |l| {
                let lock = l.config_dir().join(".git/index.lock");
                write(&lock, "");
                let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
                std::fs::File::options()
                    .write(true)
                    .open(&lock)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            },
            always,
        ),
        f(
            "detached HEAD",
            "git",
            &["repo_detached"],
            true,
            machine,
            |l| {
                git_ok(
                    &l.config_dir(),
                    &["checkout", "--quiet", "--detach", "HEAD"],
                )
            },
            always,
        ),
        f(
            ".git folder deleted",
            "git",
            &["repo_invalid"],
            true,
            machine,
            |l| std::fs::remove_dir_all(l.config_dir().join(".git")).unwrap(),
            secret_ok,
        ),
        f(
            ".git folder damaged",
            "git",
            &["repo_invalid"],
            true,
            machine,
            |l| write(&l.config_dir().join(".git/HEAD"), "garbage\n"),
            secret_ok,
        ),
        // -- vault
        f(
            "vault ciphertext overwritten (uncommitted)",
            "vault",
            &["vault_corrupt", "fleet_state_invalid"],
            true,
            machine,
            |l| write(&l.config_dir().join("vault/db.age"), "not an age file"),
            secret_ok,
        ),
        f(
            "vault ciphertext deleted",
            "vault",
            &["vault_corrupt", "fleet_state_invalid"],
            true,
            machine,
            |l| std::fs::remove_file(l.config_dir().join("vault/db.age")).unwrap(),
            secret_ok,
        ),
        f(
            "vault metadata deleted",
            "vault",
            &["vault_corrupt", "fleet_state_invalid"],
            true,
            machine,
            |l| std::fs::remove_file(l.config_dir().join("vault/db.meta.json")).unwrap(),
            secret_ok,
        ),
        f(
            "vault metadata corrupted",
            "vault",
            &["vault_corrupt", "fleet_state_invalid"],
            true,
            machine,
            |l| write(&l.config_dir().join("vault/db.meta.json"), "{ not json"),
            secret_ok,
        ),
        f(
            "truncated vault file committed",
            "vault",
            &["vault_corrupt", "fleet_state_invalid"],
            true,
            machine,
            |l| {
                let path = l.config_dir().join("vault/db.age");
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, &text[..text.len() / 2]).unwrap();
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "truncated"]);
            },
            secret_ok,
        ),
        f(
            "stray half-written vault group",
            "vault",
            &["vault_corrupt", "fleet_state_invalid"],
            true,
            machine,
            |l| {
                write(
                    &l.config_dir().join("vault/tmp.age"),
                    "-----BEGIN AGE ENCRYPTED FILE",
                )
            },
            secret_ok,
        ),
        f(
            "revoked machine's key back in a vault group (old copy restored)",
            "vault",
            &["vault_revoked_reader", "fleet_state_invalid"],
            true,
            alice_revoked_bob,
            |l| {
                let config = l.config_dir();
                let commits = String::from_utf8(
                    git_in(&config, &["log", "--format=%H", "--", "vault/g1.age"]).stdout,
                )
                .unwrap();
                let before_revoke = commits.lines().nth(1).unwrap().to_owned();
                git_ok(
                    &config,
                    &[
                        "checkout",
                        &before_revoke,
                        "--",
                        "vault/g1.age",
                        "vault/g1.meta.json",
                    ],
                );
                git_ok(
                    &config,
                    &["commit", "--quiet", "-am", "restore old vault copy"],
                );
            },
            always,
        ),
        f(
            "revocation interrupted half-way",
            "vault",
            &["revocation_recovered", "revocation_recovery_waiting"],
            true,
            || fleet().0,
            |l| {
                let out = l
                    .muster(&["--format", "json", "revoke", "bob", "--yes"])
                    .env("MUSTER_TEST_REVOCATION_FAIL_AFTER", "1")
                    .output()
                    .unwrap();
                assert!(!out.status.success());
                assert!(l.state_dir().join("revocation-tx/journal.json").exists());
            },
            |l| !l.state_dir().join("revocation-tx").exists(),
        ),
        // -- managed agent files
        f(
            "managed key edited by hand (drift)",
            "agent files",
            &["drift"],
            true,
            machine,
            |l| {
                let path = claude_config(l);
                let text = std::fs::read_to_string(&path)
                    .unwrap()
                    .replace("server-github", "server-gitlab");
                std::fs::write(&path, text).unwrap();
            },
            always,
        ),
        f(
            "managed instructions file deleted",
            "agent files",
            &["drift", "sync_pending"],
            true,
            machine,
            |l| std::fs::remove_file(l.home().join(".claude/CLAUDE.md")).unwrap(),
            always,
        ),
        f(
            "managed skill deleted from the agent",
            "agent files",
            &["drift", "sync_pending"],
            true,
            machine,
            |l| std::fs::remove_dir_all(l.home().join(".claude/skills/muster")).unwrap(),
            always,
        ),
        f(
            "configuration changed but not applied",
            "agent files",
            &["sync_pending"],
            true,
            machine,
            |l| {
                append(
                    &l.config_dir().join("muster.toml"),
                    "\n[mcp.fetch]\ncommand = \"uvx\"\nargs = [\"mcp-server-fetch\"]\n",
                );
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "add fetch"]);
            },
            always,
        ),
        f(
            "agent config file with invalid JSON",
            "agent files",
            &["adapter_failed"],
            true,
            machine,
            |l| write(&claude_config(l), "{ \"mcpServers\": "),
            always,
        ),
        f(
            "instructions source deleted from the config repo",
            "agent files",
            &["instructions_missing"],
            true,
            machine,
            |l| std::fs::remove_file(l.config_dir().join("AGENTS.md")).unwrap(),
            always,
        ),
        f(
            "sync killed while writing agent files",
            "agent files",
            &["apply_interrupted"],
            true,
            machine,
            |l| {
                append(
                    &l.config_dir().join("muster.toml"),
                    "\n[mcp.fetch]\ncommand = \"uvx\"\nargs = [\"mcp-server-fetch\"]\n",
                );
                let out = l
                    .muster(&["--yes", "sync"])
                    .env("MUSTER_TEST_SYNC_CRASH", "before-commit")
                    .output()
                    .unwrap();
                assert_eq!(
                    out.status.code(),
                    Some(86),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            },
            always,
        ),
        // -- local state
        f(
            "secret lease file corrupted",
            "state",
            &["secret_leases_corrupt"],
            true,
            machine,
            |l| {
                let file = l.state_dir().join("secret-leases.json");
                write(&file, "{ broken");
                chmod(&file, 0o600);
            },
            always,
        ),
        f(
            "fleet.state.json deleted",
            "config",
            &["fleet_state_invalid"],
            true,
            machine,
            |l| std::fs::remove_file(l.config_dir().join("fleet.state.json")).unwrap(),
            secret_ok,
        ),
        f(
            "governance edited by hand without a signature",
            "config",
            &["fleet_state_invalid"],
            true,
            machine,
            |l| {
                let path = l.config_dir().join("muster.toml");
                let text = std::fs::read_to_string(&path).unwrap().replacen(
                    "allow = [\"claude\"]",
                    "allow = [\"claude\", \"codex\"]",
                    1,
                );
                std::fs::write(&path, text).unwrap();
            },
            secret_ok,
        ),
        f(
            "vault file replaced by another group's ciphertext",
            "vault",
            &["fleet_state_invalid", "vault_corrupt"],
            true,
            machine,
            |l| {
                success(
                    l.muster(&["--yes", "secret", "add", "other/token", "--value-stdin"])
                        .write_stdin("other"),
                );
                let vault = l.config_dir().join("vault");
                std::fs::copy(vault.join("other.age"), vault.join("db.age")).unwrap();
            },
            secret_ok,
        ),
        f(
            "typo in [agents] enabled",
            "config",
            &["agent_unknown"],
            true,
            machine,
            |l| {
                let path = l.config_dir().join("muster.toml");
                let text = std::fs::read_to_string(&path).unwrap().replacen(
                    "enabled = [\"claude\"]",
                    "enabled = [\"cluade\"]",
                    1,
                );
                std::fs::write(&path, text).unwrap();
                git_ok(&l.config_dir(), &["commit", "--quiet", "-am", "typo"]);
            },
            always,
        ),
        // -- need a person: credentials, approvals or a system install
        f(
            "config repo remote deleted",
            "manual",
            &["repo_unpushed"],
            false,
            machine,
            |l| {
                local_commit(l);
                std::fs::remove_dir_all(l.home().join("remote.git")).unwrap();
            },
            always,
        ),
        f(
            "git not installed",
            "manual",
            &["git_missing"],
            false,
            machine,
            |l| std::fs::remove_file(l.env.bin.join("git")).unwrap(),
            always,
        ),
        f(
            "machine identity deleted",
            "manual",
            &["identity_missing"],
            false,
            machine,
            |l| std::fs::remove_file(l.state_dir().join("identity.txt")).unwrap(),
            always,
        ),
        f(
            "this machine's key revoked",
            "manual",
            &["machine_revoked"],
            false,
            || {
                let mut lab = alice_revoked_bob();
                // Examine bob: his key is now revoked from alice's fleet.
                let bob = lab.peer.take().unwrap();
                let config = lab.env.config_dir();
                Lab {
                    env: bob,
                    config: Some(config),
                    peer: Some(lab.env),
                }
            },
            |_| {},
            always,
        ),
        f(
            "referenced secret missing from the vault",
            "manual",
            &["secret_not_found"],
            false,
            machine,
            |l| {
                let path = l.config_dir().join("muster.toml");
                let text = std::fs::read_to_string(&path).unwrap().replace(
                    "GITHUB_TOKEN = \"native://db/password\"",
                    "GITHUB_TOKEN = \"native://db/missing\"",
                );
                std::fs::write(&path, text).unwrap();
                git_ok(
                    &l.config_dir(),
                    &["commit", "--quiet", "-am", "use missing secret"],
                );
            },
            always,
        ),
    ]
}

struct Outcome {
    name: &'static str,
    area: &'static str,
    expected: bool,
    detected: bool,
    repaired: bool,
    unexplained: Vec<String>,
    detail: String,
}

fn run(fault: &Fault) -> Outcome {
    match std::panic::catch_unwind(|| examine(fault)) {
        Ok(outcome) => outcome,
        Err(panic) => Outcome {
            name: fault.name,
            area: fault.area,
            expected: fault.auto,
            detected: false,
            repaired: false,
            unexplained: Vec::new(),
            detail: format!(
                "setup panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            ),
        },
    }
}

fn examine(fault: &Fault) -> Outcome {
    let lab = (fault.setup)();
    (fault.induce)(&lab);
    let before = lab.doctor(false);
    let before_codes = codes(&before);
    let detected = fault
        .symptoms
        .iter()
        .any(|s| before_codes.iter().any(|c| c == s));
    let unexplained = problems(&before)
        .into_iter()
        .filter(|d| {
            d["cause"].as_str().is_none_or(str::is_empty)
                || d["fix"].as_str().is_none_or(str::is_empty)
        })
        .map(|d| d["code"].as_str().unwrap().to_owned())
        .collect();
    let fixed = lab.doctor(true);
    let after = lab.doctor(false);
    let after_codes = codes(&after);
    let errors: Vec<&Value> = problems(&after)
        .into_iter()
        .filter(|d| d["severity"] == "error")
        .collect();
    let repaired = !fault
        .symptoms
        .iter()
        .any(|s| after_codes.iter().any(|c| c == s))
        && errors.is_empty()
        && (fault.verify)(&lab);
    Outcome {
        name: fault.name,
        area: fault.area,
        expected: fault.auto,
        detected,
        repaired,
        unexplained,
        detail: format!(
            "before: {before_codes:?}\nfixes: {}\nafter: {}",
            fixed.raw["result"]["fixes"], after.raw["diagnostics"]
        ),
    }
}

#[test]
fn doctor_repairs_more_than_ninety_percent_of_the_fault_catalog() {
    let faults = faults();
    assert!(
        faults.len() >= 30,
        "the catalog must hold at least 30 faults"
    );
    let outcomes: Vec<Outcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = faults
            .chunks(faults.len().div_ceil(4))
            .map(|chunk| scope.spawn(move || chunk.iter().map(run).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });

    let repaired = outcomes.iter().filter(|o| o.repaired).count();
    let rate = repaired as f64 / outcomes.len() as f64;
    let mut report = format!(
        "doctor fault catalog: {repaired}/{} repaired on their own ({:.1} %)\n",
        outcomes.len(),
        rate * 100.0
    );
    for o in &outcomes {
        report.push_str(&format!(
            "  [{}] {:<12} {}\n",
            if o.repaired { "fixed " } else { "manual" },
            o.area,
            o.name
        ));
    }
    println!("{report}");
    if let Ok(path) = std::env::var("MUSTER_FAULT_REPORT") {
        std::fs::write(path, &report).unwrap();
    }

    let mut failures = Vec::new();
    for o in &outcomes {
        if !o.detected {
            failures.push(format!("not detected: {}\n{}", o.name, o.detail));
        }
        if !o.unexplained.is_empty() {
            failures.push(format!(
                "{}: diagnostics without cause or fix: {:?}",
                o.name, o.unexplained
            ));
        }
        if o.repaired != o.expected {
            failures.push(format!(
                "{}: expected {}, got {}\n{}",
                o.name,
                if o.expected { "repaired" } else { "manual" },
                if o.repaired { "repaired" } else { "manual" },
                o.detail
            ));
        }
    }
    assert!(failures.is_empty(), "{report}\n{}", failures.join("\n\n"));
    assert!(rate > 0.9, "{report}");
}
