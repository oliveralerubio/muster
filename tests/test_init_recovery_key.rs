use crate::support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{Envelope, MusterEnv};

const RECOVERY_PREFIX: &str = "AGE-SECRET-KEY-";

fn state_dir(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state").join("muster")
}

fn default_recovery_key_path(env: &MusterEnv) -> PathBuf {
    state_dir(env).join("recovery.key")
}

fn file_mode(path: &Path) -> u32 {
    std::fs::metadata(path)
        .expect("file metadata")
        .permissions()
        .mode()
        & 0o777
}

fn assert_valid_recovery_key_file(path: &Path) {
    assert!(
        path.is_file(),
        "recovery key file must exist: {}",
        path.display()
    );
    assert_eq!(
        file_mode(path),
        0o600,
        "recovery key file must have mode 0600: {}",
        path.display()
    );
    let content = std::fs::read_to_string(path).expect("read recovery key file");
    let trimmed = content.trim();
    assert!(
        content.starts_with(RECOVERY_PREFIX),
        "recovery key file content must start with {RECOVERY_PREFIX}"
    );
    assert_eq!(
        trimmed.len(),
        "AGE-SECRET-KEY-1".len() + 58,
        "recovery key file must contain a single age x25519 secret key"
    );
    assert_eq!(
        trimmed.lines().count(),
        1,
        "recovery key file must contain only the key"
    );
}

fn assert_no_key_in_output(output: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains(RECOVERY_PREFIX),
        "stdout must not contain a recovery key"
    );
    assert!(
        !stderr.contains(RECOVERY_PREFIX),
        "stderr must not contain a recovery key"
    );
}

fn diag_by_code<'a>(envelope: &'a Envelope, code: &str) -> Option<&'a Value> {
    envelope
        .diagnostics()
        .as_array()
        .expect("diagnostics array")
        .iter()
        .find(|d| d["code"] == code)
}

#[test]
fn agent_env_saves_recovery_key_to_file_and_hides_from_json_output() {
    let env = MusterEnv::new();
    let mut cmd = env.run(&["--format", "json", "init", "--yes"]);
    cmd.env("CLAUDECODE", "1");
    let (output, envelope) = support::json(cmd);

    assert!(output.status.success(), "init must exit 0");
    assert!(envelope.ok(), "envelope must be ok");
    assert_no_key_in_output(&output);

    let result = envelope.result();
    assert!(
        result["recovery_key"].is_null(),
        "result.recovery_key must be null when an agent runs init"
    );

    let expected_path = default_recovery_key_path(&env);
    let reported_path = result["recovery_key_file"]
        .as_str()
        .expect("result.recovery_key_file must be a string");
    assert!(
        Path::new(reported_path).is_absolute(),
        "result.recovery_key_file must be an absolute path: {reported_path}"
    );
    assert_eq!(Path::new(reported_path), expected_path.as_path());
    assert_valid_recovery_key_file(&expected_path);

    let saved_diag = diag_by_code(&envelope, "recovery_key_saved_to_file")
        .expect("recovery_key_saved_to_file diagnostic must be emitted");
    assert_eq!(saved_diag["severity"], "warning");
    assert_eq!(saved_diag["path"], reported_path);
    let suggestion = saved_diag["suggestion"]
        .as_str()
        .expect("recovery_key_saved_to_file must have a suggestion");
    assert!(
        !suggestion.trim().is_empty(),
        "suggestion must be non-empty"
    );
    assert!(
        suggestion.to_ascii_lowercase().contains("offline"),
        "suggestion must instruct moving the key offline: {suggestion}"
    );
    assert!(
        suggestion.to_ascii_lowercase().contains("delete"),
        "suggestion must instruct deleting the file: {suggestion}"
    );

    let guide = diag_by_code(&envelope, "recovery_key_guide")
        .expect("recovery_key_guide diagnostic must be emitted");
    assert!(
        guide["message"]
            .as_str()
            .is_some_and(|m| m.contains(reported_path)),
        "recovery_key_guide must mention the file path: {guide}"
    );

    let history_path = state_dir(&env).join("history.jsonl");
    if history_path.exists() {
        let history = std::fs::read_to_string(&history_path).expect("read history");
        assert!(
            !history.contains(RECOVERY_PREFIX),
            "history.jsonl must never contain a recovery key"
        );
    }
}

#[test]
fn agent_env_text_format_and_all_agent_signals_never_emit_key() {
    let signals = [
        ("CLAUDECODE", "1"),
        ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ("CODEX_THREAD_ID", "t"),
        ("OPENCODE_SESSION_ID", "s"),
        ("ANTIGRAVITY_AGENT", "1"),
        ("PI_CODING_AGENT", "1"),
        ("AI_AGENT", "opencode"),
    ];

    for (var, value) in signals {
        let env = MusterEnv::new();
        let mut cmd = env.run(&["--format", "text", "init", "--yes"]);
        cmd.env(var, value);
        let output = cmd.output().expect("run muster init");
        assert!(
            output.status.success(),
            "init --format text with {var}={value} must exit 0"
        );
        assert_no_key_in_output(&output);

        let key_path = default_recovery_key_path(&env);
        assert_valid_recovery_key_file(&key_path);

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("recovery_key_saved_to_file"),
            "text mode stderr must include recovery_key_saved_to_file for {var}={value}"
        );
    }
}

#[test]
fn no_agent_and_no_flag_keeps_returning_key_in_json_without_file() {
    let env = MusterEnv::new();
    let (output, envelope) = env.run_json(&["--format", "json", "init", "--yes"]);

    assert!(output.status.success(), "init must exit 0");
    assert!(envelope.ok());

    let key = envelope.result()["recovery_key"]
        .as_str()
        .expect("result.recovery_key must be a string when no agent is detected");
    assert!(
        key.starts_with(RECOVERY_PREFIX),
        "result.recovery_key must start with {RECOVERY_PREFIX}"
    );
    assert!(
        envelope.result()["recovery_key_file"].is_null(),
        "result.recovery_key_file must be null when no file was written"
    );
    assert!(
        !default_recovery_key_path(&env).exists(),
        "default recovery.key must not be created when no agent is detected"
    );
    assert!(
        diag_by_code(&envelope, "recovery_key_saved_to_file").is_none(),
        "recovery_key_saved_to_file must not be emitted when no file was written"
    );
}

#[test]
fn explicit_recovery_key_file_writes_file_mode_600_and_refuses_overwrite() {
    let env = MusterEnv::new();
    let target = env.path().join("custom/key.txt");
    let target_str = target.to_str().expect("utf-8 path");

    let (output, envelope) = env.run_json(&[
        "--format",
        "json",
        "init",
        "--yes",
        "--recovery-key-file",
        target_str,
    ]);
    assert!(
        output.status.success(),
        "init --recovery-key-file must exit 0"
    );
    assert!(envelope.ok());
    assert_no_key_in_output(&output);
    assert!(
        envelope.result()["recovery_key"].is_null(),
        "result.recovery_key must be null when --recovery-key-file is used"
    );
    assert_eq!(envelope.result()["recovery_key_file"], target_str);
    assert_valid_recovery_key_file(&target);
    assert!(
        !default_recovery_key_path(&env).exists(),
        "explicit --recovery-key-file must not also create default recovery.key"
    );
    let guide =
        diag_by_code(&envelope, "recovery_key_guide").expect("recovery_key_guide must be emitted");
    assert!(
        guide["message"]
            .as_str()
            .is_some_and(|m| m.contains(target_str)),
        "recovery_key_guide must mention the explicit file path"
    );

    // Existing file: must exit 2, leave the file untouched, and leave the fleet uninitialised.
    let env2 = MusterEnv::new();
    let existing = env2.path().join("already-here.txt");
    std::fs::write(&existing, "existing-sentinel\n").expect("write existing file");
    let existing_str = existing.to_str().expect("utf-8 path");

    let (out2, env2_res) = env2.run_json(&[
        "--format",
        "json",
        "init",
        "--yes",
        "--recovery-key-file",
        existing_str,
    ]);
    assert_eq!(
        out2.status.code(),
        Some(2),
        "existing --recovery-key-file must fail with usage exit code 2"
    );
    assert!(!env2_res.ok());
    assert_eq!(
        std::fs::read_to_string(&existing).expect("read existing file"),
        "existing-sentinel\n",
        "existing file must be untouched"
    );
    assert!(
        !env2.config_dir().join("muster.toml").exists(),
        "fleet must remain uninitialised"
    );
    assert!(
        !state_dir(&env2).join("identity.txt").exists(),
        "machine identity must not be created"
    );
}

#[test]
fn relative_recovery_key_file_returns_absolute_path() {
    let env = MusterEnv::new();
    let workdir = env.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");

    let mut cmd = env.run(&[
        "--format",
        "json",
        "init",
        "--yes",
        "--recovery-key-file",
        "sub/recovery.key",
    ]);
    cmd.current_dir(&workdir);
    let (output, envelope) = support::json(cmd);

    assert!(output.status.success(), "relative path init must exit 0");
    assert_no_key_in_output(&output);
    let reported = envelope.result()["recovery_key_file"]
        .as_str()
        .expect("recovery_key_file string");
    let reported_path = Path::new(reported);
    assert!(
        reported_path.is_absolute(),
        "reported path must be absolute: {reported}"
    );
    assert_eq!(reported_path, workdir.join("sub/recovery.key"));
    assert_valid_recovery_key_file(reported_path);
}

#[test]
fn doctor_warns_recovery_key_on_disk_until_deleted() {
    let env = MusterEnv::new();
    let mut cmd = env.run(&["--format", "json", "init", "--yes"]);
    cmd.env("CLAUDECODE", "1");
    let (init_out, _) = support::json(cmd);
    assert!(init_out.status.success());

    let key_path = default_recovery_key_path(&env);
    assert!(key_path.is_file());

    let (doc_out, doc_env) = env.run_json(&["--format", "json", "doctor", "--offline"]);
    assert!(doc_out.status.success(), "doctor with warning must exit 0");
    let warn = diag_by_code(&doc_env, "recovery_key_on_disk")
        .expect("doctor must emit recovery_key_on_disk while default file exists");
    assert_eq!(warn["severity"], "warning");
    assert_eq!(warn["path"], key_path.to_str().unwrap());
    let suggestion = warn["suggestion"]
        .as_str()
        .expect("recovery_key_on_disk must have a suggestion");
    assert!(!suggestion.trim().is_empty());
    assert!(suggestion.to_ascii_lowercase().contains("offline"));
    assert!(suggestion.to_ascii_lowercase().contains("delete"));

    std::fs::remove_file(&key_path).expect("delete recovery key file");

    let (doc_out2, doc_env2) = env.run_json(&["--format", "json", "doctor", "--offline"]);
    assert!(doc_out2.status.success());
    assert!(
        diag_by_code(&doc_env2, "recovery_key_on_disk").is_none(),
        "doctor must not emit recovery_key_on_disk after the file is deleted"
    );
}

#[test]
fn saved_recovery_key_works_with_recovery_key_stdin() {
    let env = MusterEnv::new();
    let mut init_cmd = env.run(&["--format", "json", "init", "--yes"]);
    init_cmd.env("CLAUDECODE", "1");
    let (init_out, init_env) = support::json(init_cmd);
    assert!(init_out.status.success());
    assert!(init_env.ok());

    let key_path = init_env.result()["recovery_key_file"]
        .as_str()
        .expect("recovery_key_file");
    let key_bytes = std::fs::read(key_path).expect("read saved recovery key");

    let (enroll_out, enroll_env) = env.run_json(&["--format", "json", "enroll", "--name", "bob"]);
    assert!(enroll_out.status.success());
    assert!(enroll_env.ok());

    let mut approve_cmd = env.run(&[
        "--format",
        "json",
        "approve",
        "bob",
        "--recovery-key-stdin",
        "--yes",
    ]);
    approve_cmd.write_stdin(key_bytes);
    let (approve_out, approve_env) = support::json(approve_cmd);
    assert!(
        approve_out.status.success(),
        "approve with saved recovery key via stdin must succeed"
    );
    assert!(approve_env.ok());
}

#[test]
fn second_init_and_uninstall_preserve_recovery_key_file() {
    let env = MusterEnv::new();
    let mut init_cmd = env.run(&["--format", "json", "init", "--yes"]);
    init_cmd.env("CLAUDECODE", "1");
    let (init_out, _) = support::json(init_cmd);
    assert!(init_out.status.success());

    let key_path = default_recovery_key_path(&env);
    let original_bytes = std::fs::read(&key_path).expect("read original key");

    // A second init against another config dir must refuse and never overwrite recovery.key.
    let other_cfg = env.path().join("other-config");
    let mut second = env.run(&[
        "--format",
        "json",
        "--config",
        other_cfg.to_str().unwrap(),
        "init",
        "--yes",
    ]);
    second.env("CLAUDECODE", "1");
    let (second_out, second_env) = support::json(second);
    assert_eq!(second_out.status.code(), Some(1));
    assert!(!second_env.ok());
    assert_eq!(
        std::fs::read(&key_path).expect("read key after refused init"),
        original_bytes,
        "refused second init must leave recovery.key untouched"
    );

    // Uninstall must preserve recovery.key instead of silently deleting it.
    let (un_out, un_env) = env.run_json(&["--format", "json", "uninstall", "--yes"]);
    assert!(un_out.status.success(), "uninstall must exit 0");
    assert!(un_env.ok());
    assert!(key_path.is_file(), "uninstall must not delete recovery.key");
    assert_eq!(
        std::fs::read(&key_path).expect("read key after uninstall"),
        original_bytes,
        "uninstall must leave recovery.key contents untouched"
    );
    assert!(
        !state_dir(&env).join("identity.txt").exists(),
        "uninstall must still remove identity.txt"
    );
    assert_eq!(
        un_env.result()["kept"]["recovery_key_file"],
        key_path.to_str().unwrap()
    );
    assert!(
        diag_by_code(&un_env, "recovery_key_on_disk").is_some(),
        "uninstall must warn that recovery.key remains on disk"
    );

    // Even after uninstall, init must refuse while recovery.key is still in state_dir.
    std::fs::remove_dir_all(env.config_dir()).expect("remove config dir");
    let mut after_un = env.run(&["--format", "json", "init", "--yes"]);
    after_un.env("CLAUDECODE", "1");
    let (after_out, _) = support::json(after_un);
    assert_eq!(
        after_out.status.code(),
        Some(1),
        "init must refuse while recovery.key remains in state_dir"
    );
    assert_eq!(
        std::fs::read(&key_path).expect("read key after post-uninstall init"),
        original_bytes
    );

    // Once the user deletes recovery.key, init works again.
    std::fs::remove_file(&key_path).expect("user removes recovery.key");
    let mut fresh = env.run(&["--format", "json", "init", "--yes"]);
    fresh.env("CLAUDECODE", "1");
    let (fresh_out, fresh_env) = support::json(fresh);
    assert!(fresh_out.status.success());
    assert!(fresh_env.ok());
    assert_valid_recovery_key_file(&key_path);
}

#[test]
fn explicit_recovery_key_file_rejects_config_repo_and_reserved_state_paths() {
    let cases = [
        "config_file",
        "config_manifest",
        "config_parent_traversal",
        "state_identity",
        "state_sync_status",
        "state_arbitrary_file",
    ];
    for case in cases {
        let env = MusterEnv::new();
        let target = match case {
            "config_file" => env.config_dir().join("recovery.key"),
            "config_manifest" => env.config_dir().join("muster.toml"),
            "config_parent_traversal" => env.config_dir().join("../muster/recovery.key"),
            "state_identity" => state_dir(&env).join("identity.txt"),
            "state_sync_status" => state_dir(&env).join("sync-status.json"),
            "state_arbitrary_file" => state_dir(&env).join("custom.key"),
            _ => unreachable!(),
        };
        let target_str = target.to_str().expect("utf-8 path");
        let (out, res) = env.run_json(&[
            "--format",
            "json",
            "init",
            "--yes",
            "--recovery-key-file",
            target_str,
        ]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{case}: must fail with usage error exit 2"
        );
        assert!(!res.ok());
        assert!(
            !env.config_dir().join("muster.toml").exists(),
            "{case}: fleet must remain uninitialised"
        );
        assert!(
            !state_dir(&env).join("identity.txt").exists(),
            "{case}: machine identity must not be created"
        );
    }
}

#[test]
fn explicit_recovery_key_file_preserves_trailing_spaces() {
    let env = MusterEnv::new();
    let target = env.path().join("backup.key ");
    let trimmed = env.path().join("backup.key");
    let target_str = target.to_str().expect("utf-8 path");

    let (output, envelope) = env.run_json(&[
        "--format",
        "json",
        "init",
        "--yes",
        "--recovery-key-file",
        target_str,
    ]);
    assert!(
        output.status.success(),
        "trailing space filename must exit 0"
    );
    assert_no_key_in_output(&output);
    assert_eq!(envelope.result()["recovery_key_file"], target_str);
    assert_valid_recovery_key_file(&target);
    assert!(
        !trimmed.exists(),
        "trimmed filename must not be created instead of requested path"
    );
}

#[test]
fn failed_git_commit_keeps_recovery_key_file() {
    let env = MusterEnv::new();
    let hooks_dir = env.path().join("hooks");
    std::fs::create_dir_all(&hooks_dir).expect("hooks dir");
    let pre_commit = hooks_dir.join("pre-commit");
    std::fs::write(&pre_commit, "#!/bin/sh\nexit 1\n").expect("write hook");
    std::fs::set_permissions(&pre_commit, std::fs::Permissions::from_mode(0o755))
        .expect("chmod hook");

    let gitconfig = env.path().join(".gitconfig");
    std::fs::write(
        &gitconfig,
        format!(
            "[user]\n\tname = Test\n\temail = test@localhost\n[core]\n\thooksPath = {}\n",
            hooks_dir.display()
        ),
    )
    .expect("write gitconfig");

    let mut cmd = env.run(&["--format", "json", "init", "--yes"]);
    cmd.env("CLAUDECODE", "1");
    let (output, envelope) = support::json(cmd);
    assert!(
        !output.status.success(),
        "failing pre-commit hook must cause init to fail"
    );
    assert!(!envelope.ok());
    assert!(
        env.config_dir().join("muster.toml").is_file(),
        "manifest was already written before commit"
    );
    assert_valid_recovery_key_file(&default_recovery_key_path(&env));
}

#[test]
fn uninstall_refuses_symlinked_state_dir_and_preserves_target_files() {
    let env = MusterEnv::new();
    let real_target = env.path().join("external-state");
    std::fs::create_dir_all(&real_target).expect("create external state dir");
    std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o700))
        .expect("chmod external state dir");
    std::os::unix::fs::symlink(&real_target, state_dir(&env)).expect("symlink state dir");

    let mut init_cmd = env.run(&["--format", "json", "init", "--yes"]);
    init_cmd.env("CLAUDECODE", "1");
    let (init_out, _) = support::json(init_cmd);
    assert!(init_out.status.success());

    let unrelated = real_target.join("unrelated.txt");
    std::fs::write(&unrelated, "keep-unrelated\n").expect("write unrelated file");

    let (un_out, un_env) = env.run_json(&["--format", "json", "uninstall", "--yes"]);
    assert_eq!(
        un_out.status.code(),
        Some(1),
        "uninstall must refuse symlinked state_dir"
    );
    assert!(!un_env.ok());
    assert_eq!(
        std::fs::read_to_string(&unrelated).expect("read unrelated file"),
        "keep-unrelated\n",
        "unrelated file in symlink target must not be deleted"
    );
    assert_valid_recovery_key_file(&real_target.join("recovery.key"));
}

#[test]
fn doctor_fix_does_not_chmod_symlink_target_of_recovery_key() {
    let env = MusterEnv::new();
    let (init_out, _) = env.run_json(&["--format", "json", "init", "--yes"]);
    assert!(init_out.status.success());

    let unrelated = env.path().join("unrelated-target.txt");
    std::fs::write(&unrelated, "not-a-key\n").expect("write unrelated");
    std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o644))
        .expect("chmod unrelated");
    std::os::unix::fs::symlink(&unrelated, default_recovery_key_path(&env))
        .expect("symlink recovery.key");

    let (doc_out, doc_env) = env.run_json(&["--format", "json", "doctor", "--offline", "--fix"]);
    assert!(doc_out.status.success(), "{}", doc_env.raw);
    assert!(
        diag_by_code(&doc_env, "recovery_key_on_disk").is_some(),
        "doctor must still warn on recovery.key entry"
    );
    assert_eq!(
        file_mode(&unrelated),
        0o644,
        "doctor --fix must not chmod symlink target of recovery.key"
    );
}

#[test]
fn explicit_recovery_key_file_rejects_symlink_plus_parent_traversal_into_config_repo() {
    let env = MusterEnv::new();
    let real_child = env.path().join("real/child");
    std::fs::create_dir_all(&real_child).expect("create real/child");
    let link = env.path().join("link");
    std::os::unix::fs::symlink(&real_child, &link).expect("create symlink");

    // `real/fresh` does not exist yet; `--config link/../fresh/muster` resolves
    // through `link` to `real/fresh/muster`.
    let config_via_symlink = link.join("../fresh/muster");
    let target_in_real_config = env.path().join("real/fresh/muster/backup.key");

    let (out, res) = env.run_json(&[
        "--format",
        "json",
        "--config",
        config_via_symlink.to_str().unwrap(),
        "init",
        "--yes",
        "--recovery-key-file",
        target_in_real_config.to_str().unwrap(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "symlink + .. resolving into config repo must fail with usage exit 2"
    );
    assert!(!res.ok());
    assert!(
        !target_in_real_config.exists(),
        "key file must not be created inside config repo"
    );
    assert!(
        !env.path().join("real/fresh/muster/muster.toml").exists(),
        "fleet must remain uninitialised"
    );
}
