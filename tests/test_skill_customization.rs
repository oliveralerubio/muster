//! Skill customization overlays: stitched on top at render time while the
//! vendored files, their pin and upstream updates stay clean.
use crate::support;

use std::path::Path;
use std::process::Command;
use support::MusterEnv;

const BASE: &str = "---\nname: foo\ndescription: Foo skill\n---\n## Base\nUpstream instructions.\n";
const BASE_V2: &str =
    "---\nname: foo\ndescription: Foo skill\n---\n## Base v2\nUpdated upstream instructions.\n";
const TEAM_RULES: &str = "## Team Rules\nUse strict mode.";

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Up",
            "-c",
            "user.email=up@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn upstream(text: &str) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    publish(dir.path(), text);
    dir
}

fn publish(dir: &Path, text: &str) {
    std::fs::create_dir_all(dir.join("skills/foo")).unwrap();
    std::fs::write(dir.join("skills/foo/SKILL.md"), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", "publish"]);
}

/// Initialized config with `foo` subscribed from a local upstream.
fn subscribed(extra_manifest: &str) -> (MusterEnv, tempfile::TempDir) {
    let env = MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let up = upstream(BASE);
    let url = format!("file://{}", up.path().display());
    env.run(&[
        "skill",
        "add",
        "--url",
        &url,
        "--ref",
        "main",
        "--path",
        "skills",
        "--include",
        "foo",
        "--source-name",
        "up",
        "--yes",
    ])
    .assert()
    .success();
    if !extra_manifest.is_empty() {
        let path = env.config_dir().join("muster.toml");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(extra_manifest);
        std::fs::write(&path, text).unwrap();
        // `agents apply` verifies the signed fleet state: sign the hand edit.
        env.run(&["trust", "resign", "--yes"]).assert().success();
    }
    (env, up)
}

fn rendered(env: &MusterEnv) -> String {
    env.run(&["agents", "apply", "--agent", "claude", "--yes"])
        .assert()
        .success();
    std::fs::read_to_string(env.path().join(".claude/skills/foo/SKILL.md")).unwrap()
}

#[test]
fn file_overlay_is_stitched_after_a_divider() {
    let (env, _up) = subscribed("");
    let dir = env.config_dir().join("skill-overlays/foo");
    std::fs::create_dir_all(dir.join("references")).unwrap();
    std::fs::write(dir.join("SKILL.append.md"), TEAM_RULES).unwrap();
    std::fs::write(dir.join("references/custom.md"), "extra\n").unwrap();
    let md = rendered(&env);
    assert!(md.contains("Upstream instructions."), "{md}");
    assert!(md.contains(TEAM_RULES), "{md}");
    assert!(md.contains("\n---\n"), "{md}");
    assert!(md.find("Upstream").unwrap() < md.find("Team Rules").unwrap());
    let extra = std::fs::read_to_string(env.path().join(".claude/skills/foo/references/custom.md"));
    assert_eq!(extra.unwrap(), "extra\n");
    // The vendored copy and its pin are untouched.
    let vendored = std::fs::read_to_string(env.config_dir().join("skills/foo/SKILL.md")).unwrap();
    assert_eq!(vendored, BASE);
}

#[test]
fn manifest_overlay_is_stitched_and_reported() {
    let (env, _up) =
        subscribed("\n[agents.skills.customize.foo]\nappend = \"## Extra\\nAlways test.\"\n");
    let md = rendered(&env);
    assert!(md.contains("Upstream instructions."), "{md}");
    assert!(md.contains("## Extra\nAlways test."), "{md}");
    let (_, list) = env.run_json(&["skill", "list", "--format", "json"]);
    let foo = &list.result()["skills"][0];
    assert_eq!(foo["customized"], true, "{foo}");
    assert_eq!(foo["modified"], false, "{foo}");
    // No false drift in `effective`.
    let (_, eff) = env.run_json(&["effective", "--format", "json"]);
    assert!(
        eff.raw.to_string().contains("\"customized\":true"),
        "{}",
        eff.raw
    );
    assert!(!eff.raw.to_string().contains("drifted"), "{}", eff.raw);
}

#[test]
fn upstream_update_keeps_the_overlay_without_conflict() {
    let (env, up) = subscribed("");
    let dir = env.config_dir().join("skill-overlays/foo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.append.md"), TEAM_RULES).unwrap();
    let before = std::fs::read_to_string(env.config_dir().join("skills.lock")).unwrap();
    publish(up.path(), BASE_V2);
    let (out, result) = env.run_json(&["skill", "update", "--all", "--yes", "--format", "json"]);
    assert!(out.status.success(), "{}", result.raw);
    assert!(
        !result.diagnostics().to_string().contains("skill_modified"),
        "{}",
        result.raw
    );
    let after = std::fs::read_to_string(env.config_dir().join("skills.lock")).unwrap();
    assert_ne!(before, after, "lock must advance");
    let md = rendered(&env);
    assert!(md.contains("Updated upstream instructions."), "{md}");
    assert!(!md.contains("\nUpstream instructions."), "{md}");
    assert!(md.contains(TEAM_RULES), "{md}");
}

#[test]
fn customize_merges_by_skill_across_team_and_profile_layers() {
    let (env, _up) = subscribed(
        "\n[agents.skills.customize.foo]\nappend = \"## Team\\nTeam rule.\"\n\
         [machines.laptop]\nrecipient = 'age1laptop'\nplatform = 'linux-x86_64'\n\
         muster_version = '0.1.0'\nprofile = 'work'\n\
         [profiles.work.agents.skills.customize.foo]\nappend = \"## Work\\nWork rule.\"\n\
         [profiles.work.agents.skills.customize.bar]\nappend = \"unused\"\n",
    );
    std::fs::create_dir_all(env.path().join(".local/state/muster")).unwrap();
    std::fs::write(env.path().join(".local/state/muster/machine"), "laptop\n").unwrap();
    let md = rendered(&env);
    assert!(md.contains("Upstream instructions."), "{md}");
    assert!(md.contains("Work rule."), "{md}");
}

#[test]
fn customize_command_sets_and_clears() {
    let (env, _up) = subscribed("");
    env.run(&[
        "skill",
        "customize",
        "foo",
        "--append",
        "## CLI\nHello.",
        "--yes",
    ])
    .assert()
    .success();
    assert!(rendered(&env).contains("## CLI\nHello."));
    env.run(&["skill", "customize", "foo", "--clear", "--yes"])
        .assert()
        .success();
    assert!(!rendered(&env).contains("Hello."));
}

// ---------------------------------------------------------------------------
// rename on subscribe
// ---------------------------------------------------------------------------

fn rendered_skill(env: &MusterEnv, name: &str) -> String {
    env.run(&["agents", "apply", "--agent", "claude", "--yes"])
        .assert()
        .success();
    std::fs::read_to_string(env.path().join(format!(".claude/skills/{name}/SKILL.md"))).unwrap()
}

/// Subscribe `foo` of `up` a second time, as source `again`, with `extra` args.
fn add_again(env: &MusterEnv, up: &tempfile::TempDir, extra: &[&str]) -> std::process::Output {
    let url = format!("file://{}", up.path().display());
    let mut args = vec![
        "skill",
        "add",
        "--url",
        &url,
        "--ref",
        "main",
        "--path",
        "skills",
        "--include",
        "foo",
        "--source-name",
        "again",
        "--yes",
        "--format",
        "json",
    ];
    args.extend_from_slice(extra);
    env.run(&args).output().unwrap()
}

fn lock_entry(env: &MusterEnv, name: &str) -> Option<toml::Table> {
    let text = std::fs::read_to_string(env.config_dir().join("skills.lock")).unwrap();
    let lock: toml::Table = toml::from_str(&text).unwrap();
    lock["skill"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"].as_str() == Some(name))
        .and_then(|e| e.as_table().cloned())
}

fn manifest(env: &MusterEnv) -> String {
    std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap()
}

#[test]
fn renamed_subscription_is_vendored_locked_and_rendered_under_the_local_name() {
    let (env, up) = subscribed("");
    // `foo` is taken by the first subscription: without a rename it collides.
    let out = add_again(&env, &up, &[]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("already exists"), "{stdout}");
    assert!(stdout.contains("--rename foo="), "{stdout}");

    let out = add_again(&env, &up, &["--rename", "foo=bar"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    // Vendored bytes are upstream's, so the hash and `modified` keep working.
    let vendored = std::fs::read_to_string(env.config_dir().join("skills/bar/SKILL.md")).unwrap();
    assert_eq!(vendored, BASE);
    let entry = lock_entry(&env, "bar").expect("bar is locked");
    assert_eq!(entry["origin"].as_str(), Some("again"));
    assert_eq!(entry["upstream"].as_str(), Some("foo"));
    assert!(lock_entry(&env, "foo").unwrap().get("upstream").is_none());
    assert!(
        manifest(&env).contains("rename = { foo = \"bar\" }"),
        "{}",
        manifest(&env)
    );

    let md = rendered_skill(&env, "bar");
    assert!(
        md.starts_with("---\nname: \"bar\"\ndescription: Foo skill\n---\n"),
        "{md}"
    );
    assert!(rendered_skill(&env, "foo").starts_with("---\nname: foo\n"));

    let (_, list) = env.run_json(&["skill", "list", "--format", "json"]);
    let bar = list.result()["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "bar")
        .cloned()
        .unwrap();
    assert_eq!(bar["upstream"], "foo", "{bar}");
    assert_eq!(bar["modified"], false, "{bar}");
    let (_, eff) = env.run_json(&["effective", "--format", "json"]);
    assert!(!eff.raw.to_string().contains("drifted"), "{}", eff.raw);
    assert!(!eff.raw.to_string().contains("\"invalid\""), "{}", eff.raw);
}

#[test]
fn renamed_skill_cannot_collide_with_an_existing_name() {
    let (env, up) = subscribed("");
    env.run(&["skill", "add", "mine", "--description", "Mine", "--yes"])
        .assert()
        .success();
    let out = add_again(&env, &up, &["--rename", "foo=mine"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("skill 'mine' already exists"), "{stdout}");
    assert!(stdout.contains("another --rename target"), "{stdout}");
    let out = add_again(&env, &up, &["--rename", "foo=foo"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("renamed to itself"));
    // A rename of a skill the source does not vendor is refused before writing.
    let out = add_again(&env, &up, &["--rename", "nope=x"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--rename"));
    assert!(!manifest(&env).contains("again"));
}

#[test]
fn renamed_skill_is_checked_and_updated_from_its_upstream_name() {
    let (env, up) = subscribed("");
    let out = add_again(&env, &up, &["--rename", "foo=bar"]);
    assert!(out.status.success());
    publish(up.path(), BASE_V2);
    let (out, check) = env.run_json(&["skill", "check", "bar", "--format", "json"]);
    assert!(out.status.success(), "{}", check.raw);
    assert_eq!(
        check.result()["skills"][0]["status"],
        "update_available",
        "{}",
        check.raw
    );
    let (out, update) = env.run_json(&["skill", "update", "bar", "--yes", "--format", "json"]);
    assert!(out.status.success(), "{}", update.raw);
    assert_eq!(
        update.result()["updated"][0]["name"],
        "bar",
        "{}",
        update.raw
    );
    let vendored = std::fs::read_to_string(env.config_dir().join("skills/bar/SKILL.md")).unwrap();
    assert_eq!(vendored, BASE_V2);
    assert_eq!(
        lock_entry(&env, "bar").unwrap()["upstream"].as_str(),
        Some("foo")
    );
    let md = rendered_skill(&env, "bar");
    assert!(md.contains("name: \"bar\""), "{md}");
    assert!(md.contains("Updated upstream instructions."), "{md}");
}

#[test]
fn removing_or_detaching_a_renamed_skill_forgets_its_rename() {
    let (env, up) = subscribed("");
    assert!(add_again(&env, &up, &["--rename", "foo=bar"])
        .status
        .success());
    env.run(&["skill", "rm", "bar", "--detach", "--yes"])
        .assert()
        .success();
    assert!(!manifest(&env).contains("again"), "{}", manifest(&env));
    // As an own skill, its files carry the local name and still render.
    let vendored = std::fs::read_to_string(env.config_dir().join("skills/bar/SKILL.md")).unwrap();
    assert!(vendored.starts_with("---\nname: \"bar\"\n"), "{vendored}");
    let entry = lock_entry(&env, "bar").unwrap();
    assert_eq!(entry["origin"].as_str(), Some("local"));
    assert!(entry.get("upstream").is_none());
    assert!(rendered_skill(&env, "bar").contains("name: \"bar\""));

    env.run(&["skill", "rm", "bar", "--yes"]).assert().success();
    assert!(add_again(&env, &up, &["--rename", "foo=baz"])
        .status
        .success());
    env.run(&["skill", "rm", "baz", "--yes"]).assert().success();
    assert!(!manifest(&env).contains("again"), "{}", manifest(&env));
    assert!(lock_entry(&env, "baz").is_none());
}

#[test]
fn manifest_rejects_invalid_renames_and_frontmatter_keys() {
    let (env, _up) = subscribed("");
    let path = env.config_dir().join("muster.toml");
    let good = manifest(&env);
    for bad in [
        good.replace(
            "include = [\"foo\"]",
            "include = [\"foo\"]\nrename = { other = \"x\" }",
        ),
        format!("{good}\n[agents.skills.customize.foo]\nfrontmatter = {{ name = \"x\" }}\n"),
        format!("{good}\n[agents.skills.customize.foo]\nfrontmatter = {{ k = {{ a = 1 }} }}\n"),
    ] {
        std::fs::write(&path, &bad).unwrap();
        let out = env.run(&["skill", "list"]).output().unwrap();
        assert!(!out.status.success(), "{bad}");
    }
}

// ---------------------------------------------------------------------------
// frontmatter overrides
// ---------------------------------------------------------------------------

#[test]
fn frontmatter_overrides_are_set_at_render_time_and_cleared() {
    let (env, _up) = subscribed("");
    env.run(&[
        "skill",
        "customize",
        "foo",
        "--frontmatter",
        "description=Enséñame: \"algo\" # paso a paso",
        "--frontmatter",
        "disable-model-invocation=false",
        "--yes",
    ])
    .assert()
    .success();
    let text = manifest(&env);
    assert!(text.contains("disable-model-invocation = false"), "{text}");
    let md = rendered(&env);
    assert!(
        md.starts_with(
            "---\nname: foo\ndescription: \"Enséñame: \\\"algo\\\" # paso a paso\"\n\
             disable-model-invocation: false\n---\n## Base\n"
        ),
        "{md}"
    );
    let vendored = std::fs::read_to_string(env.config_dir().join("skills/foo/SKILL.md")).unwrap();
    assert_eq!(vendored, BASE);
    let (_, list) = env.run_json(&["skill", "list", "--format", "json"]);
    assert_eq!(list.result()["skills"][0]["customized"], true);
    assert_eq!(list.result()["skills"][0]["modified"], false);

    // Append and frontmatter coexist; unsetting one key keeps the rest.
    env.run(&["skill", "customize", "foo", "--append", "Extra.", "--yes"])
        .assert()
        .success();
    env.run(&[
        "skill",
        "customize",
        "foo",
        "--unset-frontmatter",
        "description",
        "--yes",
    ])
    .assert()
    .success();
    let md = rendered(&env);
    assert!(md.contains("description: Foo skill\n"), "{md}");
    assert!(md.contains("disable-model-invocation: false\n"), "{md}");
    assert!(md.contains("Extra."), "{md}");

    env.run(&[
        "skill",
        "customize",
        "foo",
        "--frontmatter",
        "name=x",
        "--yes",
    ])
    .assert()
    .failure();
    env.run(&["skill", "customize", "foo", "--clear", "--yes"])
        .assert()
        .success();
    assert_eq!(rendered(&env), BASE);
    assert!(!manifest(&env).contains("customize"), "{}", manifest(&env));
}

#[test]
fn frontmatter_overrides_merge_by_key_across_layers() {
    let (env, _up) = subscribed(
        "\n[agents.skills.customize.foo]\nfrontmatter = { description = \"team\", version = \"1\" }\n\
         [machines.laptop]\nrecipient = 'age1laptop'\nplatform = 'linux-x86_64'\n\
         muster_version = '0.1.0'\nprofile = 'work'\n\
         [profiles.work.agents.skills.customize.foo]\nfrontmatter = { description = \"work\" }\n",
    );
    std::fs::create_dir_all(env.path().join(".local/state/muster")).unwrap();
    std::fs::write(env.path().join(".local/state/muster/machine"), "laptop\n").unwrap();
    let md = rendered(&env);
    assert!(md.contains("description: \"work\"\n"), "{md}");
    assert!(md.contains("version: \"1\"\n"), "{md}");
}

// ---------------------------------------------------------------------------
// user-only skills in Codex (`agents/openai.yaml` policy)
// ---------------------------------------------------------------------------

const POLICY: &str = "policy:\n  allow_implicit_invocation: false\n";

/// Own skill `solo` with `md` as `SKILL.md` plus `extra` files, pinned, for
/// Claude Code and Codex.
fn own_skill(md: &str, extra: &[(&str, &str)]) -> MusterEnv {
    let env = MusterEnv::new();
    let dir = env.config_dir();
    std::fs::create_dir_all(dir.join("skills/solo")).unwrap();
    std::fs::write(dir.join("skills/solo/SKILL.md"), md).unwrap();
    for (rel, text) in extra {
        let path = dir.join("skills/solo").join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    std::fs::write(
        dir.join("muster.toml"),
        "version = 1\n[agents]\nenabled = [\"claude\", \"codex\"]\n[agents.skills]\nsource = \"skills\"\n",
    )
    .unwrap();
    env.run(&["skill", "pin", "solo", "--yes"])
        .assert()
        .success();
    env
}

fn apply_all(env: &MusterEnv) {
    env.run(&["agents", "apply", "--yes"]).assert().success();
}

fn installed(env: &MusterEnv, rel: &str) -> Option<String> {
    std::fs::read_to_string(env.path().join(rel)).ok()
}

fn assert_no_drift(env: &MusterEnv) {
    let (_, eff) = env.run_json(&["effective", "--format", "json"]);
    assert!(!eff.raw.to_string().contains("drifted"), "{}", eff.raw);
    let (_, plan) = env.run_json(&["plan", "--format", "json"]);
    assert_eq!(plan.result()["changes"], 0, "{}", plan.raw);
}

#[test]
fn user_only_skill_is_hidden_from_codex_implicit_invocation() {
    let md = "---\nname: solo\ndescription: Solo\ndisable-model-invocation: true\n---\nBody\n";
    let env = own_skill(md, &[]);
    apply_all(&env);
    assert_eq!(
        installed(&env, ".agents/skills/solo/agents/openai.yaml").as_deref(),
        Some(POLICY)
    );
    assert_eq!(
        installed(&env, ".agents/skills/solo/SKILL.md").as_deref(),
        Some(md)
    );
    // Claude Code reads the frontmatter key itself; its copy is the source's.
    assert!(installed(&env, ".claude/skills/solo/agents/openai.yaml").is_none());
    // The vendored files and their pin are untouched.
    assert!(!env.config_dir().join("skills/solo/agents").exists());
    let (_, list) = env.run_json(&["skill", "list", "--format", "json"]);
    assert_eq!(
        list.result()["skills"][0]["modified"],
        false,
        "{}",
        list.raw
    );
    assert_no_drift(&env);
}

#[test]
fn codex_policy_merges_into_the_skill_metadata_and_keeps_author_values() {
    let md = "---\nname: solo\ndescription: Solo\ndisable-model-invocation: true\n---\nBody\n";
    let interface = "interface:\n  display_name: \"Solo\"  # shown in the app\n";
    let env = own_skill(md, &[("agents/openai.yaml", interface)]);
    apply_all(&env);
    let merged = installed(&env, ".agents/skills/solo/agents/openai.yaml").unwrap();
    assert_eq!(merged, format!("{interface}{POLICY}"));
    assert_eq!(
        installed(&env, ".claude/skills/solo/agents/openai.yaml").as_deref(),
        Some(interface)
    );
    assert_no_drift(&env);

    // An explicit author value wins.
    let explicit = "policy:\n  allow_implicit_invocation: true\n";
    let env = own_skill(md, &[("agents/openai.yaml", explicit)]);
    apply_all(&env);
    assert_eq!(
        installed(&env, ".agents/skills/solo/agents/openai.yaml").as_deref(),
        Some(explicit)
    );
}

#[test]
fn codex_policy_follows_frontmatter_customizations() {
    let (env, _up) = subscribed("");
    let manifest_path = env.config_dir().join("muster.toml");
    let text = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(
        &manifest_path,
        text.replacen(
            "[agents]\n",
            "[agents]\nenabled = [\"claude\", \"codex\"]\n",
            1,
        ),
    )
    .unwrap();
    env.run(&["trust", "resign", "--yes"]).assert().success();
    let policy = ".agents/skills/foo/agents/openai.yaml";
    apply_all(&env);
    // No key: installed exactly as upstream ships it.
    assert_eq!(
        installed(&env, ".agents/skills/foo/SKILL.md").as_deref(),
        Some(BASE)
    );
    assert!(installed(&env, policy).is_none());

    env.run(&[
        "skill",
        "customize",
        "foo",
        "--frontmatter",
        "disable-model-invocation=true",
        "--yes",
    ])
    .assert()
    .success();
    apply_all(&env);
    assert_eq!(installed(&env, policy).as_deref(), Some(POLICY));
    assert_no_drift(&env);

    // Clearing the customization removes the file Muster added.
    env.run(&["skill", "customize", "foo", "--clear", "--yes"])
        .assert()
        .success();
    apply_all(&env);
    assert!(installed(&env, policy).is_none());
    assert_eq!(
        installed(&env, ".agents/skills/foo/SKILL.md").as_deref(),
        Some(BASE)
    );
}

#[test]
fn codex_policy_handles_metadata_without_a_final_newline_and_any_valid_frontmatter() {
    // Quoted key with a comment: valid YAML Claude Code reads as `true`.
    let md = "---\nname: solo\ndescription: Solo\n\"disable-model-invocation\": true # manual\n---\nBody\n";
    let env = own_skill(
        md,
        &[("agents/openai.yaml", "interface:\n  display_name: Solo")],
    );
    let (out, plan) = env.run_json(&["plan", "--format", "json"]);
    assert!(out.status.success(), "{}", plan.raw);
    apply_all(&env);
    assert_eq!(
        installed(&env, ".agents/skills/solo/agents/openai.yaml").as_deref(),
        Some(format!("interface:\n  display_name: Solo\n{POLICY}").as_str())
    );
    assert_no_drift(&env);
}

/// Fields of a `converged-cache.bin`: header bytes up to the watched entries,
/// then each entry as (path, the stamp bytes after it).
fn parse_stat_cache(raw: &[u8]) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let mut pos = 8 + 8 + 8;
    let take_bytes = |pos: &mut usize| {
        let len = u32::from_le_bytes(raw[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4 + len;
        raw[*pos - len..*pos].to_vec()
    };
    for _ in 0..8 {
        take_bytes(&mut pos);
    }
    // Digests of recent files: path, SHA-256.
    let count = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap());
    pos += 4;
    for _ in 0..count {
        take_bytes(&mut pos);
        pos += 32;
    }
    let header = raw[..pos].to_vec();
    let count = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap());
    pos += 4;
    let mut entries = Vec::new();
    for _ in 0..count {
        let path = String::from_utf8(take_bytes(&mut pos)).unwrap();
        // exists u8, dev, ino, mtime_sec, mtime_nsec u32, size, mode u32.
        let stamp = raw[pos..pos + 41].to_vec();
        pos += 41;
        entries.push((path, stamp));
    }
    assert_eq!(pos, raw.len());
    (header, entries)
}

#[test]
fn stat_cache_from_an_older_muster_does_not_hide_new_render_output() {
    let md = "---\nname: solo\ndescription: Solo\ndisable-model-invocation: true\n---\nBody\n";
    let env = own_skill(md, &[]);
    apply_all(&env);
    std::thread::sleep(std::time::Duration::from_millis(150));
    env.run(&["plan"]).assert().success();
    let cache = env.path().join(".local/state/muster/converged-cache.bin");
    let raw = std::fs::read(&cache).expect("a converged plan writes the stat cache");
    assert_eq!(&raw[..8], b"MSTRSC04");
    let (header, entries) = parse_stat_cache(&raw);
    let exe = env!("CARGO_BIN_EXE_muster");
    assert!(
        entries.iter().any(|(path, _)| std::path::Path::new(path)
            == std::fs::canonicalize(exe).unwrap().as_path()
            || path == exe),
        "the Muster binary is watched"
    );

    // What an older Muster wrote: its own format version, no binary stamp and
    // no policy file, whose folder is then absent as that version left it.
    let policy_dir = env.path().join(".agents/skills/solo/agents");
    let mut old = header;
    old[..8].copy_from_slice(b"MSTRSC01");
    let kept: Vec<_> = entries
        .into_iter()
        .filter(|(path, _)| {
            !path.ends_with("/muster") && !std::path::Path::new(path).starts_with(&policy_dir)
        })
        .collect();
    old.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    for (path, stamp) in &kept {
        old.extend_from_slice(&(path.len() as u32).to_le_bytes());
        old.extend_from_slice(path.as_bytes());
        old.extend_from_slice(stamp);
    }
    std::fs::remove_dir_all(&policy_dir).unwrap();
    std::fs::write(&cache, &old).unwrap();

    let (out, plan) = env.run_json(&["plan", "--format", "json"]);
    assert!(out.status.success(), "{}", plan.raw);
    assert_eq!(plan.result()["changes"], 1, "{}", plan.raw);
    apply_all(&env);
    assert_eq!(
        installed(&env, ".agents/skills/solo/agents/openai.yaml").as_deref(),
        Some(POLICY)
    );
}

#[test]
fn codex_policy_keeps_anchored_and_indented_metadata_comments() {
    let md = "---\nname: solo\ndescription: Solo\ndisable-model-invocation: true\n---\nBody\n";
    for (metadata, expected) in [
        (
            "policy: &defaults # preserve me\n  # about products\n  products: [codex] # keep too\n",
            "policy: &defaults # preserve me\n  # about products\n  allow_implicit_invocation: false\n  products: [codex] # keep too\n",
        ),
        (
            "  interface: # app\n    display_name: Solo\n  policy: # preserve me\n    products: [codex] # keep too\n",
            "  interface: # app\n    display_name: Solo\n  policy: # preserve me\n    allow_implicit_invocation: false\n    products: [codex] # keep too\n",
        ),
    ] {
        let env = own_skill(md, &[("agents/openai.yaml", metadata)]);
        apply_all(&env);
        assert_eq!(
            installed(&env, ".agents/skills/solo/agents/openai.yaml").as_deref(),
            Some(expected)
        );
        assert_no_drift(&env);
    }
}
