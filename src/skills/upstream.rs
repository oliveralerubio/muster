//! Upstream skill sources: shallow git checkouts in the user cache, status
//! classification, and the per-machine status cache (`<state>/skills-status.json`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::MusterError;
use crate::hash::sha256_hex;
use crate::manifest::SkillRemote;

/// Lifecycle status of one skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    /// An own skill: nothing upstream to compare with.
    Local,
    UpToDate,
    UpdateAvailable,
    Deprecated,
    UpstreamRemoved,
    /// Never checked, or the last check could not reach the source.
    Unknown,
}

impl SkillStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::UpToDate => "up_to_date",
            Self::UpdateAvailable => "update_available",
            Self::Deprecated => "deprecated",
            Self::UpstreamRemoved => "upstream_removed",
            Self::Unknown => "unknown",
        }
    }

    /// Statuses that need a human decision (the web tab shows a dot).
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            Self::UpdateAvailable | Self::Deprecated | Self::UpstreamRemoved
        )
    }
}

/// What the upstream source says about one skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    /// The source could not be fetched.
    Unreachable,
    /// The source no longer has this skill.
    Missing,
    Present {
        content_hash: String,
        /// `Some(reason)` when SKILL.md frontmatter has `deprecated`.
        deprecated: Option<String>,
    },
}

/// Classify a vendored skill. `locked_hash` is the content hash pinned in
/// `skills.lock` (what was vendored), not the on-disk hash, so local edits
/// never look like upstream updates. Deprecation wins over an update.
pub fn classify(is_local: bool, locked_hash: &str, upstream: &Upstream) -> SkillStatus {
    if is_local {
        return SkillStatus::Local;
    }
    match upstream {
        Upstream::Unreachable => SkillStatus::Unknown,
        Upstream::Missing => SkillStatus::UpstreamRemoved,
        Upstream::Present {
            deprecated: Some(_),
            ..
        } => SkillStatus::Deprecated,
        Upstream::Present { content_hash, .. } if content_hash != locked_hash => {
            SkillStatus::UpdateAvailable
        }
        Upstream::Present { .. } => SkillStatus::UpToDate,
    }
}

/// Standard subdirectory layouts probed (after repo root subdirectories) when
/// `SkillRemote.path` is omitted.
pub const STANDARD_SKILL_PATHS: &[&str] = &["skills", ".agents/skills", ".claude/skills"];

/// If `rel_path` explicitly targets a single skill via its `SKILL.md` file
/// (`"SKILL.md"` or `"<dir>/SKILL.md"`), returns `Some(parent_dir)` (`""` for
/// the repository root).
pub fn single_skill_parent(rel_path: Option<&str>) -> Option<&str> {
    let p = rel_path?.trim_end_matches('/');
    if p == "SKILL.md" {
        Some("")
    } else {
        p.strip_suffix("/SKILL.md")
    }
}

/// Result of discovering skills in a fetched checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkills {
    /// Resolved relative path inside the checkout (`None` for root multi-skill,
    /// `Some("skills")` etc. for standard subdirectories, `Some("SKILL.md")` for
    /// a single-skill root repo, or the explicit `remote.path`).
    pub path: Option<String>,
    /// True when the resolved path itself holds a single `SKILL.md` directly.
    pub single_skill: bool,
    /// Discovered skill names, sorted.
    pub names: Vec<String>,
    /// Other standard roots that also contained skills (only when auto-discovering).
    pub alternatives: Vec<String>,
}

/// A fetched upstream source: a working tree and its commit.
#[derive(Debug, Clone)]
pub struct Checkout {
    pub dir: PathBuf,
    pub commit: String,
}

impl Checkout {
    /// Directory holding one subdirectory per skill (`path` of the remote), or
    /// the skill directory itself when `path` ends with `SKILL.md`.
    pub fn skills_root(&self, remote: &SkillRemote) -> Result<PathBuf, MusterError> {
        self.root_for_path(remote.path.as_deref())
    }

    fn root_for_path(&self, rel_path: Option<&str>) -> Result<PathBuf, MusterError> {
        if let Some(parent) = single_skill_parent(rel_path) {
            return if parent.is_empty() || parent == "." {
                Ok(self.dir.clone())
            } else {
                Ok(self.dir.join(relative(parent, "path")?))
            };
        }
        match rel_path.filter(|p| !p.is_empty() && *p != ".") {
            Some(p) => Ok(self.dir.join(relative(p, "path")?)),
            None => Ok(self.dir.clone()),
        }
    }

    /// `skills_root`, canonicalized and required to stay inside the checkout
    /// (a symlinked `path` must not lead outside it).
    pub fn contained_skills_root(&self, remote: &SkillRemote) -> Result<PathBuf, MusterError> {
        self.contained_path(&remote.name, remote.path.as_deref())
    }

    fn contained_path(
        &self,
        source_name: &str,
        rel_path: Option<&str>,
    ) -> Result<PathBuf, MusterError> {
        let root = self.root_for_path(rel_path)?;
        let missing = |e: std::io::Error| {
            MusterError::Operational(format!(
                "source '{source_name}' has no skills directory {}: {e}",
                rel_path.unwrap_or(".")
            ))
        };
        let canonical = crate::platform::fs::canonicalize(&root).map_err(missing)?;
        let base = crate::platform::fs::canonicalize(&self.dir).map_err(missing)?;
        if !canonical.starts_with(&base) {
            return Err(MusterError::Operational(format!(
                "source '{source_name}': path {} resolves outside the checkout",
                rel_path.unwrap_or(".")
            )));
        }
        Ok(canonical)
    }

    /// Skill names available under the source's `path` (directories with a SKILL.md).
    pub fn skill_names(&self, remote: &SkillRemote) -> Result<Vec<String>, MusterError> {
        let root = self.contained_skills_root(remote)?;
        scan_skill_subdirs(&root, &remote.name, remote.path.as_deref())
    }

    /// Discover skills in `self` for `remote`.
    ///
    /// When `remote.path` is explicitly set, only that path is checked (keeping
    /// exact containment checks). When `remote.path` is omitted, standard
    /// layouts are probed in deterministic priority order:
    /// 1. `./<skill>/SKILL.md` (repo root subdirectories)
    /// 2. `skills/<skill>/SKILL.md`
    /// 3. `.agents/skills/<skill>/SKILL.md`
    /// 4. `.claude/skills/<skill>/SKILL.md`
    /// 5. `./SKILL.md` (single-skill repository at repo root)
    pub fn discover_skills(&self, remote: &SkillRemote) -> Result<DiscoveredSkills, MusterError> {
        if let Some(explicit) = remote.path.as_deref() {
            let root = self.contained_skills_root(remote)?;
            if single_skill_parent(Some(explicit)).is_some() {
                if let Some(single) = read_single_skill_name(&root, &remote.name, explicit)? {
                    return Ok(DiscoveredSkills {
                        path: Some(explicit.to_string()),
                        single_skill: true,
                        names: vec![single?],
                        alternatives: Vec::new(),
                    });
                }
                return Ok(DiscoveredSkills {
                    path: Some(explicit.to_string()),
                    single_skill: true,
                    names: Vec::new(),
                    alternatives: Vec::new(),
                });
            }
            let names = scan_skill_subdirs(&root, &remote.name, Some(explicit))?;
            if !names.is_empty() {
                return Ok(DiscoveredSkills {
                    path: Some(explicit.to_string()),
                    single_skill: false,
                    names,
                    alternatives: Vec::new(),
                });
            }
            if let Some(single) = read_single_skill_name(&root, &remote.name, explicit)? {
                let trimmed = explicit.trim_end_matches('/');
                let marker = if trimmed.is_empty() || trimmed == "." {
                    "SKILL.md".to_string()
                } else {
                    format!("{trimmed}/SKILL.md")
                };
                return Ok(DiscoveredSkills {
                    path: Some(marker),
                    single_skill: true,
                    names: vec![single?],
                    alternatives: Vec::new(),
                });
            }
            return Ok(DiscoveredSkills {
                path: Some(explicit.to_string()),
                single_skill: false,
                names: Vec::new(),
                alternatives: Vec::new(),
            });
        }

        let base = self.contained_path(&remote.name, None)?;
        let mut candidates: Vec<(Option<String>, bool, Vec<String>, String)> = Vec::new();

        // 1. Repo root subdirectories (`./<skill>/SKILL.md`)
        let root_names = scan_skill_subdirs(&base, &remote.name, None)?;
        if !root_names.is_empty() {
            candidates.push((None, false, root_names, ".".to_string()));
        }

        // 2-4. Standard subdirectories (`skills`, `.agents/skills`, `.claude/skills`)
        for &candidate in STANDARD_SKILL_PATHS {
            let raw_path = self.dir.join(candidate);
            let canonical = match crate::platform::fs::canonicalize(&raw_path) {
                Ok(p) => p,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };
            if !canonical.starts_with(&base) {
                return Err(MusterError::Operational(format!(
                    "source '{}': path {candidate} resolves outside the checkout",
                    remote.name
                )));
            }
            if !crate::platform::is_dir(&canonical) {
                continue;
            }
            let names = scan_skill_subdirs(&canonical, &remote.name, Some(candidate))?;
            if !names.is_empty() {
                candidates.push((
                    Some(candidate.to_string()),
                    false,
                    names,
                    candidate.to_string(),
                ));
            }
        }

        // 5. Single-skill repository with `SKILL.md` directly at the repo root
        if let Some(single) = read_single_skill_name(&base, &remote.name, ".")? {
            match single {
                Ok(name) => {
                    candidates.push((
                        Some("SKILL.md".to_string()),
                        true,
                        vec![name],
                        "SKILL.md".to_string(),
                    ));
                }
                Err(err) if candidates.is_empty() => return Err(err),
                Err(_) => {}
            }
        }

        if candidates.is_empty() {
            return Ok(DiscoveredSkills {
                path: None,
                single_skill: false,
                names: Vec::new(),
                alternatives: Vec::new(),
            });
        }

        // When specific skills were requested (`@skill` or `--include`), prefer
        // the highest-priority standard root that contains all of them so a
        // requested skill in another standard layout is not hidden.
        let chosen_idx = if !remote.include.is_empty() {
            candidates
                .iter()
                .position(|(_, _, names, _)| remote.include.iter().all(|req| names.contains(req)))
                .unwrap_or(0)
        } else {
            0
        };

        let (path, single_skill, names, _) = candidates.remove(chosen_idx);
        let alternatives = candidates
            .into_iter()
            .map(|(_, _, _, label)| label)
            .collect();
        Ok(DiscoveredSkills {
            path,
            single_skill,
            names,
            alternatives,
        })
    }
}

fn scan_skill_subdirs(
    root: &Path,
    source_name: &str,
    rel_path: Option<&str>,
) -> Result<Vec<String>, MusterError> {
    let entries = crate::platform::fs::read_dir(root).map_err(|e| {
        MusterError::Operational(format!(
            "source '{source_name}' has no skills directory {}: {e}",
            rel_path.unwrap_or(".")
        ))
    })?;
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        let has_skill_md = crate::platform::fs::symlink_metadata(entry.path().join("SKILL.md"))
            .is_ok_and(|m| m.file_type().is_file());
        if is_dir && !super::is_ignored_skill_name(&name, true) && has_skill_md {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Check if `root/SKILL.md` exists as a regular file and validate its
/// frontmatter `name`. Returns `Ok(None)` when there is no `SKILL.md` at `root`.
fn read_single_skill_name(
    root: &Path,
    source_name: &str,
    rel_label: &str,
) -> Result<Option<Result<String, MusterError>>, MusterError> {
    let skill_md_path = root.join("SKILL.md");
    let meta = match crate::platform::fs::symlink_metadata(&skill_md_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(MusterError::Operational(format!(
                "{}: {e}",
                skill_md_path.display()
            )))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(MusterError::Operational(format!(
            "source '{source_name}': SKILL.md under {rel_label} cannot be a symlink"
        )));
    }
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    let text = crate::platform::fs::read_to_string(&skill_md_path)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", skill_md_path.display())))?;
    let Some(name) = super::parse_frontmatter(&text).and_then(|fm| fm.name) else {
        return Ok(Some(Err(MusterError::Usage(format!(
            "source '{source_name}': root SKILL.md must declare a valid skill 'name' in frontmatter"
        )))));
    };
    match super::validate_skill_name(&name) {
        Ok(valid) => Ok(Some(Ok(valid))),
        Err(e) => Ok(Some(Err(e))),
    }
}

/// Seam over the network so status logic is testable without git.
pub trait UpstreamFetcher {
    fn fetch(&self, remote: &SkillRemote) -> Result<Checkout, MusterError>;
}

/// Shallow git checkouts in `$XDG_CACHE_HOME/muster/skill-sources/`, one
/// directory per URL and ref: fetching one ref never changes the files that
/// were checked out for another.
pub struct GitFetcher {
    pub cache_dir: PathBuf,
}

impl GitFetcher {
    pub fn from_env() -> Result<Self, MusterError> {
        Ok(Self {
            cache_dir: cache_root()?.join("skill-sources"),
        })
    }

    pub fn checkout_dir(&self, url: &str, git_ref: Option<&str>) -> PathBuf {
        let key = match git_ref {
            None => url.to_string(),
            Some(git_ref) => format!("{url}\0{git_ref}"),
        };
        self.cache_dir.join(&sha256_hex(key.as_bytes())[..16])
    }
}

impl UpstreamFetcher for GitFetcher {
    fn fetch(&self, remote: &SkillRemote) -> Result<Checkout, MusterError> {
        let dir = self.checkout_dir(&remote.url, remote.git_ref.as_deref());
        let commit = crate::git::shallow_fetch(&remote.url, remote.git_ref.as_deref(), &dir)?;
        Ok(Checkout { dir, commit })
    }
}

/// `$XDG_CACHE_HOME/muster`, else `$HOME/.cache/muster`.
fn cache_root() -> Result<PathBuf, MusterError> {
    let env = |v: &str| {
        crate::platform::env::var_os(v)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    if let Some(base) = env("XDG_CACHE_HOME") {
        return Ok(base.join("muster"));
    }
    env("HOME")
        .map(|h| h.join(".cache").join("muster"))
        .ok_or_else(|| MusterError::Operational("HOME is not set".into()))
}

/// `p` as a relative path that cannot escape its base directory.
pub fn relative<'a>(p: &'a str, key: &str) -> Result<&'a Path, MusterError> {
    let path = Path::new(p);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(MusterError::Usage(format!(
            "{key} `{p}` must be a relative path without `..`"
        )));
    }
    Ok(path)
}

/// Last check of one skill on this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedStatus {
    pub status: SkillStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_commit: Option<String>,
    pub checked_at: String,
}

/// `<state>/skills-status.json`: per-machine, never committed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub skills: BTreeMap<String, CachedStatus>,
}

pub const STATUS_FILE: &str = "skills-status.json";

impl StatusCache {
    /// A missing or unreadable cache is an empty one (it is only a hint).
    pub fn load(state_dir: &Path) -> Self {
        crate::platform::fs::read_to_string(state_dir.join(STATUS_FILE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), MusterError> {
        let io =
            |e: std::io::Error| MusterError::Operational(format!("{}: {e}", state_dir.display()));
        crate::lock::create_private_dir(state_dir)?;
        let text = serde_json::to_string_pretty(self).expect("status cache serializes");
        crate::platform::fs::write(state_dir.join(STATUS_FILE), text).map_err(io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present(hash: &str, deprecated: Option<&str>) -> Upstream {
        Upstream::Present {
            content_hash: hash.into(),
            deprecated: deprecated.map(str::to_owned),
        }
    }

    #[test]
    fn classification_table() {
        let cases = [
            (true, "h", present("x", None), SkillStatus::Local),
            (true, "h", Upstream::Missing, SkillStatus::Local),
            (false, "h", Upstream::Unreachable, SkillStatus::Unknown),
            (false, "h", Upstream::Missing, SkillStatus::UpstreamRemoved),
            (false, "h", present("h", None), SkillStatus::UpToDate),
            (false, "h", present("x", None), SkillStatus::UpdateAvailable),
            (false, "h", present("h", Some("")), SkillStatus::Deprecated),
            // Deprecation wins over an available update.
            (
                false,
                "h",
                present("x", Some("use y")),
                SkillStatus::Deprecated,
            ),
        ];
        for (is_local, hash, upstream, expected) in cases {
            assert_eq!(
                classify(is_local, hash, &upstream),
                expected,
                "{is_local} {hash} {upstream:?}"
            );
        }
    }

    #[test]
    fn attention_statuses() {
        assert!(SkillStatus::UpdateAvailable.needs_attention());
        assert!(SkillStatus::Deprecated.needs_attention());
        assert!(SkillStatus::UpstreamRemoved.needs_attention());
        assert!(!SkillStatus::UpToDate.needs_attention());
        assert!(!SkillStatus::Local.needs_attention());
        assert!(!SkillStatus::Unknown.needs_attention());
    }

    #[test]
    fn relative_paths_cannot_escape() {
        assert!(relative("skills", "path").is_ok());
        assert!(relative("../x", "path").is_err());
        assert!(relative("/abs", "path").is_err());
    }

    fn remote_with_path(path: Option<&str>) -> SkillRemote {
        SkillRemote {
            name: "test-source".into(),
            url: "https://example.com/org/skills.git".into(),
            git_ref: None,
            path: path.map(str::to_owned),
            include: Vec::new(),
            exclude: Vec::new(),
            rename: Default::default(),
        }
    }

    fn write_file(base: &Path, rel: &str, content: &str) {
        let path = base.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn discover_skills_probes_standard_layouts_in_priority_order() {
        // 1. Repo root subdirs beat `skills/` and report alternatives.
        let dir = tempfile::TempDir::new().unwrap();
        write_file(
            dir.path(),
            "alpha/SKILL.md",
            "---\nname: alpha\ndescription: A\n---\n",
        );
        write_file(
            dir.path(),
            "skills/beta/SKILL.md",
            "---\nname: beta\ndescription: B\n---\n",
        );
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let found = checkout.discover_skills(&remote_with_path(None)).unwrap();
        assert_eq!(found.path, None);
        assert!(!found.single_skill);
        assert_eq!(found.names, vec!["alpha"]);
        assert_eq!(found.alternatives, vec!["skills"]);

        // 2. `skills/` beats `.agents/skills` and `.claude/skills`.
        let dir = tempfile::TempDir::new().unwrap();
        write_file(
            dir.path(),
            "skills/pdf/SKILL.md",
            "---\nname: pdf\ndescription: PDF\n---\n",
        );
        write_file(
            dir.path(),
            ".agents/skills/other/SKILL.md",
            "---\nname: other\ndescription: Other\n---\n",
        );
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let found = checkout.discover_skills(&remote_with_path(None)).unwrap();
        assert_eq!(found.path.as_deref(), Some("skills"));
        assert_eq!(found.names, vec!["pdf"]);
        assert_eq!(found.alternatives, vec![".agents/skills"]);

        // 3. `.agents/skills` beats `.claude/skills`.
        let dir = tempfile::TempDir::new().unwrap();
        write_file(
            dir.path(),
            ".agents/skills/agent-skill/SKILL.md",
            "---\nname: agent-skill\ndescription: Agent\n---\n",
        );
        write_file(
            dir.path(),
            ".claude/skills/claude-skill/SKILL.md",
            "---\nname: claude-skill\ndescription: Claude\n---\n",
        );
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let found = checkout.discover_skills(&remote_with_path(None)).unwrap();
        assert_eq!(found.path.as_deref(), Some(".agents/skills"));
        assert_eq!(found.names, vec!["agent-skill"]);
        assert_eq!(found.alternatives, vec![".claude/skills"]);

        // 4. `.claude/skills` beats single-skill root `SKILL.md`.
        let dir = tempfile::TempDir::new().unwrap();
        write_file(
            dir.path(),
            ".claude/skills/claude-skill/SKILL.md",
            "---\nname: claude-skill\ndescription: Claude\n---\n",
        );
        write_file(
            dir.path(),
            "SKILL.md",
            "---\nname: root-skill\ndescription: Root\n---\n",
        );
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let found = checkout.discover_skills(&remote_with_path(None)).unwrap();
        assert_eq!(found.path.as_deref(), Some(".claude/skills"));
        assert_eq!(found.names, vec!["claude-skill"]);
        assert_eq!(found.alternatives, vec!["SKILL.md"]);

        // 5. Single-skill root `SKILL.md` is discovered when no standard subdirs exist.
        let dir = tempfile::TempDir::new().unwrap();
        write_file(
            dir.path(),
            "SKILL.md",
            "---\nname: solo-skill\ndescription: Solo\n---\nBody\n",
        );
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let found = checkout.discover_skills(&remote_with_path(None)).unwrap();
        assert_eq!(found.path.as_deref(), Some("SKILL.md"));
        assert!(found.single_skill);
        assert_eq!(found.names, vec!["solo-skill"]);
        assert!(found.alternatives.is_empty());
    }

    #[test]
    fn discover_skills_rejects_root_skill_md_without_valid_name() {
        let dir = tempfile::TempDir::new().unwrap();
        write_file(dir.path(), "SKILL.md", "---\ndescription: No name\n---\n");
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let err = checkout
            .discover_skills(&remote_with_path(None))
            .unwrap_err();
        assert!(matches!(err, MusterError::Usage(_)), "{err:?}");

        write_file(
            dir.path(),
            "SKILL.md",
            "---\nname: ../evil\ndescription: Bad\n---\n",
        );
        let err = checkout
            .discover_skills(&remote_with_path(None))
            .unwrap_err();
        assert!(matches!(err, MusterError::Usage(_)), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn discover_skills_rejects_symlink_escape_in_standard_dirs_and_root_skill_md() {
        let outside = tempfile::TempDir::new().unwrap();
        write_file(
            outside.path(),
            "evil/SKILL.md",
            "---\nname: evil\ndescription: Evil\n---\n",
        );
        let dir = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("skills")).unwrap();
        let checkout = Checkout {
            dir: dir.path().to_path_buf(),
            commit: "abc".into(),
        };
        let err = checkout
            .discover_skills(&remote_with_path(None))
            .unwrap_err();
        assert!(err.to_string().contains("outside the checkout"), "{err:?}");

        let dir2 = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("evil/SKILL.md"),
            dir2.path().join("SKILL.md"),
        )
        .unwrap();
        let checkout2 = Checkout {
            dir: dir2.path().to_path_buf(),
            commit: "abc".into(),
        };
        let err = checkout2
            .discover_skills(&remote_with_path(None))
            .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err:?}");
    }
}
