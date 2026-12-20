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
    customize.get(name).is_some_and(|c| !c.is_empty())
        || roots
            .iter()
            .any(|r| crate::platform::is_dir(&r.join(OVERLAY_DIR).join(name)))
}

/// Stitch overlays on top of a verified skill's files, in memory only: file
/// overlays of each root first (add or replace files, `SKILL.append.md`
/// appended to `SKILL.md`), then the manifest `append`, then the frontmatter
/// rewrites: `name` becomes the local name of a renamed subscribed skill
/// (`upstream` is its upstream directory name, from `skills.lock`), and the
/// manifest `frontmatter` keys are set. The vendored files and their lock pin
/// are never touched.
pub fn apply_overlays(
    name: &str,
    upstream: Option<&str>,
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
    let custom = customize.get(name);
    if let Some(text) = custom.and_then(|c| c.append.clone()) {
        appends.push(text);
    }
    for text in appends {
        if let Some(md) = files.get_mut("SKILL.md") {
            *md = stitch_skill_append(md, &text);
        }
    }
    let mut sets: Vec<(&str, String)> = Vec::new();
    if upstream.is_some_and(|u| u != name) {
        sets.push(("name", yaml_value(&serde_json::Value::String(name.into()))));
    }
    if let Some(custom) = custom {
        for (key, value) in &custom.frontmatter {
            sets.push((key, yaml_value(value)));
        }
    }
    if !sets.is_empty() {
        if let Some(md) = files.get_mut("SKILL.md") {
            *md = set_frontmatter(md, &sets);
        }
    }
    Ok(())
}

/// A JSON value as a YAML flow value: strings double-quoted with every
/// character YAML could misread escaped, numbers and booleans plain, arrays in
/// flow style.
pub fn yaml_value(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::String(text) => {
            let mut out = String::with_capacity(text.len() + 2);
            out.push('"');
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\t' => out.push_str("\\t"),
                    '\r' => out.push_str("\\r"),
                    c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}') => {
                        out.push_str(&format!("\\u{:04x}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(yaml_value).collect::<Vec<_>>().join(", ")
        ),
        Value::Null => "null".into(),
        Value::Object(_) => yaml_value(&Value::String(value.to_string())),
        other => other.to_string(),
    }
}

/// Top-level key of a frontmatter line, if the line starts one (`key: ...` at
/// column 0, the key optionally quoted).
pub(crate) fn frontmatter_key(line: &str) -> Option<&str> {
    if line.starts_with([' ', '\t', '#', '-']) {
        return None;
    }
    let (key, _) = line.split_once(':')?;
    let key = key.trim_end();
    let key = key
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .or_else(|| key.strip_prefix('\'').and_then(|k| k.strip_suffix('\'')))
        .unwrap_or(key);
    (!key.is_empty()).then_some(key)
}

/// Set top-level keys of a `SKILL.md` YAML frontmatter to already rendered
/// YAML values. An existing key is replaced in place together with its
/// continuation lines (block scalars, lists, nested maps); a new key goes at
/// the end of the block. Without frontmatter, one is added.
pub fn set_frontmatter(content: &str, sets: &[(&str, String)]) -> String {
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let trimmed = content.trim_start();
    let lead = &content[..content.len() - trimmed.len()];
    let block = trimmed.strip_prefix("---").and_then(|rest| {
        let body = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))?;
        let end = if body.starts_with("---") {
            0
        } else {
            body.find("\n---")? + 1
        };
        Some((&body[..end], &body[end..]))
    });
    let Some((fm, tail)) = block else {
        let mut out = format!("---{eol}");
        for (key, value) in sets {
            out.push_str(&format!("{key}: {value}{eol}"));
        }
        out.push_str(&format!("---{eol}"));
        out.push_str(content);
        return out;
    };
    // Group lines by the top-level key that owns them.
    let mut groups: Vec<(Option<String>, Vec<&str>)> = Vec::new();
    for line in fm.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        match frontmatter_key(bare) {
            Some(key) => groups.push((Some(key.to_string()), vec![line])),
            None => match groups.last_mut() {
                Some((_, lines)) => lines.push(line),
                None => groups.push((None, vec![line])),
            },
        }
    }
    let mut out = String::from(lead);
    out.push_str("---");
    out.push_str(eol);
    let mut done = std::collections::BTreeSet::new();
    for (key, lines) in &groups {
        let set = key
            .as_deref()
            .and_then(|k| sets.iter().find(|(name, _)| *name == k));
        match set {
            Some((name, value)) => {
                // Only the first occurrence is kept; a duplicate key is dropped.
                if done.insert(*name) {
                    out.push_str(&format!("{name}: {value}{eol}"));
                }
            }
            None => lines.iter().for_each(|l| out.push_str(l)),
        }
    }
    if !fm.is_empty() && !fm.ends_with('\n') {
        out.push_str(eol);
    }
    for (key, value) in sets {
        if !done.contains(key) {
            out.push_str(&format!("{key}: {value}{eol}"));
        }
    }
    out.push_str(tail);
    out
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
    /// `disable-model-invocation: true`: only the user invokes the skill, so
    /// agents keep it out of the model's skill list.
    pub disable_model_invocation: bool,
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
    meta.disable_model_invocation = disable_model_invocation(fm_block);
    Some(meta)
}

/// Whether a frontmatter block sets the top-level `disable-model-invocation`
/// to `true` (a boolean or the quoted text). Read as YAML; a block that is not
/// valid YAML (agents accept, for example, unquoted colons in a description)
/// is read line by line instead.
fn disable_model_invocation(fm_block: &str) -> bool {
    use yaml_rust2::{Yaml, YamlLoader};
    const KEY: &str = "disable-model-invocation";
    if !fm_block.contains(KEY) {
        return false;
    }
    let is_true = |value: &Yaml| match value {
        Yaml::Boolean(value) => *value,
        Yaml::String(text) => text.trim().eq_ignore_ascii_case("true"),
        _ => false,
    };
    if let Ok(docs) = YamlLoader::load_from_str(fm_block) {
        return match docs.first() {
            Some(Yaml::Hash(map)) => map.get(&Yaml::String(KEY.into())).is_some_and(is_true),
            _ => false,
        };
    }
    // The last occurrence wins, as in a YAML parser that accepts duplicates.
    fm_block
        .lines()
        .rev()
        .filter(|line| frontmatter_key(line.trim_end_matches('\r')) == Some(KEY))
        .find_map(|line| {
            let (_, value) = line.split_once(':')?;
            let value = match value.find(" #").or_else(|| value.find("\t#")) {
                Some(comment) => &value[..comment],
                None => value,
            };
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            Some(value.eq_ignore_ascii_case("true"))
        })
        .unwrap_or(false)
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
        assert!(!meta.disable_model_invocation);
    }

    #[test]
    fn parse_frontmatter_reads_disable_model_invocation() {
        for (value, expected) in [("true", true), ("\"true\"", true), ("false", false)] {
            let text =
                format!("---\nname: a\ndescription: d\ndisable-model-invocation: {value}\n---\n");
            let meta = parse_frontmatter(&text).unwrap();
            assert_eq!(meta.disable_model_invocation, expected, "{value}");
        }
        // Only a top-level key counts, not one nested under another.
        let nested = "---\nname: a\nmetadata:\n  disable-model-invocation: true\n---\n";
        assert!(!parse_frontmatter(nested).unwrap().disable_model_invocation);
        // A quoted key, a trailing comment, CRLF and invalid YAML elsewhere.
        for text in [
            "---\nname: a\n\"disable-model-invocation\": true\n---\n",
            "---\nname: a\ndisable-model-invocation: true # manual\n---\n",
            "---\r\nname: a\r\ndisable-model-invocation: 'true'\r\n---\r\n",
            "---\nname: a\ndescription: Use when: x\n'disable-model-invocation': true # only me\n---\n",
        ] {
            assert!(parse_frontmatter(text).unwrap().disable_model_invocation, "{text}");
        }
        for text in [
            "---\nname: a\ndisable-model-invocation: \"false\" # no\n---\n",
            "---\nname: a\ndescription: Use when: x\ndisable-model-invocation: false # true\n---\n",
            "---\nname: a\ndescription: \"disable-model-invocation: true\"\n---\n",
        ] {
            assert!(
                !parse_frontmatter(text).unwrap().disable_model_invocation,
                "{text}"
            );
        }
    }

    #[test]
    fn set_frontmatter_replaces_keys_with_their_continuation_lines() {
        let md = "---\nname: teach\ndescription: >\n  English text\n  more\ndisable-model-invocation: true\nallowed:\n  - a\n---\nBody\n";
        let out = set_frontmatter(
            md,
            &[
                ("name", yaml_value(&serde_json::json!("aprender"))),
                (
                    "description",
                    yaml_value(&serde_json::json!("Enséñame: \"algo\"\nya")),
                ),
                (
                    "disable-model-invocation",
                    yaml_value(&serde_json::json!(false)),
                ),
                ("tags", yaml_value(&serde_json::json!(["x", 2]))),
            ],
        );
        assert_eq!(
            out,
            "---\nname: \"aprender\"\ndescription: \"Enséñame: \\\"algo\\\"\\nya\"\n\
             disable-model-invocation: false\nallowed:\n  - a\ntags: [\"x\", 2]\n---\nBody\n"
        );
        let meta = parse_frontmatter(&out).unwrap();
        assert_eq!(meta.name.as_deref(), Some("aprender"));
    }

    #[test]
    fn set_frontmatter_keeps_crlf_adds_missing_block_and_drops_duplicates() {
        let crlf = "---\r\nname: a\r\nname: b\r\ndescription: d\r\n---\r\nBody\r\n";
        let out = set_frontmatter(crlf, &[("name", "\"c\"".into())]);
        assert_eq!(
            out,
            "---\r\nname: \"c\"\r\ndescription: d\r\n---\r\nBody\r\n"
        );
        let bare = set_frontmatter("Body\n", &[("description", "\"d\"".into())]);
        assert_eq!(bare, "---\ndescription: \"d\"\n---\nBody\n");
        let empty = set_frontmatter("---\n---\nBody\n", &[("k", "1".into())]);
        assert_eq!(empty, "---\nk: 1\n---\nBody\n");
    }

    #[test]
    fn yaml_strings_escape_everything_yaml_could_misread() {
        assert_eq!(yaml_value(&serde_json::json!("true")), "\"true\"");
        assert_eq!(
            yaml_value(&serde_json::json!("a\\b\t\u{7}\u{2028}")),
            "\"a\\\\b\\t\\u0007\\u2028\""
        );
        assert_eq!(yaml_value(&serde_json::json!(1.5)), "1.5");
    }

    #[test]
    fn apply_overlays_renames_and_sets_frontmatter_without_touching_others() {
        use crate::adapters::config::SkillCustomization;
        let base = "---\nname: teach\ndescription: English\n---\nBody\n";
        let mut files = BTreeMap::from([("SKILL.md".to_string(), base.to_string())]);
        let customize = BTreeMap::from([(
            "aprender".to_string(),
            SkillCustomization {
                append: None,
                frontmatter: BTreeMap::from([(
                    "description".to_string(),
                    serde_json::json!("Español"),
                )]),
            },
        )]);
        apply_overlays("aprender", Some("teach"), &mut files, &[], &customize).unwrap();
        assert_eq!(
            files["SKILL.md"],
            "---\nname: \"aprender\"\ndescription: \"Español\"\n---\nBody\n"
        );
        assert!(is_customized("aprender", &[], &customize));
        // Not renamed, not customized: untouched.
        let mut files = BTreeMap::from([("SKILL.md".to_string(), base.to_string())]);
        apply_overlays("teach", None, &mut files, &[], &customize).unwrap();
        assert_eq!(files["SKILL.md"], base);
    }
}
