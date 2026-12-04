//! Enterprise skills lifecycle: local authoring and remote subscription.
//!
//! Skills live under `<source>/<name>/` (default: `skills/<name>/`) in the
//! config repo, versioned and vendored. Upstream sources are declared in
//! `[agents.skills.remote]` and pinned in `skills.lock`.

pub mod builtin;
pub mod lifecycle;
pub mod lock;
pub mod upstream;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::errors::MusterError;
use crate::hash::sha256_hex;

pub use lifecycle::{
    apply_update, check, evaluate_update_action, plan_update, read_upstream, AppliedUpdates,
    CheckFinding, CheckReport, CheckTarget, CheckedSkill, PlannedUpdate, SkillDiff, SkipReason,
    SkippedUpdate, Sources, UpdateAction, UpdateDiagnostic, UpdatePlan, UpdateSelection,
    UpstreamSkill,
};
pub use lock::{LockEntry, SkillsLock};
pub use upstream::{DiscoveredSkills, SkillStatus, UpstreamFetcher};

/// Ignore common editor backups and generated directories at every depth.
pub fn is_ignored_skill_name(name: &str, is_dir: bool) -> bool {
    name.starts_with('.')
        || name.ends_with('~')
        || [".bak", ".orig", ".rej", ".swp", ".swo", ".tmp"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || name.contains(".bak-")
        || (is_dir && matches!(name, "node_modules" | "__pycache__"))
}

/// Read supported UTF-8 files recursively, relative to `skill_dir`.
pub fn read_skill_files(skill_dir: &Path) -> Result<BTreeMap<String, String>, MusterError> {
    let mut files = BTreeMap::new();
    collect_files(skill_dir, "", &mut files)?;
    Ok(files)
}

fn collect_files(
    dir: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, String>,
) -> Result<(), MusterError> {
    let entries = match crate::platform::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(MusterError::Operational(format!(
                "{}: {error}",
                dir.display()
            )))
        }
    };
    for entry in entries {
        let entry =
            entry.map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_ignored_skill_name(&name, file_type.is_dir()) {
            continue;
        }
        let rel = format!("{prefix}{name}");
        if file_type.is_dir() {
            collect_files(&path, &format!("{rel}/"), files)?;
        } else if file_type.is_file() {
            let text = crate::platform::fs::read_to_string(&path)
                .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))?;
            files.insert(rel, text);
        }
    }
    Ok(())
}

/// Directory under a config root holding file overlays, one folder per skill.
pub const OVERLAY_DIR: &str = "skill-overlays";
/// Overlay file whose text is appended to the skill's `SKILL.md`.
pub const APPEND_FILE: &str = "SKILL.append.md";

/// Whether `name` has a file overlay under any of `roots` or a manifest entry.
pub fn is_customized(
    name: &str,
    roots: &[std::path::PathBuf],
    customize: &BTreeMap<String, crate::adapters::config::SkillCustomization>,
) -> bool {
    customize.get(name).is_some_and(|c| c.append.is_some())
        || roots
            .iter()
            .any(|r| crate::platform::is_dir(&r.join(OVERLAY_DIR).join(name)))
}

/// Stitch overlays on top of a verified skill's files, in memory only: file
/// overlays of each root first (add or replace files, `SKILL.append.md`
/// appended to `SKILL.md`), then the manifest `append`. The vendored files and
/// their lock pin are never touched.
pub fn apply_overlays(
    name: &str,
    files: &mut BTreeMap<String, String>,
    roots: &[std::path::PathBuf],
    customize: &BTreeMap<String, crate::adapters::config::SkillCustomization>,
) -> Result<(), MusterError> {
    let mut appends = Vec::new();
    for root in roots {
        let mut overlay = read_skill_files(&root.join(OVERLAY_DIR).join(name))?;
        if let Some(text) = overlay.remove(APPEND_FILE) {
            appends.push(text);
        }
        files.extend(overlay);
    }
    if let Some(text) = customize.get(name).and_then(|c| c.append.clone()) {
        appends.push(text);
    }
    for text in appends {
        if let Some(md) = files.get_mut("SKILL.md") {
            *md = stitch_skill_append(md, &text);
        }
    }
    Ok(())
}

/// Join the base `SKILL.md` and an appended section.
pub fn stitch_skill_append(base: &str, append: &str) -> String {
    crate::engine::stitch_skill_append(base, append)
}

/// Compute `sha256:<hex>` over sorted relative paths and LF-normalized contents.
pub fn content_hash(files: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    for (rel_path, content) in files {
        hasher.update(rel_path.as_bytes());
        hasher.update(b"\0");
        let normalized = content.replace("\r\n", "\n");
        hasher.update(normalized.as_bytes());
        hasher.update(b"\0");
    }
    format!("sha256:{}", sha256_hex(&hasher.finalize()))
}

/// Parse `version` and `deprecated` fields from a `SKILL.md` frontmatter block.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FrontmatterMetadata {
    pub name: Option<String>,
    pub description: Option<String>,
    pub version: Option<String>,
    /// `None`: not deprecated. `Some(reason)`: deprecated (empty reason if just `true`).
    pub deprecated: Option<String>,
}

pub fn parse_frontmatter(content: &str) -> Option<FrontmatterMetadata> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return None;
    }
    let after_start = &trimmed[3..];
    let after_newline = match after_start.strip_prefix("\r\n") {
        Some(rest) => rest,
        None => after_start.strip_prefix('\n')?,
    };

    let end_idx = after_newline.find("\n---")?;
    let fm_block = &after_newline[..end_idx];

    let mut meta = FrontmatterMetadata::default();
    for line in fm_block.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let raw_val = val.trim();
        let unquoted = raw_val.trim_matches(|c| c == '\'' || c == '"').trim();
        match key {
            "name" if !unquoted.is_empty() => meta.name = Some(unquoted.to_string()),
            "description" if !unquoted.is_empty() => meta.description = Some(unquoted.to_string()),
            "version" if !unquoted.is_empty() => meta.version = Some(unquoted.to_string()),
            "deprecated" => {
                if unquoted.eq_ignore_ascii_case("true") {
                    meta.deprecated = Some(String::new());
                } else if unquoted.eq_ignore_ascii_case("false") {
                    meta.deprecated = None;
                } else if !unquoted.is_empty() {
                    meta.deprecated = Some(unquoted.to_string());
                }
            }
            _ => {}
        }
    }
    Some(meta)
}

/// Skill names follow the Agent Skills convention: lowercase, digits, '-'.
pub fn validate_skill_name(name: &str) -> Result<String, MusterError> {
    if lock::is_valid_name(name) {
        Ok(name.to_string())
    } else {
        Err(MusterError::Usage(format!(
            "invalid skill name '{name}': use lowercase letters, digits and '-'"
        )))
    }
}

fn io_error(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

/// `<skills_dir>/<name>[/<rel>]`, refusing any path that could leave
/// `skills_dir`: `name` must be a valid skill name and `rel` (a file inside the
/// skill, from an upstream checkout or the lock) must be relative and made only
/// of plain components (no `..`, root, or drive prefix).
pub fn contained(skills_dir: &Path, name: &str, rel: Option<&str>) -> Result<PathBuf, MusterError> {
    let name = validate_skill_name(name)?;
    let mut path = skills_dir.join(name);
    if let Some(rel) = rel {
        let rel_path = Path::new(rel);
        let plain = !rel.is_empty()
            && !rel.contains('\\')
            && !rel.chars().any(char::is_control)
            && rel_path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain {
            return Err(MusterError::Security(format!(
                "skill '{}' file path {rel:?} escapes the skill directory",
                path.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
        path = path.join(rel_path);
    }
    if !path.starts_with(skills_dir) {
        return Err(MusterError::Security(format!(
            "{} is outside the skills directory {}",
            path.display(),
            skills_dir.display()
        )));
    }
    Ok(path)
}

/// Replace `<skills_dir>/<name>` with exactly `files`. Every path is checked to
/// stay inside `skills_dir` before anything is removed or written.
pub fn write_skill(
    skills_dir: &Path,
    name: &str,
    files: &BTreeMap<String, String>,
) -> Result<(), MusterError> {
    let dir = contained(skills_dir, name, None)?;
    let targets = files
        .iter()
        .map(|(rel, contents)| Ok((contained(skills_dir, name, Some(rel))?, contents)))
        .collect::<Result<Vec<_>, MusterError>>()?;
    if crate::platform::exists(&dir) {
        crate::platform::fs::remove_dir_all(&dir).map_err(|e| io_error(&dir, e))?;
    }
    for (path, contents) in targets {
        if let Some(parent) = path.parent() {
            crate::platform::fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        }
        crate::platform::fs::write(&path, contents).map_err(|e| io_error(&path, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_is_invariant_to_order_and_crlf() {
        let mut map_a = BTreeMap::new();
        map_a.insert("b.txt".into(), "hello\r\nworld\r\n".into());
        map_a.insert("a.txt".into(), "first\nline\n".into());

        let mut map_b = BTreeMap::new();
        // insert in different order
        map_b.insert("a.txt".into(), "first\r\nline\r\n".into());
        map_b.insert("b.txt".into(), "hello\nworld\n".into());

        assert_eq!(content_hash(&map_a), content_hash(&map_b));
        assert!(content_hash(&map_a).starts_with("sha256:"));
    }

    #[test]
    fn parse_frontmatter_reads_version_and_deprecated() {
        let text = "---\nname: my-skill\ndescription: A test\nversion: 1.2.3\ndeprecated: \"use v2 instead\"\n---\nBody";
        let meta = parse_frontmatter(text).expect("parsed frontmatter");
        assert_eq!(meta.name.as_deref(), Some("my-skill"));
        assert_eq!(meta.description.as_deref(), Some("A test"));
        assert_eq!(meta.version.as_deref(), Some("1.2.3"));
        assert_eq!(meta.deprecated.as_deref(), Some("use v2 instead"));

        let text_bool = "---\nname: my-skill\ndescription: A test\ndeprecated: true\n---\nBody";
        let meta = parse_frontmatter(text_bool).unwrap();
        assert_eq!(meta.deprecated.as_deref(), Some(""));
    }
}
