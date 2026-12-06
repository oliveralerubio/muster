//! A command never leaves signed files that no fleet signature covers: a
//! change this machine cannot sign is refused before anything is written,
//! a change that fails half-way (or whose process dies) is undone, and a
//! machine that joined before the fleet was signed can get its signing key
//! approved instead of staying read-only for good.

use crate::support;

use support::{Envelope, MusterEnv};

fn run(env: &MusterEnv, args: &[&str], stdin: Option<&str>) -> (std::process::Output, Envelope) {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let mut cmd = env.run(&full);
    if let Some(input) = stdin {
        cmd.write_stdin(input.as_bytes().to_vec());
    }
    let out = cmd.output().unwrap();
    let envelope = Envelope {
        raw: serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: not JSON ({e}): {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        }),
    };
    (out, envelope)
}

fn ok(env: &MusterEnv, args: &[&str]) -> Envelope {
    let (out, envelope) = run(env, args, None);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    envelope
}

fn codes(envelope: &Envelope) -> Vec<String> {
    envelope.raw["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

fn git(env: &MusterEnv, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(env.config_dir())
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn git_status(env: &MusterEnv) -> String {
    git(env, &["status", "--porcelain", "--untracked-files=all"])
}

/// The `[machines.<name>]` block of `muster.toml`.
fn machine_block(text: &str, name: &str) -> (usize, usize) {
    let start = text.find(&format!("[machines.{name}]")).unwrap();
    let end = text[start + 1..]
        .find("\n[")
        .map_or(text.len(), |i| start + 1 + i);
    (start, end)
}

/// An admin with one secret, and a second machine `old` listed in the fleet
/// without a signing key, as machines enrolled before the fleet was signed
/// are: it holds a key locally but the fleet does not know it.
struct Fleet {
    _remote: tempfile::TempDir,
    admin: MusterEnv,
    old: MusterEnv,
}

fn fleet() -> Fleet {
    let remote_dir = tempfile::TempDir::new().unwrap();
    let remote = remote_dir.path().join("origin.git");
    assert!(std::process::Command::new("git")
        .args(["init", "--bare", "--quiet", "--initial-branch=main"])
        .arg(&remote)
        .status()
        .unwrap()
        .success());
    let remote = remote.to_str().unwrap().to_owned();

    let admin = MusterEnv::new();
    ok(&admin, &["init", "--yes", "--machine", "admin"]);
    let (out, envelope) = run(
        &admin,
        &["secret", "add", "app/api", "--value-stdin"],
        Some("v"),
    );
    assert!(out.status.success(), "{}", envelope.raw);
    ok(&admin, &["sync", "--remote", &remote, "--push"]);

    let old = MusterEnv::new();
    let signer = support::fleet_signer(&admin.config_dir());
    ok(
        &old,
        &[
            "sync",
            "--remote",
            &remote,
            "--pull",
            "--expect-signer",
            &signer,
        ],
    );
    ok(&old, &["enroll", "--name", "old"]);
    ok(&admin, &["sync", "--pull"]);
    ok(&admin, &["approve", "old", "--yes"]);

    // Drop the key from the fleet's record, signed by the admin.
    let manifest = admin.config_dir().join("muster.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let (start, end) = machine_block(&text, "old");
    let block: String = text[start..end]
        .lines()
        .filter(|l| !l.starts_with("signing_key"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(
        &manifest,
        format!("{}{}{}", &text[..start], block, &text[end..]),
    )
    .unwrap();
    ok(&admin, &["trust", "resign", "--yes"]);
    ok(&admin, &["sync", "--push"]);
    ok(&old, &["sync", "--pull"]);
    Fleet {
        _remote: remote_dir,
        admin,
        old,
    }
}

#[test]
fn secret_changes_on_a_machine_that_cannot_sign_write_nothing() {
    let f = fleet();
    let vault_before: Vec<_> = std::fs::read_dir(f.old.config_dir().join("vault"))
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (p.clone(), std::fs::read(p).unwrap())
        })
        .collect();
    let head = git(&f.old, &["rev-parse", "HEAD"]);

    for (args, stdin) in [
        (
            vec!["secret", "add", "fresh/token", "--value-stdin"],
            Some("w"),
        ),
        (
            vec!["secret", "add", "app/second", "--value-stdin"],
            Some("w"),
        ),
        (
            vec![
                "secret",
                "add",
                "app/third",
                "--value-stdin",
                "--allow",
                "claude",
            ],
            Some("w"),
        ),
        (
            vec!["secret", "rotate", "app/api", "--value-stdin"],
            Some("w"),
        ),
        (vec!["secret", "rm", "app/api", "--yes"], None),
    ] {
        let (out, envelope) = run(&f.old, &args, stdin);
        assert_eq!(out.status.code(), Some(5), "{args:?}: {}", envelope.raw);
        assert!(
            codes(&envelope).contains(&"cannot_sign_fleet_state".to_owned()),
            "{args:?}: {}",
            envelope.raw
        );
        assert_eq!(git_status(&f.old), "", "{args:?} left files behind");
    }
    for (path, bytes) in vault_before {
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
    }
    assert_eq!(git(&f.old, &["rev-parse", "HEAD"]), head);
    ok(&f.old, &["sync"]);
}

#[test]
fn a_machine_without_a_signing_key_gets_it_approved_and_can_change_secrets() {
    let f = fleet();

    // Its own sync publishes the key it holds and says what is missing.
    let synced = ok(&f.old, &["sync"]);
    assert!(
        codes(&synced).contains(&"signing_key_pending".to_owned()),
        "{}",
        synced.raw
    );
    let show = ok(&f.old, &["trust", "show"]);
    let fingerprint = show.raw["result"]["this_machine_signing_key"]["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();

    // The admin is told on its next sync, with the same fingerprint.
    let told = ok(&f.admin, &["sync"]);
    let notice = told.raw["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "signing_key_approval_needed")
        .unwrap_or_else(|| panic!("{}", told.raw))
        .clone();
    assert!(
        notice["message"].as_str().unwrap().contains(&fingerprint),
        "{notice}"
    );

    let approved = ok(&f.admin, &["approve", "old", "--yes"]);
    assert_eq!(
        approved.raw["result"]["signing_key_fingerprint"], fingerprint,
        "{}",
        approved.raw
    );
    ok(&f.old, &["sync"]);
    let (out, envelope) = run(
        &f.old,
        &["secret", "add", "app/new", "--value-stdin"],
        Some("w"),
    );
    assert!(out.status.success(), "{}", envelope.raw);
    ok(&f.old, &["sync", "--push"]);
    ok(&f.admin, &["sync"]);
    let listed = ok(&f.admin, &["secret", "list"]);
    assert!(
        listed.raw["result"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reference"] == "native://app/new"),
        "{}",
        listed.raw
    );
}

#[test]
fn approving_a_key_requested_by_another_age_key_is_refused() {
    let f = fleet();
    ok(&f.old, &["sync"]);
    ok(&f.admin, &["sync", "--pull"]);
    // Someone rewrites the published request to name another machine's key.
    let request = f.admin.config_dir().join("enroll/old.toml");
    let text = std::fs::read_to_string(&request).unwrap();
    let forged: String = text
        .lines()
        .map(|l| {
            if l.starts_with("recipient") {
                "recipient = \"age1qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqs3290gq\""
                    .to_owned()
            } else {
                l.to_owned()
            }
        })
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&request, forged).unwrap();
    git(&f.admin, &["add", "-A"]);
    git(
        &f.admin,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "forged",
        ],
    );

    let (out, envelope) = run(&f.admin, &["approve", "old", "--yes"], None);
    assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    let manifest = std::fs::read_to_string(f.admin.config_dir().join("muster.toml")).unwrap();
    let (start, end) = machine_block(&manifest, "old");
    assert!(
        !manifest[start..end].contains("signing_key"),
        "{}",
        &manifest[start..end]
    );
}

#[test]
fn a_change_that_fails_after_writing_leaves_nothing_unsigned() {
    use std::os::unix::fs::PermissionsExt;
    let f = fleet();
    let dir = f.admin.config_dir();
    // The vault stays writable but muster.toml cannot be replaced, so
    // `secret add --allow` fails after writing the ciphertext.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (out, envelope) = run(
        &f.admin,
        &[
            "secret",
            "add",
            "app/late",
            "--value-stdin",
            "--allow",
            "claude",
        ],
        Some("w"),
    );
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success(), "{}", envelope.raw);
    assert_eq!(git_status(&f.admin), "");
    let synced = ok(&f.admin, &["sync"]);
    assert!(
        !codes(&synced).contains(&"interrupted_change_restored".to_owned()),
        "{}",
        synced.raw
    );
}

#[test]
fn a_command_that_dies_mid_change_is_undone_by_the_next_one() {
    let f = fleet();
    // `secret add` blocks reading the value from an open stdin: it holds its
    // journal and is killed there, as a crash or power loss would.
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("muster"));
    for (k, v) in f.admin.run(&[]).get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut child = cmd
        .args([
            "--format",
            "json",
            "secret",
            "add",
            "app/crash",
            "--value-stdin",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let state = f.admin.path().join(".local/state/muster");
    let journal = || {
        std::fs::read_dir(&state).unwrap().find_map(|e| {
            let path = e.unwrap().path();
            let name = path.file_name()?.to_str()?.to_owned();
            (name.starts_with("signed-files.") && name.ends_with(".journal.json")).then_some(path)
        })
    };
    let started = std::time::Instant::now();
    while journal().is_none() {
        assert!(started.elapsed().as_secs() < 30, "no journal was written");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    // What it had written before dying: a ciphertext no signature covers.
    let vault = f.admin.config_dir().join("vault");
    std::fs::copy(vault.join("app.age"), vault.join("half.age")).unwrap();
    std::fs::write(vault.join("half.meta.json"), "{}").unwrap();

    let synced = ok(&f.admin, &["sync"]);
    assert!(
        codes(&synced).contains(&"interrupted_change_restored".to_owned()),
        "{}",
        synced.raw
    );
    assert!(!vault.join("half.age").exists());
    assert!(journal().is_none());
    assert_eq!(git_status(&f.admin), "");
}

#[test]
fn committed_unsigned_ciphertext_is_still_refused() {
    let f = fleet();
    let dir = f.old.config_dir();
    std::fs::copy(dir.join("vault/app.age"), dir.join("vault/forged.age")).unwrap();
    std::fs::write(dir.join("vault/forged.meta.json"), "{}").unwrap();
    git(&f.old, &["add", "-A"]);
    git(
        &f.old,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "forged",
        ],
    );

    let (out, envelope) = run(&f.old, &["sync"], None);
    assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    assert_eq!(
        envelope.raw["diagnostics"][0]["code"], "vault_unsigned",
        "{}",
        envelope.raw
    );
    assert!(
        dir.join("vault/forged.age").exists(),
        "committed file was moved"
    );
}
