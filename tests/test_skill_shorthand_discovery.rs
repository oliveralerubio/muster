//! Integration tests for `muster skill add` shorthand, auto-discovery,
//! collision-free source IDs, single-skill root repos, and `--list`.
use crate::support;

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use support::{Envelope, MusterEnv};

const PDF_V1: &str =
    "---\nname: pdf\ndescription: Work with PDF files\nversion: 1.0.0\n---\nUse pdftotext.\n";
const PDF_V2: &str = "---\nname: pdf\ndescription: Work with PDF files\nversion: 2.0.0\n---\nUse pdftotext -layout.\n";
const TDD_V1: &str =
    "---\nname: tdd\ndescription: Test-driven development\nversion: 1.0.0\n---\nRed, green, refactor.\n";
const SOLO_V1: &str = "---\nname: solo-helper\ndescription: Single-skill repo\nversion: 1.0.0\n---\nSolo instructions v1.\n";
const SOLO_V2: &str = "---\nname: solo-helper\ndescription: Single-skill repo\nversion: 2.0.0\n---\nSolo instructions v2.\n";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=up@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path, files: &[(&str, &str)]) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "--quiet", "-b", "main"]);
    for (rel, content) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", "initial"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn commit_file(dir: &Path, rel: &str, content: &str, msg: &str) -> String {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

fn file_url(dir: &Path) -> String {
    format!("file://{}", dir.display())
}

fn json(env: &MusterEnv, args: &[&str]) -> (Output, Envelope) {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    env.run_json(&full)
}

fn ok(env: &MusterEnv, args: &[&str]) -> Value {
    let (out, envelope) = json(env, args);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    assert!(envelope.ok(), "{args:?}: {}", envelope.raw);
    envelope.result().clone()
}

fn fails(env: &MusterEnv, args: &[&str]) -> (i32, Envelope) {
    let (out, envelope) = json(env, args);
    assert!(
        !out.status.success(),
        "{args:?} must fail: {}",
        envelope.raw
    );
    assert!(!envelope.ok());
    (out.status.code().unwrap_or(-1), envelope)
}

fn initialized() -> MusterEnv {
    let env = MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    env
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{} must exist: {e}", path.display()))
}

#[test]
fn auto_discovers_skills_subdir_and_avoids_source_id_collisions() {
    let base = tempfile::TempDir::new().unwrap();
    let org_a = base.path().join("org-a/skills");
    let org_b = base.path().join("org-b/skills");
    init_repo(&org_a, &[("skills/pdf/SKILL.md", PDF_V1)]);
    init_repo(&org_b, &[("skills/tdd/SKILL.md", TDD_V1)]);

    let env = initialized();
    let res_a = ok(&env, &["skill", "add", "--url", &file_url(&org_a)]);
    assert_eq!(res_a["source"], "org-a-skills", "{res_a}");
    assert_eq!(res_a["path"], "skills", "{res_a}");

    // Second repo also ending in `/skills` succeeds without `--source-name` or `--path`.
    let res_b = ok(&env, &["skill", "add", "--url", &file_url(&org_b)]);
    assert_eq!(res_b["source"], "org-b-skills", "{res_b}");
    assert_eq!(res_b["path"], "skills", "{res_b}");

    let manifest = read(&env.config_dir().join("muster.toml"));
    assert!(manifest.contains("name = \"org-a-skills\""), "{manifest}");
    assert!(manifest.contains("name = \"org-b-skills\""), "{manifest}");
    assert!(manifest.contains("path = \"skills\""), "{manifest}");

    assert_eq!(read(&env.config_dir().join("skills/pdf/SKILL.md")), PDF_V1);
    assert_eq!(read(&env.config_dir().join("skills/tdd/SKILL.md")), TDD_V1);

    // Full lifecycle: upstream edit -> check -> update -> agents apply.
    commit_file(&org_a, "skills/pdf/SKILL.md", PDF_V2, "pdf v2");
    let checked = ok(&env, &["skill", "check"]);
    let pdf = checked["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "pdf")
        .unwrap();
    assert_eq!(pdf["status"], "update_available", "{checked}");

    ok(&env, &["skill", "update", "pdf", "--yes"]);
    assert_eq!(read(&env.config_dir().join("skills/pdf/SKILL.md")), PDF_V2);

    env.run(&["agents", "apply", "--agent", "claude", "--yes"])
        .assert()
        .code(0);
    assert_eq!(
        read(&env.path().join(".claude/skills/pdf/SKILL.md")),
        PDF_V2
    );
    assert_eq!(
        read(&env.path().join(".claude/skills/tdd/SKILL.md")),
        TDD_V1
    );
}

#[test]
fn auto_discovers_agents_skills_and_claude_skills_layouts() {
    let base = tempfile::TempDir::new().unwrap();
    let agents_repo = base.path().join("acme/agents-repo");
    let claude_repo = base.path().join("acme/claude-repo");
    init_repo(
        &agents_repo,
        &[(
            ".agents/skills/cross-skill/SKILL.md",
            "---\nname: cross-skill\ndescription: Cross-agent\nversion: 1.0.0\n---\nCross.\n",
        )],
    );
    init_repo(
        &claude_repo,
        &[(
            ".claude/skills/claude-only/SKILL.md",
            "---\nname: claude-only\ndescription: Claude layout\nversion: 1.0.0\n---\nClaude.\n",
        )],
    );

    let env = initialized();
    let r1 = ok(&env, &["skill", "add", "--url", &file_url(&agents_repo)]);
    assert_eq!(r1["path"], ".agents/skills", "{r1}");
    assert!(env
        .config_dir()
        .join("skills/cross-skill/SKILL.md")
        .is_file());

    let r2 = ok(&env, &["skill", "add", "--url", &file_url(&claude_repo)]);
    assert_eq!(r2["path"], ".claude/skills", "{r2}");
    assert!(env
        .config_dir()
        .join("skills/claude-only/SKILL.md")
        .is_file());

    let manifest = read(&env.config_dir().join("muster.toml"));
    assert!(manifest.contains("path = \".agents/skills\""), "{manifest}");
    assert!(manifest.contains("path = \".claude/skills\""), "{manifest}");

    // Both check and update cleanly via the recorded paths.
    let updated_md =
        "---\nname: cross-skill\ndescription: Cross-agent\nversion: 1.1.0\n---\nUpdated.\n";
    commit_file(
        &agents_repo,
        ".agents/skills/cross-skill/SKILL.md",
        updated_md,
        "bump",
    );
    ok(&env, &["skill", "update", "cross-skill", "--yes"]);
    assert_eq!(
        read(&env.config_dir().join("skills/cross-skill/SKILL.md")),
        updated_md
    );
}

#[test]
fn single_skill_root_repo_full_lifecycle() {
    let base = tempfile::TempDir::new().unwrap();
    let solo = base.path().join("acme/single-skill-repo");
    let head1 = init_repo(
        &solo,
        &[("SKILL.md", SOLO_V1), ("notes.md", "Helper notes v1.\n")],
    );

    let env = initialized();
    let added = ok(&env, &["skill", "add", "--url", &file_url(&solo)]);
    assert_eq!(added["source"], "acme-single-skill-repo", "{added}");
    assert_eq!(added["path"], "SKILL.md", "{added}");
    assert_eq!(added["commit"], head1, "{added}");
    assert_eq!(added["skills"][0]["name"], "solo-helper", "{added}");

    assert_eq!(
        read(&env.config_dir().join("skills/solo-helper/SKILL.md")),
        SOLO_V1
    );
    assert_eq!(
        read(&env.config_dir().join("skills/solo-helper/notes.md")),
        "Helper notes v1.\n"
    );

    let check1 = ok(&env, &["skill", "check", "solo-helper"]);
    assert_eq!(check1["skills"][0]["status"], "up_to_date", "{check1}");

    // Adding a `<name>/SKILL.md` subdirectory upstream must NOT hijack the
    // root `SKILL.md` subscription or delete `notes.md`.
    commit_file(
        &solo,
        "solo-helper/SKILL.md",
        "---\nname: solo-helper\ndescription: Decoy child\nversion: 9.9.9\n---\nDecoy.\n",
        "add child dir with same name",
    );
    ok(&env, &["skill", "update", "solo-helper", "--yes"]);
    assert_eq!(
        read(&env.config_dir().join("skills/solo-helper/SKILL.md")),
        SOLO_V1
    );
    assert_eq!(
        read(&env.config_dir().join("skills/solo-helper/notes.md")),
        "Helper notes v1.\n"
    );

    // Edit upstream root SKILL.md and companion file, verify check + update + apply.
    commit_file(&solo, "SKILL.md", SOLO_V2, "solo v2");
    let head2 = commit_file(&solo, "extra.md", "Extra file.\n", "add extra");

    let check2 = ok(&env, &["skill", "check", "solo-helper"]);
    assert_eq!(
        check2["skills"][0]["status"], "update_available",
        "{check2}"
    );

    let updated = ok(&env, &["skill", "update", "solo-helper", "--yes"]);
    assert_eq!(updated["updated"][0]["commit"], head2, "{updated}");
    assert_eq!(
        read(&env.config_dir().join("skills/solo-helper/SKILL.md")),
        SOLO_V2
    );
    assert_eq!(
        read(&env.config_dir().join("skills/solo-helper/extra.md")),
        "Extra file.\n"
    );

    env.run(&["agents", "apply", "--agent", "claude", "--yes"])
        .assert()
        .code(0);
    assert_eq!(
        read(&env.path().join(".claude/skills/solo-helper/SKILL.md")),
        SOLO_V2
    );
}

#[test]
fn multiple_standard_roots_prefers_priority_order_and_emits_info_diagnostic() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = base.path().join("acme/multi-layout");
    init_repo(
        &repo,
        &[
            ("skills/pdf/SKILL.md", PDF_V1),
            (".claude/skills/tdd/SKILL.md", TDD_V1),
        ],
    );

    let env = initialized();
    let (out, env_json) = json(&env, &["skill", "add", "--url", &file_url(&repo)]);
    assert!(out.status.success(), "{}", env_json.raw);
    assert_eq!(env_json.result()["path"], "skills");
    assert!(
        env_json
            .diagnostics()
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "skill_path_selected" && d["severity"] == "info"),
        "{}",
        env_json.raw
    );
    assert!(env.config_dir().join("skills/pdf/SKILL.md").is_file());
    assert!(!env.config_dir().join("skills/tdd").exists());
}

#[test]
fn list_previews_skills_in_json_and_text_without_mutating_repo() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = base.path().join("anthropics/skills");
    let head = init_repo(
        &repo,
        &[
            ("skills/pdf/SKILL.md", PDF_V1),
            (
                "skills/legacy/SKILL.md",
                "---\nname: legacy\ndescription: Old tool\nversion: 0.9.0\ndeprecated: use pdf\n---\nOld.\n",
            ),
        ],
    );

    let env = initialized();
    let manifest_before = read(&env.config_dir().join("muster.toml"));
    let lock_path = env.config_dir().join("skills.lock");
    assert!(!lock_path.exists());

    // JSON output
    let listed = ok(&env, &["skill", "add", "--url", &file_url(&repo), "--list"]);
    assert_eq!(listed["source"], "anthropics-skills", "{listed}");
    assert_eq!(listed["url"], file_url(&repo), "{listed}");
    assert_eq!(listed["path"], "skills", "{listed}");
    assert_eq!(listed["commit"], head, "{listed}");
    let skills = listed["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 2, "{listed}");
    assert_eq!(skills[0]["name"], "legacy");
    assert_eq!(skills[0]["description"], "Old tool");
    assert_eq!(skills[0]["version"], "0.9.0");
    assert_eq!(skills[0]["deprecated"], "use pdf");
    assert_eq!(skills[1]["name"], "pdf");
    assert_eq!(skills[1]["description"], "Work with PDF files");
    assert_eq!(skills[1]["version"], "1.0.0");
    assert!(skills[1]["deprecated"].is_null());

    // Text output
    let text_out = env
        .run(&["skill", "add", "--url", &file_url(&repo), "--list"])
        .output()
        .unwrap();
    assert!(text_out.status.success());
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(stdout.contains("anthropics-skills"), "{stdout}");
    assert!(stdout.contains("pdf"), "{stdout}");
    assert!(stdout.contains("Work with PDF files"), "{stdout}");
    assert!(stdout.contains("deprecated: use pdf"), "{stdout}");

    // Nothing mutated (including the shared skill-sources cache)
    assert_eq!(read(&env.config_dir().join("muster.toml")), manifest_before);
    assert!(!lock_path.exists());
    assert!(!env.config_dir().join("skills").exists());
    assert!(!env.path().join(".cache/muster/skill-sources").exists());
}

#[test]
fn named_skill_in_lower_priority_root_is_discovered_when_requested() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = base.path().join("acme/multi-layout");
    init_repo(
        &repo,
        &[
            ("skills/pdf/SKILL.md", PDF_V1),
            (".claude/skills/tdd/SKILL.md", TDD_V1),
        ],
    );

    let env = initialized();
    let res = ok(
        &env,
        &[
            "skill",
            "add",
            "--url",
            &file_url(&repo),
            "--include",
            "tdd",
        ],
    );
    assert_eq!(res["path"], ".claude/skills", "{res}");
    assert_eq!(res["skills"][0]["name"], "tdd", "{res}");
    assert!(env.config_dir().join("skills/tdd/SKILL.md").is_file());
    assert!(!env.config_dir().join("skills/pdf").exists());
    let manifest = read(&env.config_dir().join("muster.toml"));
    assert!(manifest.contains("path = \".claude/skills\""), "{manifest}");
}

#[test]
fn list_does_not_trigger_cloud_pull_recovery() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = base.path().join("anthropics/skills");
    init_repo(&repo, &[("skills/pdf/SKILL.md", PDF_V1)]);

    let env = initialized();
    let manifest_before = read(&env.config_dir().join("muster.toml"));
    let journal = env
        .path()
        .join(".local/state/muster/cloud/pull-journal.json");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, r#"{"corrupt_sentinel": true}"#).unwrap();

    let listed = ok(&env, &["skill", "add", "--url", &file_url(&repo), "--list"]);
    assert_eq!(listed["skills"][0]["name"], "pdf");
    // The interrupted Cloud pull journal and config repo are untouched.
    assert!(journal.is_file());
    assert_eq!(read(&env.config_dir().join("muster.toml")), manifest_before);
}

#[test]
fn list_handles_binary_attachments_utf8_paths_and_absolute_local_paths() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = base.path().join("caféabc");
    init_repo(&repo, &[("skills/pdf/SKILL.md", PDF_V1)]);
    // Add a non-UTF-8 binary attachment inside the skill directory.
    std::fs::write(
        repo.join("skills/pdf/diagram.png"),
        [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00],
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "--quiet", "-m", "add binary"]);

    let env = initialized();
    // 1. UTF-8 URL + binary attachment in `--list` succeeds without panicking.
    let listed = ok(&env, &["skill", "add", "--url", &file_url(&repo), "--list"]);
    assert_eq!(listed["skills"][0]["name"], "pdf", "{listed}");
    assert_eq!(
        listed["skills"][0]["description"], "Work with PDF files",
        "{listed}"
    );

    // 2. Absolute local filesystem path works in `--url`.
    let abs_path = repo.to_str().unwrap();
    let listed_abs = ok(&env, &["skill", "add", "--url", abs_path, "--list"]);
    assert_eq!(listed_abs["skills"][0]["name"], "pdf", "{listed_abs}");
}

#[test]
fn rejects_invalid_shorthand_and_conflicting_flags() {
    let env = initialized();

    // Passing both positional shorthand/name and --url fails with exit 2.
    let (code, _) = fails(
        &env,
        &[
            "skill",
            "add",
            "owner/repo",
            "--url",
            "https://example.com/a/b.git",
        ],
    );
    assert_eq!(code, 2);

    // `--list` on a local own skill name fails with exit 2.
    let (code, _) = fails(&env, &["skill", "add", "my-local-skill", "--list"]);
    assert_eq!(code, 2);

    // Invalid shorthand forms fail with exit 2.
    for bad in [
        "../evil",
        "owner/repo@../bad",
        "a/b/c",
        "https://github.com/a/b",
    ] {
        let (code, _) = fails(&env, &["skill", "add", bad]);
        assert_eq!(code, 2, "{bad} must fail with exit 2");
    }
    let (code, _) = fails(&env, &["skill", "add", "--", "-flag/repo"]);
    assert_eq!(code, 2);

    // Combining @skill with --include fails with exit 2.
    let (code, _) = fails(
        &env,
        &["skill", "add", "owner/repo@pdf", "--include", "xlsx"],
    );
    assert_eq!(code, 2);
}

#[test]
fn list_works_for_non_admin_team_member() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = base.path().join("anthropics/skills");
    init_repo(&repo, &[("skills/pdf/SKILL.md", PDF_V1)]);

    let owner = MusterEnv::new();
    let config = owner.config_dir();
    let config_str = config.to_str().unwrap();
    owner
        .run(&[
            "--config",
            config_str,
            "init",
            "--yes",
            "--machine",
            "owner-laptop",
        ])
        .assert()
        .success();
    owner
        .run(&[
            "--config", config_str, "member", "add", "bob", "--role", "member",
        ])
        .assert()
        .success();
    owner
        .run(&["--config", config_str, "member", "approve", "bob", "--yes"])
        .assert()
        .success();

    let bob = MusterEnv::new();
    bob.run(&["--config", config_str, "enroll", "--name", "bob-laptop"])
        .assert()
        .success();
    owner
        .run(&[
            "--config",
            config_str,
            "approve",
            "bob-laptop",
            "--member",
            "bob",
            "--yes",
        ])
        .assert()
        .success();

    let (out, envelope) = bob.run_json(&[
        "--format",
        "json",
        "--config",
        config_str,
        "skill",
        "add",
        "--url",
        &file_url(&repo),
        "--list",
    ]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["skills"][0]["name"], "pdf");
}
