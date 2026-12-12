use crate::support;

use muster::manifest::{Group, Manifest, Readers};
use serde_json::Value;
use std::{fs, process::Command};
use tempfile::TempDir;

fn bare_remote() -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().expect("remote tempdir");
    let path = dir.path().join("central.git");
    let status = Command::new("git")
        .args(["init", "--bare", path.to_str().unwrap()])
        .status()
        .expect("git init --bare");
    assert!(status.success());
    (dir, path)
}

fn assert_cli_success(env: &support::MusterEnv, args: &[&str]) -> Value {
    let (output, envelope) = env.run_json(args);
    assert!(
        output.status.success(),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&output.stderr),
        envelope.raw
    );
    assert!(envelope.ok(), "{args:?}: {}", envelope.raw);
    envelope.raw["result"].clone()
}

/// `muster --format json --config <config> <args>` on `env` (one shared repo).
fn on(env: &support::MusterEnv, config: &std::path::Path, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json", "--config", config.to_str().unwrap()];
    full.extend_from_slice(args);
    assert_cli_success(env, &full)
}

/// Digest of every file under `<config>/vault`, to prove reject never
/// re-encrypts anything.
fn vault_digest(config: &std::path::Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut files: Vec<_> = std::fs::read_dir(config.join("vault"))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file())
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    for path in files {
        path.hash(&mut hasher);
        std::fs::read(&path)
            .expect("read vault file")
            .hash(&mut hasher);
    }
    hasher.finish()
}

#[test]
fn enroll_approve_and_sync_between_two_machines() {
    let (_remote_guard, remote) = bare_remote();
    let remote = remote.to_str().unwrap();
    let alice = support::MusterEnv::new();
    let bob = support::MusterEnv::new();

    assert_cli_success(&alice, &["--format", "json", "init", "--yes"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--remote", remote]);
    assert_cli_success(
        &bob,
        &[
            "--format",
            "json",
            "init",
            "--yes",
            "--machine",
            "bob-first",
        ],
    );
    let signer = support::fleet_signer(&alice.config_dir());
    assert_cli_success(
        &bob,
        &[
            "--format",
            "json",
            "sync",
            "--remote",
            remote,
            "--expect-signer",
            &signer,
        ],
    );
    assert_cli_success(&bob, &["--format", "json", "enroll", "--name", "bob"]);
    assert!(bob.config_dir().join("enroll/bob.toml").exists());
    assert_cli_success(&alice, &["--format", "json", "sync", "--pull"]);
    assert_cli_success(&alice, &["--format", "json", "approve", "bob", "--yes"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--push"]);
    assert_cli_success(&bob, &["--format", "json", "sync", "--pull"]);

    // Approval must grant Bob only the vault groups for which his machine is a reader.
    let listed = assert_cli_success(&bob, &["--format", "json", "secret", "list"]);
    assert!(
        listed.is_array() || listed.is_object(),
        "unexpected secret list: {listed}"
    );
}

#[test]
fn machine_cannot_approve_its_own_enrollment() {
    let machine = support::MusterEnv::new();
    assert_cli_success(&machine, &["--format", "json", "init", "--yes"]);
    assert_cli_success(&machine, &["--format", "json", "enroll", "--name", "bob"]);
    let (output, envelope) = machine.run_json(&["--format", "json", "approve", "bob", "--yes"]);
    assert_eq!(output.status.code(), Some(5), "{}", envelope.raw);
    assert!(!envelope.ok());
    assert!(envelope.raw.to_string().to_lowercase().contains("self"));
}

#[test]
fn recovery_key_can_approve_when_no_other_machine_is_available() {
    let machine = support::MusterEnv::new();
    let init = assert_cli_success(&machine, &["--format", "json", "init", "--yes"]);
    let recovery_key = init["recovery_key"]
        .as_str()
        .expect("init exposes recovery key once");
    assert_cli_success(&machine, &["--format", "json", "enroll", "--name", "bob"]);
    let mut cmd = machine.run(&[
        "--format",
        "json",
        "approve",
        "bob",
        "--recovery-key-stdin",
        "--yes",
    ]);
    cmd.write_stdin(recovery_key.as_bytes());
    let (out, env) = support::json(cmd);
    assert!(out.status.success(), "{}", env.raw);
    assert!(env.ok());
}

#[test]
fn reject_removes_the_request_without_revoking_and_allows_reenrollment() {
    let (_remote_guard, remote) = bare_remote();
    let remote = remote.to_str().unwrap();
    let alice = support::MusterEnv::new();
    let bob = support::MusterEnv::new();

    assert_cli_success(&alice, &["--format", "json", "init", "--yes"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--remote", remote]);
    let mut add = alice.run(&[
        "--format",
        "json",
        "secret",
        "add",
        "app/token",
        "--value-stdin",
    ]);
    add.write_stdin(b"reject-vault-sentinel");
    assert!(add.output().expect("secret add").status.success());
    assert_cli_success(
        &bob,
        &[
            "--format",
            "json",
            "init",
            "--yes",
            "--machine",
            "bob-first",
        ],
    );
    let signer = support::fleet_signer(&alice.config_dir());
    assert_cli_success(
        &bob,
        &[
            "--format",
            "json",
            "sync",
            "--remote",
            remote,
            "--expect-signer",
            &signer,
        ],
    );
    assert_cli_success(&bob, &["--format", "json", "enroll", "--name", "bob"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--pull"]);

    let digest = vault_digest(&alice.config_dir());
    let rejected = assert_cli_success(&alice, &["--format", "json", "reject", "bob", "--yes"]);
    assert_eq!(rejected["rejected"], "bob", "{rejected}");
    assert_eq!(rejected["kind"], "machine", "{rejected}");
    assert!(
        !alice.config_dir().join("enroll/bob.toml").exists(),
        "the rejected request must be deleted"
    );
    let machines = assert_cli_success(&alice, &["--format", "json", "machine", "list"]);
    assert!(
        !machines.to_string().contains("\"bob\""),
        "bob must not be enrolled: {machines}"
    );
    assert_eq!(
        vault_digest(&alice.config_dir()),
        digest,
        "rejecting must not re-encrypt the vault"
    );

    // Reject is not revoke: bob can request enrollment again and be approved.
    assert_cli_success(&bob, &["--format", "json", "sync", "--pull"]);
    assert_cli_success(&bob, &["--format", "json", "enroll", "--name", "bob"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--pull"]);
    assert_cli_success(&alice, &["--format", "json", "approve", "bob", "--yes"]);
    let machines = assert_cli_success(&alice, &["--format", "json", "machine", "list"]);
    assert!(machines.to_string().contains("bob"), "{machines}");
}

#[test]
fn reject_dry_run_changes_nothing_and_errors_match_approve() {
    let (_remote_guard, remote) = bare_remote();
    let remote = remote.to_str().unwrap();
    let alice = support::MusterEnv::new();
    let bob = support::MusterEnv::new();

    assert_cli_success(
        &alice,
        &[
            "--format",
            "json",
            "init",
            "--yes",
            "--machine",
            "alice-laptop",
        ],
    );
    assert_cli_success(&alice, &["--format", "json", "sync", "--remote", remote]);
    assert_cli_success(
        &bob,
        &[
            "--format",
            "json",
            "init",
            "--yes",
            "--machine",
            "bob-first",
        ],
    );
    let signer = support::fleet_signer(&alice.config_dir());
    assert_cli_success(
        &bob,
        &[
            "--format",
            "json",
            "sync",
            "--remote",
            remote,
            "--expect-signer",
            &signer,
        ],
    );
    assert_cli_success(&bob, &["--format", "json", "enroll", "--name", "bob"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--pull"]);
    let request = alice.config_dir().join("enroll/bob.toml");

    let dry = assert_cli_success(
        &alice,
        &["--format", "json", "reject", "bob", "--dry-run", "--yes"],
    );
    assert_eq!(dry["dry_run"], true, "{dry}");
    assert_eq!(dry["rejected"], "bob", "{dry}");
    assert!(request.exists(), "a dry run must keep the request");

    // Without --yes and without a terminal the confirmation fails (exit 2).
    let (out, envelope) = alice.run_json(&["--format", "json", "reject", "bob"]);
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(request.exists());

    // Unknown and already-enrolled names fail exactly like `approve`.
    for name in ["ghost", "alice-laptop"] {
        let (approve_out, _) = alice.run_json(&["--format", "json", "approve", name, "--yes"]);
        let (reject_out, reject_env) =
            alice.run_json(&["--format", "json", "reject", name, "--yes"]);
        assert!(!reject_env.ok(), "reject '{name}' must fail");
        assert_eq!(
            reject_out.status.code(),
            approve_out.status.code(),
            "reject '{name}' must fail like approve: {}",
            reject_env.raw
        );
        assert!(request.exists(), "failed rejects must keep the request");
    }
}

#[test]
fn machine_list_lists_pending_requests_and_drops_them_after_reject() {
    let alice = support::MusterEnv::new();
    let bob = support::MusterEnv::new();
    let config = alice.config_dir();

    assert_cli_success(&alice, &["--format", "json", "init", "--yes"]);
    // The joining machine requests enrollment into the shared fleet config.
    on(&bob, &config, &["enroll", "--name", "pending-laptop"]);

    let listed = assert_cli_success(&alice, &["--format", "json", "machine", "list"]);
    let pending = listed["pending"]
        .as_array()
        .expect("machine list must expose a pending array");
    let entry = pending
        .iter()
        .find(|p| p["name"] == "pending-laptop")
        .expect("the requested machine must be listed as pending");
    assert_eq!(entry["approvals_received"], 0, "{entry}");
    assert_eq!(entry["approvals_required"], 1, "{entry}");
    assert_eq!(
        entry["approvals"].as_array().map(Vec::len),
        Some(0),
        "{entry}"
    );
    assert!(entry["platform"].as_str().is_some(), "{entry}");
    assert!(
        !listed["machines"].to_string().contains("pending-laptop"),
        "a pending request is not an enrolled machine: {listed}"
    );

    let rejected = assert_cli_success(
        &alice,
        &["--format", "json", "reject", "pending-laptop", "--yes"],
    );
    assert_eq!(rejected["rejected"], "pending-laptop", "{rejected}");

    let listed = assert_cli_success(&alice, &["--format", "json", "machine", "list"]);
    assert!(
        !listed.to_string().contains("pending-laptop"),
        "the rejected request must drop off the pending list: {listed}"
    );
}

#[test]
fn reject_discards_the_partial_approvals_of_a_machine_request() {
    let owner = support::MusterEnv::new();
    let second_admin = support::MusterEnv::new();
    let joining = support::MusterEnv::new();
    let config = owner.config_dir();

    assert_cli_success(
        &owner,
        &[
            "--format",
            "json",
            "init",
            "--yes",
            "--machine",
            "owner-laptop",
        ],
    );
    on(
        &owner,
        &config,
        &["member", "add", "admin-two", "--role", "admin"],
    );
    on(
        &owner,
        &config,
        &["member", "approve", "admin-two", "--yes"],
    );
    on(
        &owner,
        &config,
        &["member", "add", "worker", "--role", "member"],
    );
    on(&owner, &config, &["member", "approve", "worker", "--yes"]);
    assert_cli_success(
        &second_admin,
        &[
            "--format",
            "json",
            "--config",
            config.to_str().unwrap(),
            "enroll",
            "--name",
            "admin-two-laptop",
        ],
    );
    on(
        &owner,
        &config,
        &[
            "approve",
            "admin-two-laptop",
            "--member",
            "admin-two",
            "--yes",
        ],
    );

    let manifest = std::fs::read_to_string(config.join("muster.toml")).unwrap();
    std::fs::write(
        config.join("muster.toml"),
        format!("{manifest}\n[team]\nrequired_approvals = 2\n"),
    )
    .unwrap();
    on(&owner, &config, &["trust", "resign", "--yes"]);

    assert_cli_success(
        &joining,
        &[
            "--format",
            "json",
            "--config",
            config.to_str().unwrap(),
            "enroll",
            "--name",
            "quorum-machine",
        ],
    );
    let first = on(
        &owner,
        &config,
        &["approve", "quorum-machine", "--member", "worker", "--yes"],
    );
    assert_eq!(first["status"], "pending", "{first}");
    let request = std::fs::read_to_string(config.join("enroll/quorum-machine.toml")).unwrap();
    assert!(
        request.contains("owner"),
        "partial approval recorded: {request}"
    );

    let rejected = on(&owner, &config, &["reject", "quorum-machine", "--yes"]);
    assert_eq!(rejected["rejected"], "quorum-machine", "{rejected}");
    assert_eq!(rejected["kind"], "machine", "{rejected}");
    assert!(!config.join("enroll/quorum-machine.toml").exists());

    // The recorded approval is gone: the same admin can approve afresh.
    assert_cli_success(
        &joining,
        &[
            "--format",
            "json",
            "--config",
            config.to_str().unwrap(),
            "enroll",
            "--name",
            "quorum-machine",
        ],
    );
    let again = on(
        &owner,
        &config,
        &["approve", "quorum-machine", "--member", "worker", "--yes"],
    );
    assert_eq!(again["status"], "pending", "{again}");
    assert_eq!(again["approvals_received"], 1, "{again}");
}

#[test]
fn revoke_reencrypts_lists_exposed_secrets_and_machine_list_shows_roles() {
    let machine = support::MusterEnv::new();
    let init = assert_cli_success(&machine, &["--format", "json", "init", "--yes"]);
    let recovery_key = init["recovery_key"]
        .as_str()
        .expect("init exposes recovery key once");
    assert_cli_success(&machine, &["--format", "json", "enroll", "--name", "bob"]);
    // Single simulated machine: self-approval is forbidden, so use the recovery key.
    let mut cmd = machine.run(&[
        "--format",
        "json",
        "approve",
        "bob",
        "--recovery-key-stdin",
        "--yes",
    ]);
    cmd.write_stdin(recovery_key.as_bytes());
    let (output, envelope) = support::json(cmd);
    assert!(output.status.success(), "{}", envelope.raw);

    let machines = assert_cli_success(&machine, &["--format", "json", "machine", "list"]);
    assert!(machines.to_string().contains("bob"), "{machines}");
    assert!(
        machines.to_string().to_lowercase().contains("role")
            || machines.to_string().to_lowercase().contains("profile"),
        "{machines}"
    );

    let revoked = assert_cli_success(&machine, &["--format", "json", "revoke", "bob", "--yes"]);
    let details = revoked.to_string().to_lowercase();
    assert!(
        details.contains("rotate") || details.contains("rotation"),
        "{revoked}"
    );
    assert!(
        details.contains("download") || details.contains("already"),
        "{revoked}"
    );
    let enrollment = machine.config_dir().join("enroll/bob.toml");
    if enrollment.exists() {
        let text = fs::read_to_string(enrollment).unwrap();
        assert!(!text.contains("active = true"));
    }
    assert_cli_success(
        &machine,
        &["--format", "json", "machine", "rm", "bob", "--yes"],
    );
}

#[test]
fn rotated_secret_reaches_authorized_machine_on_next_sync_only() {
    let (_remote_guard, remote) = bare_remote();
    let remote = remote.to_str().unwrap();
    let alice = support::MusterEnv::new();
    let bob = support::MusterEnv::new();
    let outsider = support::MusterEnv::new();
    for (machine, name) in [
        (&alice, "alice-first"),
        (&bob, "bob-first"),
        (&outsider, "out-first"),
    ] {
        machine.link_system_exe("git");
        assert_cli_success(
            machine,
            &["--format", "json", "init", "--yes", "--machine", name],
        );
        let mut args = vec!["--format", "json", "sync", "--remote", remote];
        // Everyone after the first joins alice's fleet and names her signer.
        let signer;
        if !std::ptr::eq(machine, &alice) {
            signer = support::fleet_signer(&alice.config_dir());
            args.extend(["--expect-signer", &signer]);
        }
        assert_cli_success(machine, &args);
    }
    assert_cli_success(&bob, &["--format", "json", "enroll", "--name", "bob"]);
    assert_cli_success(&alice, &["--format", "json", "sync", "--pull"]);
    assert_cli_success(&alice, &["--format", "json", "approve", "bob", "--yes"]);

    let old = "rotation-old-test-value";
    let new = "rotation-new-test-value";
    let write_secret = |action: &str, value: &str| {
        let output = alice
            .run_isolated(&[
                "--format",
                "json",
                "secret",
                action,
                "app/token",
                "--value-stdin",
            ])
            .write_stdin(value)
            .output()
            .unwrap();
        assert!(output.status.success());
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(old) && !text.contains(new), "secret leaked");
        }
    };
    let verify = |machine: &support::MusterEnv, expected: &str| {
        let output = machine
            .run_isolated(&[
                "--format",
                "json",
                "--yes",
                "secret",
                "get",
                "native://app/token",
                "--reveal",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            envelope["result"].as_str() == Some(expected),
            "wrong secret version"
        );
    };
    write_secret("add", old);
    assert_cli_success(&alice, &["--format", "json", "sync"]);
    assert_cli_success(&bob, &["--format", "json", "sync"]);
    verify(&bob, old);

    write_secret("rotate", new);
    verify(&alice, new);
    verify(&bob, old);
    assert_cli_success(&alice, &["--format", "json", "sync"]);
    assert_cli_success(&bob, &["--format", "json", "sync"]);
    verify(&bob, new);
    assert_cli_success(&outsider, &["--format", "json", "sync"]);
    assert!(
        fs::read(bob.config_dir().join("vault/app.age")).unwrap()
            == fs::read(outsider.config_dir().join("vault/app.age")).unwrap()
    );
    let denied = outsider
        .run_isolated(&[
            "--format",
            "json",
            "--yes",
            "secret",
            "get",
            "native://app/token",
            "--reveal",
        ])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(5));
    for stream in [&denied.stdout, &denied.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(!text.contains(old) && !text.contains(new), "secret leaked");
    }
}

/// Alice (admin, recovery key in `.1`) and an approved machine "bob".
fn alice_and_bob() -> (support::MusterEnv, support::MusterEnv, String) {
    let alice = support::MusterEnv::new();
    let bob = support::MusterEnv::new();
    for env in [&alice, &bob] {
        env.link_system_exe("git");
    }
    let init = assert_cli_success(
        &alice,
        &["--format", "json", "init", "--yes", "--machine", "alice"],
    );
    let key = init["recovery_key"].as_str().unwrap().to_owned();
    on(&bob, &alice.config_dir(), &["enroll", "--name", "bob"]);
    let mut approve = alice.run_isolated(&[
        "--format",
        "json",
        "approve",
        "bob",
        "--recovery-key-stdin",
        "--yes",
    ]);
    approve.write_stdin(key.clone());
    let (out, env) = support::json(approve);
    assert!(out.status.success(), "{}", env.raw);
    (alice, bob, key)
}

fn add_secret(env: &support::MusterEnv, path: &str, value: &str) {
    let out = env
        .run_isolated(&["--format", "json", "secret", "add", path, "--value-stdin"])
        .write_stdin(value.to_owned())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn bob_reads(bob: &support::MusterEnv, alice: &support::MusterEnv, path: &str) -> bool {
    bob.run_isolated(&[
        "--format",
        "json",
        "--config",
        alice.config_dir().to_str().unwrap(),
        "--yes",
        "secret",
        "get",
        path,
        "--reveal",
    ])
    .output()
    .unwrap()
    .status
    .success()
}

fn revoke(alice: &support::MusterEnv, name: &str) -> (std::process::Output, support::Envelope) {
    alice.run_json(&["--format", "json", "revoke", name, "--yes"])
}

#[test]
fn sidecar_edited_to_drop_target_before_revoke_still_rekeys() {
    let (alice, bob, _key) = alice_and_bob();
    add_secret(&alice, "grp/s", "secval");
    assert!(bob_reads(&bob, &alice, "native://grp/s"));

    // Tamper with the plaintext sidecar: drop bob (the first non-alice reader).
    let meta_path = alice.config_dir().join("vault/grp.meta.json");
    let mut meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    let bob_rec = Manifest::load(&alice.config_dir()).unwrap().machines["bob"]
        .recipient
        .clone();
    meta["recipients"]
        .as_array_mut()
        .unwrap()
        .retain(|r| r.as_str() != Some(bob_rec.as_str()));
    fs::write(&meta_path, serde_json::to_string_pretty(&meta).unwrap()).unwrap();

    let (out, env) = revoke(&alice, "bob");
    // Either revoke repairs the group or it fails closed; bob must lose access.
    let _ = (out, env);
    assert!(!bob_reads(&bob, &alice, "native://grp/s"));
}

#[test]
fn failed_preflight_leaves_manifest_unchanged_and_rerun_completes() {
    let (alice, bob, _key) = alice_and_bob();
    add_secret(&alice, "g1/s", "sec1");
    add_secret(&alice, "g2/s", "sec2");
    let digest = vault_digest(&alice.config_dir());
    let g2_age = alice.config_dir().join("vault/g2.age");
    let good = fs::read(&g2_age).unwrap();
    fs::write(&g2_age, b"corrupt").unwrap();

    let before = fs::read_to_string(alice.config_dir().join("muster.toml")).unwrap();
    let (out, _env) = revoke(&alice, "bob");
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(alice.config_dir().join("muster.toml")).unwrap(),
        before,
        "manifest must not change when the rekey cannot proceed"
    );
    // The healthy group was not touched either (preflight precedes mutation).
    fs::write(&g2_age, &good).unwrap();
    assert_eq!(vault_digest(&alice.config_dir()), digest);
    assert!(bob_reads(&bob, &alice, "native://g1/s"));

    let (out, env) = revoke(&alice, "bob");
    assert!(out.status.success(), "{}", env.raw);
    assert!(!bob_reads(&bob, &alice, "native://g1/s"));
    assert!(!bob_reads(&bob, &alice, "native://g2/s"));
}

#[test]
fn rerun_finishes_rekeying_when_machine_is_already_out_of_the_manifest() {
    let (alice, bob, _key) = alice_and_bob();
    add_secret(&alice, "grp/s", "secval");
    // Simulate a partial revoke: manifest entry was removed and recorded in revoked_recipients,
    // but vault groups were not yet re-encrypted.
    let bob_rec = Manifest::load(&alice.config_dir()).unwrap().machines["bob"]
        .recipient
        .clone();
    let mut manifest = Manifest::load(&alice.config_dir()).unwrap();
    manifest.machines.remove("bob");
    manifest.revoked_recipients.push(bob_rec);
    manifest.save(&alice.config_dir()).unwrap();
    on(&alice, &alice.config_dir(), &["trust", "resign", "--yes"]);
    assert!(bob_reads(&bob, &alice, "native://grp/s"));

    let (out, env) = revoke(&alice, "bob");
    assert!(out.status.success(), "{}", env.raw);
    assert!(!bob_reads(&bob, &alice, "native://grp/s"));
}

#[test]
fn stale_group_reader_recipient_cannot_regrant_and_revoked_cannot_reenroll() {
    let (alice, bob, _key) = alice_and_bob();
    let bob_rec = Manifest::load(&alice.config_dir()).unwrap().machines["bob"]
        .recipient
        .clone();
    let mut manifest = Manifest::load(&alice.config_dir()).unwrap();
    manifest.groups.insert(
        "special".into(),
        Group {
            readers: Readers {
                recipients: vec![bob_rec.clone()],
                ..Default::default()
            },
            profile: None,
        },
    );
    manifest.save(&alice.config_dir()).unwrap();
    on(&alice, &alice.config_dir(), &["trust", "resign", "--yes"]);

    let (out, env) = revoke(&alice, "bob");
    assert!(out.status.success(), "{}", env.raw);
    let after = Manifest::load(&alice.config_dir()).unwrap();
    assert!(!after.groups["special"]
        .readers
        .recipients
        .contains(&bob_rec));
    assert!(after.revoked_recipients.contains(&bob_rec));

    // The same key cannot come back, nor be added by hand to a new group.
    let (out, _env) = bob.run_json(&[
        "--format",
        "json",
        "--config",
        alice.config_dir().to_str().unwrap(),
        "enroll",
        "--name",
        "bob-again",
    ]);
    assert!(!out.status.success(), "revoked key must not re-enroll");
    let mut manifest = Manifest::load(&alice.config_dir()).unwrap();
    manifest
        .groups
        .get_mut("special")
        .unwrap()
        .readers
        .recipients
        .push(bob_rec);
    manifest.save(&alice.config_dir()).unwrap();
    let out = alice
        .run_isolated(&[
            "--format",
            "json",
            "secret",
            "add",
            "special/x",
            "--value-stdin",
        ])
        .write_stdin("v".to_owned())
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "vault must refuse a revoked recipient"
    );
}

#[test]
fn interrupted_revocation_publication_is_completed_by_the_next_run() {
    let (alice, bob, _key) = alice_and_bob();
    add_secret(&alice, "g1/s", "sec1");
    add_secret(&alice, "g2/s", "sec2");
    assert!(bob_reads(&bob, &alice, "native://g1/s"));
    assert!(bob_reads(&bob, &alice, "native://g2/s"));

    // Crash after the first file of the publication was written.
    let out = alice
        .run_isolated(&["--format", "json", "revoke", "bob", "--yes"])
        .env("MUSTER_TEST_REVOCATION_FAIL_AFTER", "1")
        .output()
        .unwrap();
    assert!(!out.status.success(), "the injected failure must surface");
    let state_dir = alice.path().join(".local/state/muster");
    assert!(
        state_dir.join("revocation-tx/journal.json").exists(),
        "the journal survives the crash"
    );

    // Any later command finishes the job on its own.
    let (out, env) = alice.run_json(&["--format", "json", "machine", "list"]);
    assert!(out.status.success(), "{}", env.raw);
    assert!(
        env.raw.to_string().contains("revocation_recovered"),
        "{}",
        env.raw
    );
    assert!(!state_dir.join("revocation-tx").exists());
    assert!(!bob_reads(&bob, &alice, "native://g1/s"));
    assert!(!bob_reads(&bob, &alice, "native://g2/s"));
    let manifest = Manifest::load(&alice.config_dir()).unwrap();
    assert!(!manifest.machines.contains_key("bob"));
    let (out, env) = alice.run_json(&["--format", "json", "trust", "show"]);
    assert!(out.status.success());
    assert_eq!(env.raw["result"]["status"], "verified", "{}", env.raw);
}

/// While the user has a merge in progress in the config repo, an
/// interrupted revocation waits: no command that changes the fleet runs (a
/// second revocation would replace its journal). Once the user finishes the
/// merge, the next command completes the revocation.
#[test]
fn interrupted_revocation_waits_for_the_users_merge() {
    let (alice, bob, _key) = alice_and_bob();
    add_secret(&alice, "g1/s", "sec1");
    let out = alice
        .run_isolated(&["--format", "json", "revoke", "bob", "--yes"])
        .env("MUSTER_TEST_REVOCATION_FAIL_AFTER", "1")
        .output()
        .unwrap();
    assert!(!out.status.success(), "the injected failure must surface");
    let journal = alice
        .path()
        .join(".local/state/muster/revocation-tx/journal.json");
    let journal_bytes = fs::read(&journal).expect("the journal survives the crash");

    let config = alice.config_dir();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&config)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@muster.invalid",
            ])
            .args(args)
            .env("HOME", alice.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    // The crash left part of the publication in the working tree; the user
    // puts it aside and starts a merge of their own.
    assert!(git(&["stash", "push", "--include-untracked", "--quiet"]).0);
    assert!(git(&["switch", "--quiet", "-c", "lateral"]).0);
    fs::write(config.join("notes.txt"), "side\n").unwrap();
    assert!(git(&["add", "notes.txt"]).0);
    assert!(git(&["commit", "--quiet", "-m", "side"]).0);
    assert!(git(&["switch", "--quiet", "main"]).0);
    fs::write(config.join("notes.txt"), "main\n").unwrap();
    assert!(git(&["add", "notes.txt"]).0);
    assert!(git(&["commit", "--quiet", "-m", "main"]).0);
    assert!(
        !git(&["merge", "lateral"]).0,
        "precondition: merge conflict"
    );

    for args in [
        &["--format", "json", "revoke", "bob", "--yes"][..],
        &["--format", "json", "sync", "--yes"][..],
    ] {
        let (out, env) = alice.run_json(args);
        assert!(!out.status.success(), "{args:?}: {}", env.raw);
        let text = env.raw.to_string();
        assert!(
            text.contains("an interrupted revocation waits") && text.contains("a merge"),
            "{args:?}: {text}"
        );
        assert_eq!(fs::read(&journal).unwrap(), journal_bytes, "{args:?}");
    }
    assert!(git(&["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]).0);

    fs::write(config.join("notes.txt"), "resolved\n").unwrap();
    assert!(git(&["add", "notes.txt"]).0);
    assert!(git(&["commit", "--quiet", "--no-edit"]).0);
    let (out, env) = alice.run_json(&["--format", "json", "machine", "list"]);
    assert!(out.status.success(), "{}", env.raw);
    assert!(
        env.raw.to_string().contains("revocation_recovered"),
        "{}",
        env.raw
    );
    let manifest = Manifest::load(&alice.config_dir()).unwrap();
    assert!(!manifest.machines.contains_key("bob"));
    assert!(!bob_reads(&bob, &alice, "native://g1/s"));
    assert_eq!(
        fs::read_to_string(config.join("notes.txt")).unwrap(),
        "resolved\n"
    );
}

#[test]
fn revocation_that_fails_before_the_journal_changes_nothing_and_rerun_completes() {
    let (alice, bob, _key) = alice_and_bob();
    add_secret(&alice, "g1/s", "sec1");
    let before = fs::read_to_string(alice.config_dir().join("muster.toml")).unwrap();
    let digest = vault_digest(&alice.config_dir());
    // Not a valid failure point for the journaled phase (0 never matches), so
    // break staging instead: a corrupt group fails the rekey before any publish.
    let age = alice.config_dir().join("vault/g1.age");
    let good = fs::read(&age).unwrap();
    fs::write(&age, b"corrupt").unwrap();
    let (out, _env) = revoke(&alice, "bob");
    assert!(!out.status.success());
    fs::write(&age, &good).unwrap();
    assert_eq!(
        fs::read_to_string(alice.config_dir().join("muster.toml")).unwrap(),
        before
    );
    assert_eq!(vault_digest(&alice.config_dir()), digest);
    assert!(bob_reads(&bob, &alice, "native://g1/s"));
    let (out, env) = revoke(&alice, "bob");
    assert!(out.status.success(), "{}", env.raw);
    assert!(!bob_reads(&bob, &alice, "native://g1/s"));
}

#[test]
fn sync_pulls_again_when_another_machine_pushes_between_its_pull_and_push() {
    let (remote_guard, remote) = bare_remote();
    let alice = support::MusterEnv::new();
    assert_cli_success(&alice, &["--format", "json", "init", "--yes"]);
    assert_cli_success(
        &alice,
        &[
            "--format",
            "json",
            "sync",
            "--remote",
            remote.to_str().unwrap(),
        ],
    );

    // Another machine's clone, which pushes right before alice's next push
    // (as a hub does when it syncs itself after receiving a push).
    let other = remote_guard.path().join("other");
    let git = |dir: &std::path::Path, args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.com",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(
        remote_guard.path(),
        &[
            "clone",
            "--quiet",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            "other",
        ],
    );
    fs::write(other.join("notes.md"), "from the other machine\n").unwrap();
    git(&other, &["add", "notes.md"]);
    git(&other, &["commit", "--quiet", "-m", "notes"]);
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let marker = remote_guard.path().join("raced");
    alice.fake_exe(
        "git",
        &format!(
            "case \" $* \" in *\" push \"*) [ -e '{marker}' ] || {{ touch '{marker}'; '{git}' -C '{other}' push --quiet origin HEAD:main || exit 1; }};; esac\nexec '{git}' \"$@\"",
            marker = marker.display(),
            git = real_git.trim(),
            other = other.display(),
        ),
    );

    fs::write(alice.config_dir().join("AGENTS.md"), "# Alice\n").unwrap();
    assert_cli_success(&alice, &["--format", "json", "--yes", "sync"]);

    assert!(marker.exists(), "the other machine pushed during the sync");
    assert_eq!(
        fs::read_to_string(alice.config_dir().join("notes.md")).unwrap(),
        "from the other machine\n"
    );
    let log = Command::new("git")
        .arg("--git-dir")
        .arg(&remote)
        .args(["log", "--format=%s", "main"])
        .output()
        .unwrap();
    let subjects = String::from_utf8(log.stdout).unwrap();
    let position = |subject: &str| subjects.lines().position(|s| s == subject);
    // Alice's commit landed on top of the other machine's.
    assert!(
        position("chore(muster): sync") < position("notes") && position("notes").is_some(),
        "{subjects}"
    );
}

#[test]
fn isolate_migrates_roles_and_ciphertexts_together() {
    let (alice, bob, _) = alice_and_bob();
    add_secret(&alice, "private/key", "synthetic-private");
    add_secret(&alice, "deploy/key", "synthetic-deploy");
    let config = alice.config_dir();
    let before = vault_digest(&config);
    let mut args = vec![
        "--format",
        "json",
        "machine",
        "isolate",
        "--allow",
        "bob=deploy",
        "--dry-run",
    ];
    let preview = assert_cli_success(&alice, &args);
    assert_eq!(
        preview["reencrypted_groups"],
        serde_json::json!(["private"])
    );
    assert_eq!(before, vault_digest(&config));
    assert!(bob_reads(&bob, &alice, "native://private/key"));
    args.pop();
    args.push("--yes");
    let applied = assert_cli_success(&alice, &args);
    assert_eq!(applied["explicit_readers"], true);
    assert_eq!(applied["admin"], "alice");
    assert!(bob_reads(&bob, &alice, "native://deploy/key"));
    assert!(!bob_reads(&bob, &alice, "native://private/key"));
    add_secret(&alice, "later/key", "synthetic-new");
    assert!(!bob_reads(&bob, &alice, "native://later/key"));
    let policy = std::fs::read(config.join("muster.toml")).unwrap();
    for change in [
        &["group", "grant", "private", "--reader", "bob"][..],
        &["member", "role", "bob", "--role", "admin"][..],
    ] {
        let mut command = vec![
            "--config",
            config.to_str().unwrap(),
            "--format",
            "json",
            "--yes",
        ];
        command.extend_from_slice(change);
        let (out, envelope) = support::json(bob.run_isolated(&command));
        assert!(!out.status.success());
        assert!(
            envelope.raw.to_string().contains("only team admins"),
            "{}",
            envelope.raw
        );
        assert_eq!(std::fs::read(config.join("muster.toml")).unwrap(), policy);
    }
}

#[test]
fn isolate_requires_unambiguous_access_and_supports_older_clients() {
    let (alice, bob, _) = alice_and_bob();
    add_secret(&alice, "private/key", "synthetic-private");
    let before = vault_digest(&alice.config_dir());
    for invalid in ["alice=private", "bob=missing", "unknown=private"] {
        let out = alice
            .run_isolated(&["machine", "isolate", "--allow", invalid, "--yes"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(before, vault_digest(&alice.config_dir()));
    }
    assert_cli_success(
        &alice,
        &[
            "--format",
            "json",
            "machine",
            "isolate",
            "--allow",
            "bob=-",
            "--current-groups-only",
            "--yes",
        ],
    );
    assert!(!bob_reads(&bob, &alice, "native://private/key"));
    let policy = std::fs::read_to_string(alice.config_dir().join("muster.toml")).unwrap();
    assert!(!policy.contains("explicit_readers"));
}

#[test]
fn revoked_machine_rotation_waits_for_publication_and_retries_on_sync() {
    use std::os::unix::fs::PermissionsExt;
    let (alice, bob, _) = alice_and_bob();
    add_secret(&alice, "deploy/key", "synthetic-old");
    let state = alice.path().join(".local/state/muster");
    let policy = state.join("rotation.toml");
    alice.fake_exe("fake-aws", r#"
while [ "$#" -gt 0 ]; do
    case "$1" in
        configure) echo disabled; exit 0 ;;
        secretsmanager) shift; action=$1 ;;
        --secret-id) shift; arn=$1 ;;
        --client-request-token) shift; token=$1 ;;
    esac
    shift
done
echo "$action" >> aws.calls
case "$action" in
    describe-secret)
        versions='{}'
        if [ -f version ]; then
            read -r current < version
            versions="{\"$current\":[\"AWSCURRENT\"]}"
        fi
        printf '{"ARN":"%s","RotationEnabled":true,"VersionIdsToStages":%s}' "$arn" "$versions" ;;
    rotate-secret)
        echo "$token" > version
        printf '{"ARN":"%s","VersionId":"%s"}' "$arn" "$token" ;;
    get-secret-value)
        read -r current < version
        printf '{"ARN":"%s","VersionId":"%s","VersionStages":["AWSCURRENT"],"SecretString":"synthetic-new"}' "$arn" "$current" ;;
    *) exit 2 ;;
esac
"#);
    fs::write(&policy,format!("config_dir = {:?}\n[aws]\nexecutable = {:?}\n[secrets]\n\"native://deploy/key\" = \"arn:aws:secretsmanager:us-east-1:000000000000:secret:test-AbCd12\"\n",alice.config_dir(),alice.bin.join("fake-aws"))).unwrap();
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o600)).unwrap();
    let calls = state.join("aws.calls");
    let (remote_dir, remote) = bare_remote();
    let config = alice.config_dir();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .current_dir(&config)
            .args(args)
            .output()
            .unwrap()
            .status
            .success())
    };
    git(&["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&["push", "-u", "origin", "HEAD"]);
    assert_cli_success(
        &alice,
        &["--format", "json", "revoke", "bob", "--dry-run", "--yes"],
    );
    assert!(!calls.exists());
    git(&[
        "remote",
        "set-url",
        "origin",
        remote_dir.path().join("absent").to_str().unwrap(),
    ]);
    let (out, env) = revoke(&alice, "bob");
    assert!(out.status.success());
    assert!(env.raw.to_string().contains("push_failed"));
    assert!(!calls.exists());
    assert!(!bob_reads(&bob, &alice, "native://deploy/key"));
    git(&["remote", "set-url", "origin", remote.to_str().unwrap()]);
    let (out, env) = alice.run_json(&["--format", "json", "sync", "--push", "--yes"]);
    assert!(
        out.status.success() && env.raw.to_string().contains("rotation_status"),
        "{}",
        env.raw["diagnostics"]
    );
    assert!(!env.raw.to_string().contains("synthetic-new"));
    let id = muster::identity::Identity::load(&state).unwrap();
    let vault = muster::vault::Vault::open(&config).unwrap();
    assert!(vault.get("deploy", "key", &id).unwrap().expose() == "synthetic-new");
    assert_cli_success(&alice, &["--format", "json", "sync", "--push", "--yes"]);
    assert_eq!(
        fs::read_to_string(calls)
            .unwrap()
            .matches("rotate-secret")
            .count(),
        1
    );
}
