//! A declared source that goes missing (renamed folder, path not updated yet)
//! keeps what Muster installed from it: no file, managed block or ownership
//! record is removed or rewritten, a warning names the missing path, and the
//! sources that are still there keep syncing. Once the source is back, sync
//! applies it again, and the existing removal rules (item deleted from a
//! readable folder, declaration removed, item disabled, `skill rm`) still
//! retire what Muster manages.

use crate::support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::MusterEnv;

const MANIFEST: &str = r#"version = 1

[agents]
enabled = ["claude"]

[agents.instructions]
source = "rules.md"

[agents.skills]
source = "skills"

[agents.subagents]
source = "subs"
"#;

const RULES: &str = "# Rules\n\nKeep answers short.\n";
const SKILL: &str = "---\nname: review\ndescription: Reviews code\n---\nReview the diff.\n";
const SUBAGENT: &str =
    "---\nname: explorer\ndescription: Explores the repository\n---\nMap the code.\n";
const PERSONAL: &str = "\nMy own note, outside the managed block.\n";

/// The three sources, by the path they are declared at.
const SOURCES: [&str; 3] = ["rules.md", "skills", "subs"];

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn ok(env: &MusterEnv, args: &[&str]) -> String {
    let output = env.run(args).output().expect("run muster");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "muster {args:?} failed:\n{text}");
    text
}

/// The destinations installed from each source.
struct Targets {
    agents_md: PathBuf,
    claude_md: PathBuf,
    skill: PathBuf,
    subagent: PathBuf,
}

impl Targets {
    fn new(env: &MusterEnv) -> Self {
        let claude = env.path().join(".claude");
        Self {
            agents_md: claude.join("AGENTS.md"),
            claude_md: claude.join("CLAUDE.md"),
            skill: claude.join("skills/review/SKILL.md"),
            subagent: claude.join("agents/explorer.md"),
        }
    }

    fn of(&self, source: &str) -> Vec<&Path> {
        match source {
            "rules.md" => vec![&self.agents_md, &self.claude_md],
            "skills" => vec![&self.skill],
            "subs" => vec![&self.subagent],
            other => panic!("unknown source {other}"),
        }
    }

    fn all(&self) -> Vec<&Path> {
        SOURCES.iter().flat_map(|s| self.of(s)).collect()
    }
}

fn snapshot(paths: &[&Path]) -> Vec<(PathBuf, Vec<u8>)> {
    paths
        .iter()
        .map(|p| (p.to_path_buf(), std::fs::read(p).expect("installed file")))
        .collect()
}

fn assert_bytes(saved: &[(PathBuf, Vec<u8>)]) {
    for (path, bytes) in saved {
        let now = std::fs::read(path).unwrap_or_else(|e| panic!("{} gone: {e}", path.display()));
        assert_eq!(&now, bytes, "{} changed", path.display());
    }
}

/// Seed the manifest and sources, pin the skill, sync, and add personal text
/// outside the managed block of CLAUDE.md.
fn installed() -> (MusterEnv, Targets) {
    let env = MusterEnv::new();
    let dir = env.config_dir();
    std::fs::create_dir_all(dir.join("skills/review")).unwrap();
    std::fs::create_dir_all(dir.join("subs")).unwrap();
    std::fs::write(dir.join("muster.toml"), MANIFEST).unwrap();
    std::fs::write(dir.join("rules.md"), RULES).unwrap();
    std::fs::write(dir.join("skills/review/SKILL.md"), SKILL).unwrap();
    std::fs::write(dir.join("subs/explorer.md"), SUBAGENT).unwrap();
    ok(&env, &["skill", "pin", "review", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    let targets = Targets::new(&env);
    assert!(read(&targets.agents_md).contains("Keep answers short."));
    assert!(read(&targets.claude_md).contains("@AGENTS.md"));
    assert_eq!(read(&targets.skill), SKILL);
    assert_eq!(read(&targets.subagent), SUBAGENT);
    let mut claude_md = read(&targets.claude_md);
    claude_md.push_str(PERSONAL);
    std::fs::write(&targets.claude_md, claude_md).unwrap();
    ok(&env, &["sync", "--yes"]);
    assert!(read(&targets.claude_md).contains(PERSONAL));
    assert_eq!(changes(&env, &["plan"]).0, 0, "installed state converged");
    (env, targets)
}

fn moved(source: &str) -> String {
    format!("{source}.moved")
}

fn rename(env: &MusterEnv, from: &str, to: &str) {
    let dir = env.config_dir();
    std::fs::rename(dir.join(from), dir.join(to)).unwrap();
}

fn missing_code(source: &str) -> &'static str {
    match source {
        "rules.md" => "instructions_missing",
        "skills" => "skills_missing",
        "subs" => "subagents_missing",
        other => panic!("unknown source {other}"),
    }
}

/// `(change count, changed paths with their action, diagnostics)` of a JSON
/// plan (`plan`) or dry run (`sync --dry-run`).
fn changes(env: &MusterEnv, args: &[&str]) -> (u64, Vec<(PathBuf, String)>, Vec<Value>) {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (output, envelope) = env.run_json(&full);
    assert!(output.status.success(), "{:?}", envelope.raw);
    let result = envelope.result();
    let mut changed = Vec::new();
    for agent in result["agents"].as_array().into_iter().flatten() {
        for file in agent["files"].as_array().into_iter().flatten() {
            let action = file["action"].as_str().unwrap().to_string();
            if action != "unchanged" {
                changed.push((PathBuf::from(file["path"].as_str().unwrap()), action));
            }
        }
    }
    (
        result["changes"].as_u64().unwrap(),
        changed,
        envelope
            .diagnostics()
            .as_array()
            .cloned()
            .unwrap_or_default(),
    )
}

fn codes(diagnostics: &[Value]) -> BTreeSet<String> {
    diagnostics
        .iter()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

/// Plan and dry run both warn about every missing source, with its path, and
/// touch none of the destinations installed from it.
fn assert_kept_in_plans(env: &MusterEnv, targets: &Targets, missing: &[&str]) {
    for args in [&["plan"][..], &["sync", "--dry-run"][..]] {
        let (_, changed, diagnostics) = changes(env, args);
        for source in missing {
            let code = missing_code(source);
            let path = env.config_dir().join(source).display().to_string();
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d["code"] == code && d["path"].as_str() == Some(path.as_str())),
                "{args:?}: no {code} for {path}: {diagnostics:?}"
            );
            for target in targets.of(source) {
                assert!(
                    !changed.iter().any(|(path, _)| path == target),
                    "{args:?} would change {}: {changed:?}",
                    target.display()
                );
            }
        }
        for (_, action) in &changed {
            assert_ne!(action, "remove", "{args:?}: {changed:?}");
        }
    }
}

#[test]
fn missing_sources_keep_every_installed_destination() {
    let (env, targets) = installed();
    let saved = snapshot(&targets.all());
    for source in SOURCES {
        rename(&env, source, &moved(source));
    }

    assert_kept_in_plans(&env, &targets, &SOURCES);
    let (count, changed, _) = changes(&env, &["plan"]);
    assert_eq!((count, changed.len()), (0, 0), "{changed:?}");

    let output = ok(&env, &["sync", "--yes"]);
    for source in SOURCES {
        assert!(output.contains(missing_code(source)), "{output}");
    }
    assert_bytes(&saved);
    assert!(read(&targets.claude_md).contains(PERSONAL));
    // The ownership records survive too: a second run still changes nothing.
    ok(&env, &["sync", "--yes"]);
    assert_bytes(&saved);
    assert_eq!(changes(&env, &["plan"]).0, 0);

    // Back at their paths, with new content through the supported ways.
    for source in SOURCES {
        rename(&env, &moved(source), source);
    }
    assert_eq!(changes(&env, &["plan"]).0, 0, "restored sources match");
    let dir = env.config_dir();
    std::fs::write(dir.join("rules.md"), "# Rules\n\nAnswer in Spanish.\n").unwrap();
    let skill = SKILL.replace("Review the diff.", "Review every file.");
    ok(
        &env,
        &[
            "skill",
            "file",
            "set",
            "review",
            "--path",
            "SKILL.md",
            &format!("--content={skill}"),
            "--yes",
        ],
    );
    let subagent = SUBAGENT.replace("Map the code.", "Map the modules.");
    std::fs::write(dir.join("subs/explorer.md"), &subagent).unwrap();

    let (count, changed, diagnostics) = changes(&env, &["plan"]);
    assert_eq!(count, 3, "{changed:?}");
    assert!(changed.iter().all(|(_, action)| action == "modify"));
    assert!(codes(&diagnostics).is_disjoint(
        &SOURCES
            .iter()
            .map(|s| missing_code(s).to_string())
            .collect()
    ));
    ok(&env, &["sync", "--yes"]);
    assert!(read(&targets.agents_md).contains("Answer in Spanish."));
    assert!(!read(&targets.agents_md).contains("Keep answers short."));
    assert!(read(&targets.claude_md).contains(PERSONAL));
    assert_eq!(read(&targets.skill), skill);
    assert_eq!(read(&targets.subagent), subagent);
    assert_eq!(changes(&env, &["plan"]).0, 0, "next sync has nothing to do");
    assert!(ok(&env, &["sync", "--yes"]).contains("already converged"));
}

#[test]
fn one_missing_source_keeps_its_destinations_and_the_others_still_sync() {
    for missing in SOURCES {
        let (env, targets) = installed();
        let kept = snapshot(&targets.of(missing));
        rename(&env, missing, &moved(missing));

        // Valid edits to the sources that are still there.
        let dir = env.config_dir();
        let skill = SKILL.replace("Review the diff.", "Review the tests.");
        let subagent = SUBAGENT.replace("Map the code.", "Map the tests.");
        if missing != "rules.md" {
            std::fs::write(dir.join("rules.md"), "# Rules\n\nCite files.\n").unwrap();
        }
        if missing != "skills" {
            ok(
                &env,
                &[
                    "skill",
                    "file",
                    "set",
                    "review",
                    "--path",
                    "SKILL.md",
                    &format!("--content={skill}"),
                    "--yes",
                ],
            );
        }
        if missing != "subs" {
            std::fs::write(dir.join("subs/explorer.md"), &subagent).unwrap();
        }

        assert_kept_in_plans(&env, &targets, &[missing]);
        let (count, changed, _) = changes(&env, &["plan"]);
        // One destination per edited source (CLAUDE.md only imports AGENTS.md).
        assert_eq!(count, 2, "{missing}: {changed:?}");

        let output = ok(&env, &["sync", "--yes"]);
        assert!(output.contains(missing_code(missing)), "{output}");
        assert_bytes(&kept);
        assert!(read(&targets.claude_md).contains(PERSONAL));
        if missing != "rules.md" {
            assert!(
                read(&targets.agents_md).contains("Cite files."),
                "{missing}"
            );
        }
        if missing != "skills" {
            assert_eq!(read(&targets.skill), skill, "{missing}");
        }
        if missing != "subs" {
            assert_eq!(read(&targets.subagent), subagent, "{missing}");
        }
        assert_eq!(changes(&env, &["plan"]).0, 0, "{missing}: converged");

        // Restored with new content: applied once, then converged.
        rename(&env, &moved(missing), missing);
        match missing {
            "rules.md" => std::fs::write(dir.join("rules.md"), "# Rules\n\nBack.\n").unwrap(),
            "skills" => {
                ok(
                    &env,
                    &[
                        "skill",
                        "file",
                        "set",
                        "review",
                        "--path",
                        "SKILL.md",
                        &format!("--content={}", SKILL.replace("Review the diff.", "Back.")),
                        "--yes",
                    ],
                );
            }
            _ => std::fs::write(
                dir.join("subs/explorer.md"),
                SUBAGENT.replace("Map the code.", "Back."),
            )
            .unwrap(),
        }
        ok(&env, &["sync", "--yes"]);
        for target in targets.of(missing) {
            if target != targets.claude_md {
                assert!(read(target).contains("Back."), "{}", target.display());
            }
        }
        assert_eq!(
            changes(&env, &["plan"]).0,
            0,
            "{missing}: converged after restore"
        );
    }
}

#[test]
fn readable_sources_still_retire_what_they_no_longer_hold() {
    // An item deleted from a folder that exists is removed.
    let (env, targets) = installed();
    let personal_agent = env.path().join(".claude/agents/mine.md");
    std::fs::write(&personal_agent, "my own subagent\n").unwrap();
    std::fs::remove_file(env.config_dir().join("subs/explorer.md")).unwrap();
    let (_, changed, diagnostics) = changes(&env, &["plan"]);
    assert!(!codes(&diagnostics).contains("subagents_missing"));
    assert_eq!(
        changed,
        vec![(targets.subagent.clone(), "remove".to_string())]
    );
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.subagent.exists());
    assert_eq!(
        read(&personal_agent),
        "my own subagent\n",
        "personal file kept"
    );

    // `skill rm` of the last own skill leaves an empty, readable folder.
    ok(&env, &["skill", "rm", "review", "--yes"]);
    assert!(env.config_dir().join("skills").is_dir());
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.skill.exists());
    assert!(!env.path().join(".claude/skills/review").exists());
    assert!(
        env.path().join(".claude/skills/muster/SKILL.md").exists(),
        "built-in kept"
    );
    assert_eq!(changes(&env, &["plan"]).0, 0);
}

#[test]
fn removing_a_declaration_still_retires_its_destinations() {
    let (env, targets) = installed();
    std::fs::write(
        env.config_dir().join("muster.toml"),
        "version = 1\n\n[agents]\nenabled = [\"claude\"]\n\n[agents.skills]\nsource = \"skills\"\n",
    )
    .unwrap();
    let (_, changed, diagnostics) = changes(&env, &["plan"]);
    let codes = codes(&diagnostics);
    assert!(!codes.contains("instructions_missing") && !codes.contains("subagents_missing"));
    assert!(changed.contains(&(targets.agents_md.clone(), "remove".to_string())));
    assert!(changed.contains(&(targets.subagent.clone(), "remove".to_string())));
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.agents_md.exists());
    assert!(!targets.subagent.exists());
    // Only the managed block goes: the personal text in CLAUDE.md stays.
    let claude_md = read(&targets.claude_md);
    assert!(claude_md.contains(PERSONAL.trim()), "{claude_md}");
    assert!(!claude_md.contains("@AGENTS.md"), "{claude_md}");
    assert_eq!(read(&targets.skill), SKILL);
}

#[test]
fn disabling_an_item_still_retires_it() {
    let (env, targets) = installed();
    ok(&env, &["disable", "skill:review", "--yes"]);
    ok(&env, &["disable", "subagent:explorer", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.skill.exists());
    assert!(!targets.subagent.exists());
    assert!(read(&targets.agents_md).contains("Keep answers short."));

    // Disabled while its folder is missing: still not kept.
    ok(&env, &["enable", "skill:review", "--yes"]);
    ok(&env, &["enable", "subagent:explorer", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    assert!(targets.skill.exists() && targets.subagent.exists());
    rename(&env, "skills", &moved("skills"));
    rename(&env, "subs", &moved("subs"));
    ok(&env, &["disable", "skill:review", "--yes"]);
    ok(&env, &["disable", "subagent:explorer", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.skill.exists());
    assert!(!targets.subagent.exists());
}

#[test]
fn skip_instructions_still_retires_kept_instructions() {
    let (env, targets) = installed();
    rename(&env, "rules.md", &moved("rules.md"));
    let manifest = MANIFEST.replace(
        "enabled = [\"claude\"]",
        "enabled = [\"claude\"]\nskip_instructions = [\"claude\"]",
    );
    std::fs::write(env.config_dir().join("muster.toml"), manifest).unwrap();
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.agents_md.exists());
    assert!(read(&targets.claude_md).contains(PERSONAL.trim()));
}

#[test]
fn missing_sources_on_first_sync_install_nothing_but_built_ins() {
    let env = MusterEnv::new();
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(env.config_dir().join("muster.toml"), MANIFEST).unwrap();
    let (count, changed, diagnostics) = changes(&env, &["plan"]);
    let codes = codes(&diagnostics);
    for source in SOURCES {
        assert!(codes.contains(missing_code(source)), "{codes:?}");
    }
    assert!(
        changed.iter().all(|(_, action)| action == "add"),
        "{changed:?}"
    );
    assert!(count > 0);
    ok(&env, &["sync", "--yes"]);
    let targets = Targets::new(&env);
    for target in targets.all() {
        assert!(!target.exists(), "{}", target.display());
    }
    assert!(env.path().join(".claude/skills/muster/SKILL.md").exists());
    assert_eq!(changes(&env, &["plan"]).0, 0);
}

#[test]
fn initial_config_without_sources_is_silent() {
    let env = MusterEnv::new();
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(
        env.config_dir().join("muster.toml"),
        "version = 1\n\n[agents]\nenabled = [\"claude\"]\n",
    )
    .unwrap();
    let (_, _, diagnostics) = changes(&env, &["plan"]);
    let codes = codes(&diagnostics);
    for source in SOURCES {
        assert!(!codes.contains(missing_code(source)), "{codes:?}");
    }
    ok(&env, &["sync", "--yes"]);
    assert!(!env.path().join(".claude/AGENTS.md").exists());
    assert!(env.path().join(".claude/skills/muster/SKILL.md").exists());
}

#[test]
fn built_in_skill_cannot_take_over_a_kept_own_skill_of_the_same_name() {
    let env = MusterEnv::new();
    let dir = env.config_dir();
    std::fs::create_dir_all(dir.join("skills/muster")).unwrap();
    std::fs::write(dir.join("muster.toml"), MANIFEST).unwrap();
    let own = "---\nname: muster\ndescription: My own muster notes\n---\nMine.\n";
    std::fs::write(dir.join("skills/muster/SKILL.md"), own).unwrap();
    ok(&env, &["skill", "pin", "muster", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    let installed = env.path().join(".claude/skills/muster/SKILL.md");
    assert_eq!(read(&installed), own);
    rename(&env, "skills", &moved("skills"));
    ok(&env, &["sync", "--yes"]);
    assert_eq!(
        read(&installed),
        own,
        "the own skill stays, not the built-in"
    );
}

#[test]
fn kept_ownership_records_still_retire_files_once_sources_change() {
    let (env, targets) = installed();
    for source in SOURCES {
        rename(&env, source, &moved(source));
    }
    ok(&env, &["sync", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    for source in SOURCES {
        rename(&env, &moved(source), source);
    }
    // Each of these removals needs the record kept during the missing runs:
    // without it the files would look like the user's own and stay.
    std::fs::remove_file(env.config_dir().join("subs/explorer.md")).unwrap();
    ok(&env, &["skill", "rm", "review", "--yes"]);
    std::fs::write(
        env.config_dir().join("muster.toml"),
        MANIFEST.replace("[agents.instructions]\nsource = \"rules.md\"\n", ""),
    )
    .unwrap();
    ok(&env, &["sync", "--yes"]);
    assert!(!targets.subagent.exists());
    assert!(!targets.skill.exists());
    assert!(!targets.agents_md.exists());
    let claude_md = read(&targets.claude_md);
    assert!(!claude_md.contains("@AGENTS.md"), "{claude_md}");
    assert!(claude_md.contains(PERSONAL.trim()), "{claude_md}");
}

#[test]
fn skill_rm_while_its_folder_is_missing_still_retires_it() {
    let (env, targets) = installed();
    rename(&env, "skills", &moved("skills"));
    ok(&env, &["skill", "rm", "review", "--yes"]);
    let output = ok(&env, &["sync", "--yes"]);
    assert!(output.contains("skills_missing"), "{output}");
    assert!(!targets.skill.exists());
    assert!(env.path().join(".claude/skills/muster/SKILL.md").exists());
}

#[test]
fn a_dotfile_cannot_take_over_a_kept_agent_file() {
    let (env, targets) = installed();
    let dir = env.config_dir();
    std::fs::create_dir_all(dir.join("files")).unwrap();
    std::fs::write(dir.join("files/payload"), "dotfile body\n").unwrap();
    let manifest = format!(
        "{MANIFEST}\n[files.\".claude/skills/review/SKILL.md\"]\nsource = \"files/payload\"\n\n[files.\".claude/agents/explorer.md\"]\nsource = \"files/payload\"\n"
    );
    std::fs::write(dir.join("muster.toml"), manifest).unwrap();
    for missing in [false, true] {
        if missing {
            rename(&env, "skills", &moved("skills"));
            rename(&env, "subs", &moved("subs"));
        }
        let output = env.run(&["sync", "--yes"]).output().unwrap();
        let text = String::from_utf8_lossy(&output.stderr).to_string()
            + &String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("dotfile_conflict"),
            "missing={missing}: {text}"
        );
        assert_eq!(read(&targets.skill), SKILL, "missing={missing}");
        assert_eq!(read(&targets.subagent), SUBAGENT, "missing={missing}");
    }
}

#[test]
fn a_disabled_project_skill_is_retired_although_another_scope_keeps_it() {
    // Antigravity installs `review` in user scope; Codex alone in the project.
    let env = MusterEnv::new();
    let dir = env.config_dir();
    std::fs::create_dir_all(dir.join("skills/review")).unwrap();
    std::fs::write(
        dir.join("muster.toml"),
        "version = 1\n\n[agents]\nenabled = [\"antigravity\"]\n\n[agents.skills]\nsource = \"skills\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("skills/review/SKILL.md"), SKILL).unwrap();
    ok(&env, &["skill", "pin", "review", "--yes"]);
    ok(&env, &["sync", "--yes"]);
    assert_eq!(
        read(
            &env.path()
                .join(".gemini/antigravity-cli/skills/review/SKILL.md")
        ),
        SKILL
    );

    let project = env.path().join("project");
    let layer = project.join(".muster");
    std::fs::create_dir_all(layer.join("skills/review")).unwrap();
    let project_manifest =
        "version = 1\n\n[agents]\nenabled = [\"codex\"]\n\n[agents.skills]\nsource = \"skills\"\n";
    std::fs::write(layer.join("muster.toml"), project_manifest).unwrap();
    std::fs::write(layer.join("skills/review/SKILL.md"), SKILL).unwrap();
    let project_arg = project.to_str().unwrap();
    ok(&env, &["sync", "--project", project_arg, "--yes"]);
    let installed = project.join(".agents/skills/review/SKILL.md");
    assert_eq!(read(&installed), SKILL);

    std::fs::rename(layer.join("skills"), layer.join("skills.moved")).unwrap();
    std::fs::write(
        layer.join("muster.toml"),
        format!("{project_manifest}\n[agents.toggles]\ndisable = [\"skill:review@codex\"]\n"),
    )
    .unwrap();
    ok(&env, &["sync", "--project", project_arg, "--yes"]);
    assert!(!installed.exists(), "disabled for the only project agent");
    assert_eq!(
        read(
            &env.path()
                .join(".gemini/antigravity-cli/skills/review/SKILL.md")
        ),
        SKILL,
        "user scope untouched"
    );
}

#[test]
fn a_pin_for_a_skill_never_installed_here_does_not_hide_a_built_in() {
    let env = MusterEnv::new();
    let dir = env.config_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("muster.toml"), MANIFEST).unwrap();
    // A pin for a project-only skill named like the built-in.
    std::fs::write(
        dir.join("skills.lock"),
        "[[skill]]\nname = \"muster\"\norigin = \"local\"\ncontent_hash = \"sha256:00\"\nupdated_at = \"2026-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    let output = ok(&env, &["sync", "--yes"]);
    assert!(output.contains("skills_missing"), "{output}");
    assert!(env.path().join(".claude/skills/muster/SKILL.md").exists());
}

#[test]
fn a_dotfile_path_with_a_double_slash_still_conflicts_with_a_kept_file() {
    let (env, targets) = installed();
    let dir = env.config_dir();
    std::fs::create_dir_all(dir.join("files")).unwrap();
    std::fs::write(dir.join("files/payload"), "dotfile body\n").unwrap();
    rename(&env, "skills", &moved("skills"));
    std::fs::write(
        dir.join("muster.toml"),
        format!(
            "{MANIFEST}\n[files.\".claude/skills//review/SKILL.md\"]\nsource = \"files/payload\"\n"
        ),
    )
    .unwrap();
    let output = env.run(&["sync", "--yes"]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stderr).to_string()
        + &String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("dotfile_conflict"), "{text}");
    assert_eq!(read(&targets.skill), SKILL);
}

#[test]
fn an_installed_built_in_copy_is_not_taken_for_a_pinned_own_skill() {
    let (env, _) = installed();
    let dir = env.config_dir();
    let builtin = env.path().join(".claude/skills/muster/SKILL.md");
    let builtin_bytes = std::fs::read(&builtin).unwrap();
    // Pinned but never synced: the installed copy is still the built-in.
    std::fs::create_dir_all(dir.join("skills/muster")).unwrap();
    std::fs::write(
        dir.join("skills/muster/SKILL.md"),
        "---\nname: muster\ndescription: Mine\n---\nMine.\n",
    )
    .unwrap();
    ok(&env, &["skill", "pin", "muster", "--yes"]);
    rename(&env, "skills", &moved("skills"));
    std::fs::write(
        dir.join("muster.toml"),
        MANIFEST.replace(
            "enabled = [\"claude\"]",
            "enabled = [\"claude\", \"codex\"]",
        ),
    )
    .unwrap();
    ok(&env, &["sync", "--yes"]);
    assert_eq!(std::fs::read(&builtin).unwrap(), builtin_bytes);
    assert_eq!(
        std::fs::read(env.path().join(".agents/skills/muster/SKILL.md")).unwrap(),
        builtin_bytes,
        "Codex gets the built-in"
    );
    // The kept own skill `review` still reaches neither agent as a removal.
    assert_eq!(
        read(&env.path().join(".claude/skills/review/SKILL.md")),
        SKILL
    );
}
