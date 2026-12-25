//! Skills lifecycle domain logic: reading a skill from its upstream source,
//! caching one checkout per source, and deciding what `skill update` does.
//!
//! It also owns the two lifecycle operations, `check` and
//! `plan_update` + `apply_update`, over explicit paths, manifest, lock and an
//! [`UpstreamFetcher`]. They return typed findings; the command handlers in
//! `commands/skill.rs` (and `sync`, for auto-update) only translate those into
//! diagnostics, prompts, team commits and JSON. The per-machine status cache
//! rules live here and nowhere else.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::errors::MusterError;
use crate::manifest::{Manifest, SkillRemote};

use super::lock::{LockEntry, SkillsLock};
use super::upstream::{
    classify, single_skill_parent, CachedStatus, Checkout, SkillStatus, StatusCache, Upstream,
    UpstreamFetcher,
};
use super::{
    contained, content_hash, parse_frontmatter, read_skill_files, validate_skill_name, write_skill,
    FrontmatterMetadata,
};

/// One skill as fetched from its upstream source.
#[derive(Debug, Clone)]
pub struct UpstreamSkill {
    pub files: BTreeMap<String, String>,
    pub hash: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub deprecated: Option<String>,
}

impl UpstreamSkill {
    /// The upstream state this skill represents, for status classification.
    pub fn upstream(&self) -> Upstream {
        Upstream::Present {
            content_hash: self.hash.clone(),
            deprecated: self.deprecated.clone(),
        }
    }
}

fn resolve_upstream_skill(
    checkout: &Checkout,
    remote: &SkillRemote,
    name: &str,
) -> Result<Option<(PathBuf, FrontmatterMetadata)>, MusterError> {
    let root = checkout.contained_skills_root(remote)?;
    let valid_single_component = !name.is_empty()
        && !name.contains(['/', '\\'])
        && Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !valid_single_component {
        return Ok(None);
    }

    if single_skill_parent(remote.path.as_deref()).is_some() {
        // Single-skill source (`SKILL.md` or `<dir>/SKILL.md`): never fall back
        // to or switch to a `<name>/SKILL.md` child directory.
        let root_md = root.join("SKILL.md");
        if crate::platform::fs::symlink_metadata(&root_md).is_ok_and(|m| m.file_type().is_file()) {
            if let Ok(skill_md) = crate::platform::fs::read_to_string(&root_md) {
                if let Some(meta) = parse_frontmatter(&skill_md) {
                    if meta.name.as_deref() == Some(name) && validate_skill_name(name).is_ok() {
                        return Ok(Some((root, meta)));
                    }
                }
            }
        }
        return Ok(None);
    }

    let child_dir = root.join(name);
    if crate::platform::fs::symlink_metadata(&child_dir).is_ok_and(|m| m.file_type().is_dir())
        && crate::platform::fs::symlink_metadata(child_dir.join("SKILL.md"))
            .is_ok_and(|m| m.file_type().is_file())
    {
        if let Ok(skill_md) = crate::platform::fs::read_to_string(child_dir.join("SKILL.md")) {
            let meta = parse_frontmatter(&skill_md).unwrap_or_default();
            return Ok(Some((child_dir, meta)));
        }
    }

    Ok(None)
}

/// Read only `SKILL.md` frontmatter metadata for `name` from `checkout`,
/// without reading companion files (so binary assets never fail `--list`).
pub fn read_upstream_metadata(
    checkout: &Checkout,
    remote: &SkillRemote,
    name: &str,
) -> Result<Option<FrontmatterMetadata>, MusterError> {
    Ok(resolve_upstream_skill(checkout, remote, name)?.map(|(_, meta)| meta))
}

/// Read skill `name` from `checkout`. Supports both standard `<root>/<name>/SKILL.md`
/// layouts and single-skill repositories marked with `path = "SKILL.md"` (or
/// `"<dir>/SKILL.md"`). Returns `Ok(None)` when upstream no longer has it.
pub fn read_upstream(
    checkout: &Checkout,
    remote: &SkillRemote,
    name: &str,
) -> Result<Option<UpstreamSkill>, MusterError> {
    let Some((dir, meta)) = resolve_upstream_skill(checkout, remote, name)? else {
        return Ok(None);
    };
    let files = read_skill_files(&dir)?;
    Ok(Some(UpstreamSkill {
        hash: content_hash(&files),
        files,
        description: meta.description,
        version: meta.version,
        deprecated: meta.deprecated,
    }))
}

/// The declared upstream sources of a manifest.
pub fn remotes(manifest: &Manifest) -> Vec<SkillRemote> {
    manifest
        .agents
        .as_ref()
        .and_then(|a| a.skills.as_ref())
        .map(|s| s.remote.clone())
        .unwrap_or_default()
}

/// Sources fetched at once. A fetch waits for the network, so the number of
/// cores does not matter. Sources often share one host, and OpenSSH starts to
/// refuse connections at 10 pending logins (`MaxStartups`): stay below that.
#[cfg(feature = "native")]
const MAX_PARALLEL_FETCHES: usize = 8;

/// Fetch each source at most once.
pub struct Sources<'a> {
    remotes: Vec<SkillRemote>,
    fetcher: &'a dyn UpstreamFetcher,
    fetched: BTreeMap<String, Result<Checkout, String>>,
}

impl<'a> Sources<'a> {
    pub fn new(manifest: &Manifest, fetcher: &'a dyn UpstreamFetcher) -> Self {
        Self::from_remotes(remotes(manifest), fetcher)
    }

    /// Sources that `muster.toml` may not declare yet. Names must be unique.
    pub fn from_remotes(remotes: Vec<SkillRemote>, fetcher: &'a dyn UpstreamFetcher) -> Self {
        Self {
            remotes,
            fetcher,
            fetched: BTreeMap::new(),
        }
    }

    pub fn remote(&self, origin: &str) -> Option<&SkillRemote> {
        self.remotes.iter().find(|r| r.name == origin)
    }

    /// Pre-fetch every source a check or update of all skills reads.
    pub fn prefetch_followed(&mut self, lock: &SkillsLock, fetcher: &(dyn UpstreamFetcher + Sync)) {
        let origins: BTreeSet<String> = lock
            .skills
            .iter()
            .filter(|e| !e.is_local())
            .map(|e| e.origin.clone())
            .chain(
                self.remotes
                    .iter()
                    .filter(|r| r.follows_all())
                    .map(|r| r.name.clone()),
            )
            .collect();
        let origins: Vec<&str> = origins.iter().map(String::as_str).collect();
        self.prefetch_parallel(&origins, fetcher);
    }

    /// Pre-fetch a batch of origins in parallel (deduplicated by repository URL
    /// and git ref, so multiple origins pointing to the same repo fetch only once).
    pub fn prefetch_parallel(&mut self, origins: &[&str], fetcher: &(dyn UpstreamFetcher + Sync)) {
        let mut by_key: BTreeMap<(String, Option<String>), (SkillRemote, Vec<String>)> =
            BTreeMap::new();
        for &origin in origins {
            if self.fetched.contains_key(origin) {
                continue;
            }
            if let Some(remote) = self.remote(origin).cloned() {
                let key = (remote.url.clone(), remote.git_ref.clone());
                let entry = by_key.entry(key).or_insert_with(|| (remote, Vec::new()));
                if !entry.1.iter().any(|n| n == origin) {
                    entry.1.push(origin.to_string());
                }
            }
        }
        let work: Vec<(SkillRemote, Vec<String>)> = by_key.into_values().collect();
        if work.is_empty() || (work.len() == 1 && work[0].1.len() <= 1) {
            return;
        }
        #[cfg(feature = "native")]
        let results: Vec<(Vec<String>, Result<Checkout, String>)> = {
            use std::sync::atomic::{AtomicUsize, Ordering};
            // Every ref of a URL uses the same checkout directory: one worker
            // fetches them all, in order.
            let groups: Vec<_> = work.chunk_by(|a, b| a.0.url == b.0.url).collect();
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                let handles: Vec<_> = (0..MAX_PARALLEL_FETCHES.min(groups.len()))
                    .map(|_| {
                        s.spawn(|| {
                            let mut done = Vec::new();
                            while let Some(group) = groups.get(next.fetch_add(1, Ordering::Relaxed))
                            {
                                for (remote, names) in *group {
                                    match fetcher.fetch(remote) {
                                        // Git could not start: too many open files or
                                        // processes. `checkout` tries again, alone.
                                        Err(MusterError::Unavailable(_)) => {}
                                        fetched => done.push((
                                            names.clone(),
                                            fetched.map_err(|e| e.to_string()),
                                        )),
                                    }
                                }
                            }
                            done
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("skill fetch worker panicked"))
                    .collect()
            })
        };
        #[cfg(not(feature = "native"))]
        let results: Vec<(Vec<String>, Result<Checkout, String>)> = work
            .into_iter()
            .map(|(remote, names)| (names, fetcher.fetch(&remote).map_err(|e| e.to_string())))
            .collect();
        for (names, res) in results {
            for name in names {
                self.fetched.insert(name, res.clone());
            }
        }
    }

    /// The checkout of `origin`, or why it is unavailable. A failed fetch is
    /// cached too, so an unreachable source is tried once per run.
    pub fn checkout(&mut self, origin: &str) -> Result<(SkillRemote, Checkout), String> {
        let remote = self
            .remote(origin)
            .cloned()
            .ok_or_else(|| format!("source '{origin}' is no longer declared in muster.toml"))?;
        let fetcher = self.fetcher;
        let fetched = self
            .fetched
            .entry(origin.to_string())
            .or_insert_with(|| fetcher.fetch(&remote).map_err(|e| e.to_string()));
        fetched.clone().map(|c| (remote, c))
    }
}

/// A skill published in a source followed as a whole and not vendored yet.
#[derive(Debug, Clone)]
struct NewSkill {
    /// Local name.
    name: String,
    /// Upstream directory name when the skill is vendored under another name.
    upstream: Option<String>,
    origin: String,
    commit: String,
    skill: UpstreamSkill,
}

/// Skills that sources without `include` offer and the lock does not have.
/// Excluded and already deprecated ones are left out. A problem with one skill
/// or source is a diagnostic: it never blocks the others.
fn discover_new(
    lock: &SkillsLock,
    sources: &mut Sources<'_>,
) -> (Vec<NewSkill>, Vec<UpdateDiagnostic>) {
    let mut found: Vec<NewSkill> = Vec::new();
    let mut diagnostics = Vec::new();
    let origins: Vec<String> = sources
        .remotes
        .iter()
        .filter(|r| r.follows_all())
        .map(|r| r.name.clone())
        .collect();
    for origin in origins {
        let listed = sources.checkout(&origin).and_then(|(remote, checkout)| {
            let names = checkout.skill_names(&remote).map_err(|e| e.to_string())?;
            Ok((remote, checkout, names))
        });
        let (remote, checkout, names) = match listed {
            Ok(listed) => listed,
            Err(why) => {
                diagnostics.push(UpdateDiagnostic::SourceUnreachable { origin, why });
                continue;
            }
        };
        for upstream_name in names {
            let vendored = lock
                .skills
                .iter()
                .any(|e| e.origin == origin && e.upstream_name() == upstream_name);
            if vendored || remote.exclude.contains(&upstream_name) {
                continue;
            }
            let read = validate_skill_name(&upstream_name)
                .and_then(|_| read_upstream(&checkout, &remote, &upstream_name));
            let skill = match read {
                Ok(Some(skill)) if skill.deprecated.is_none() => skill,
                Ok(_) => continue,
                Err(e) => {
                    diagnostics.push(UpdateDiagnostic::NewSkillInvalid {
                        name: upstream_name,
                        origin: origin.clone(),
                        why: e.to_string(),
                    });
                    continue;
                }
            };
            let name = remote.local_name(&upstream_name).to_string();
            if lock.get(&name).is_some() || found.iter().any(|n| n.name == name) {
                diagnostics.push(UpdateDiagnostic::NewSkillNameTaken {
                    name,
                    upstream: upstream_name,
                    origin: origin.clone(),
                });
                continue;
            }
            found.push(NewSkill {
                upstream: (name != upstream_name).then_some(upstream_name),
                name,
                origin: origin.clone(),
                commit: checkout.commit.clone(),
                skill,
            });
        }
    }
    (found, diagnostics)
}

/// What `skill update` should do with one subscribed skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    /// Disk, lock and upstream agree: nothing to apply.
    UpToDate,
    /// Vendor the upstream content and re-pin the lock.
    ApplyUpdate,
    /// Local edits would be overwritten and `--force` was not given.
    SkipModified,
    /// The source no longer has the skill.
    SkipUpstreamRemoved,
}

/// Decide the update action from the three content hashes.
///
/// - `locked_hash`: what `skills.lock` pins.
/// - `disk_hash`: what is vendored on disk now.
/// - `upstream_hash`: what the source offers now (`None` if removed upstream).
pub fn evaluate_update_action(
    locked_hash: &str,
    disk_hash: &str,
    upstream_hash: Option<&str>,
    force: bool,
) -> UpdateAction {
    let Some(upstream_hash) = upstream_hash else {
        return UpdateAction::SkipUpstreamRemoved;
    };
    if upstream_hash == disk_hash && upstream_hash == locked_hash {
        return UpdateAction::UpToDate;
    }
    if disk_hash != locked_hash && disk_hash != upstream_hash && !force {
        return UpdateAction::SkipModified;
    }
    UpdateAction::ApplyUpdate
}

// ---------------------------------------------------------------------------
// Status cache (the only place that decides what is remembered)
// ---------------------------------------------------------------------------

/// Classify a subscribed skill against what upstream offers, and remember the
/// result in `cache`. An `Unknown` result (unreachable source) is returned but
/// never stored, so the last known status survives an offline check.
pub fn observe(
    cache: &mut StatusCache,
    name: &str,
    locked_hash: &str,
    upstream: &Upstream,
    reason: Option<String>,
    upstream_commit: Option<String>,
    checked_at: &str,
) -> SkillStatus {
    let status = classify(false, locked_hash, upstream);
    if status != SkillStatus::Unknown {
        cache.skills.insert(
            name.to_string(),
            CachedStatus {
                status,
                reason,
                upstream_commit,
                checked_at: checked_at.to_string(),
            },
        );
    }
    status
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

/// Which skills `check` looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckTarget {
    All,
    Named(String),
}

/// The result of checking one locked skill.
#[derive(Debug, Clone)]
pub struct CheckedSkill {
    pub name: String,
    pub origin: String,
    pub status: SkillStatus,
    pub reason: Option<String>,
    /// The commit pinned in `skills.lock`.
    pub commit: Option<String>,
    pub upstream_commit: Option<String>,
    pub upstream_version: Option<String>,
    /// The cached status from before this check (reported when `Unknown`).
    pub last_known: Option<String>,
}

/// Something the caller should surface, in the order it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckFinding {
    /// A source could not be read; reported once per origin.
    SourceUnreachable { origin: String, why: String },
    /// The status of one subscribed skill (own skills have none).
    Status {
        name: String,
        status: SkillStatus,
        reason: Option<String>,
    },
    /// A source followed as a whole published a skill that is not vendored yet.
    NewSkill { name: String, origin: String },
}

#[derive(Debug, Clone)]
pub struct CheckReport {
    pub checked_at: String,
    pub skills: Vec<CheckedSkill>,
    pub findings: Vec<CheckFinding>,
}

/// Compare every (or one) locked skill with its upstream source and refresh
/// the status cache in `state_dir`.
pub fn check(
    target: &CheckTarget,
    manifest: &Manifest,
    lock: &SkillsLock,
    fetcher: &dyn UpstreamFetcher,
    state_dir: &Path,
    checked_at: &str,
) -> Result<CheckReport, MusterError> {
    let mut sources = Sources::new(manifest, fetcher);
    check_with_sources(target, lock, &mut sources, state_dir, checked_at)
}

pub fn check_with_sources(
    target: &CheckTarget,
    lock: &SkillsLock,
    sources: &mut Sources<'_>,
    state_dir: &Path,
    checked_at: &str,
) -> Result<CheckReport, MusterError> {
    let only = match target {
        CheckTarget::All => None,
        CheckTarget::Named(name) => {
            let name = validate_skill_name(name)?;
            if lock.get(&name).is_none() {
                return Err(MusterError::Usage(format!(
                    "skill '{name}' is not in skills.lock"
                )));
            }
            Some(name)
        }
    };
    let mut cache = StatusCache::load(state_dir);
    let mut reported_unreachable = BTreeSet::new();
    let mut skills = Vec::new();
    let mut findings = Vec::new();
    for entry in &lock.skills {
        if only.as_ref().is_some_and(|n| n != &entry.name) {
            continue;
        }
        if entry.is_local() {
            skills.push(CheckedSkill {
                name: entry.name.clone(),
                origin: entry.origin.clone(),
                status: SkillStatus::Local,
                reason: None,
                commit: None,
                upstream_commit: None,
                upstream_version: None,
                last_known: None,
            });
            continue;
        }
        let mut unreachable = |origin: &str, why: String| {
            if reported_unreachable.insert(origin.to_string()) {
                findings.push(CheckFinding::SourceUnreachable {
                    origin: origin.to_string(),
                    why,
                });
            }
        };
        let (upstream, skill, commit) = match sources.checkout(&entry.origin) {
            Ok((remote, checkout)) => {
                match read_upstream(&checkout, &remote, entry.upstream_name()) {
                    Ok(Some(skill)) => (skill.upstream(), Some(skill), Some(checkout.commit)),
                    Ok(None) => (Upstream::Missing, None, Some(checkout.commit)),
                    Err(e) => {
                        unreachable(&entry.origin, e.to_string());
                        (Upstream::Unreachable, None, None)
                    }
                }
            }
            Err(e) => {
                unreachable(&entry.origin, e);
                (Upstream::Unreachable, None, None)
            }
        };
        let reason = skill.as_ref().and_then(|s| s.deprecated.clone());
        let last_known = cache
            .skills
            .get(&entry.name)
            .map(|c| c.status.as_str().to_string());
        let status = observe(
            &mut cache,
            &entry.name,
            &entry.content_hash,
            &upstream,
            reason.clone(),
            commit.clone(),
            checked_at,
        );
        findings.push(CheckFinding::Status {
            name: entry.name.clone(),
            status,
            reason: reason.clone(),
        });
        skills.push(CheckedSkill {
            name: entry.name.clone(),
            origin: entry.origin.clone(),
            status,
            reason,
            commit: entry.commit.clone(),
            upstream_commit: commit,
            upstream_version: skill.and_then(|s| s.version),
            last_known,
        });
    }
    if only.is_none() {
        let (new, diagnostics) = discover_new(lock, sources);
        // Problems with one new skill are reported by `plan_update`.
        for d in diagnostics {
            if let UpdateDiagnostic::SourceUnreachable { origin, why } = d {
                if reported_unreachable.insert(origin.clone()) {
                    findings.push(CheckFinding::SourceUnreachable { origin, why });
                }
            }
        }
        findings.extend(new.into_iter().map(|n| CheckFinding::NewSkill {
            name: n.name,
            origin: n.origin,
        }));
    }
    cache.checked_at = Some(checked_at.to_string());
    cache.skills.retain(|name, _| lock.get(name).is_some());
    cache.save(state_dir)?;
    Ok(CheckReport {
        checked_at: checked_at.to_string(),
        skills,
        findings,
    })
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

/// Which skills `plan_update` considers. A named skill makes every refusal an
/// error; `All` turns them into skipped entries with a warning finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateSelection {
    All,
    Named(String),
}

/// Per-file change from the vendored copy to the upstream one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiff {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

impl SkillDiff {
    pub fn between(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Self {
        let normalize = |s: &str| s.replace("\r\n", "\n");
        Self {
            added: new
                .keys()
                .filter(|k| !old.contains_key(*k))
                .cloned()
                .collect(),
            changed: new
                .iter()
                .filter(|(k, v)| old.get(*k).is_some_and(|o| normalize(o) != normalize(v)))
                .map(|(k, _)| k.clone())
                .collect(),
            removed: old
                .keys()
                .filter(|k| !new.contains_key(*k))
                .cloned()
                .collect(),
        }
    }
}

/// One skill that `apply_update` will vendor.
#[derive(Debug, Clone)]
pub struct PlannedUpdate {
    pub name: String,
    /// Upstream directory name when the skill is vendored under another name.
    pub upstream: Option<String>,
    pub origin: String,
    pub commit: String,
    pub skill: UpstreamSkill,
    pub diff: SkillDiff,
    /// Local edits are being discarded because of `--force`.
    pub forced: bool,
    /// Not vendored before: its source published it after the subscription.
    pub new: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Unreachable,
    UpstreamRemoved,
    Modified,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::UpstreamRemoved => "upstream_removed",
            Self::Modified => "modified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedUpdate {
    pub name: String,
    pub reason: SkipReason,
}

/// A warning raised while planning, in the order it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateDiagnostic {
    SourceUnreachable {
        origin: String,
        why: String,
    },
    UpstreamRemoved {
        name: String,
        origin: String,
    },
    SkillModified {
        name: String,
    },
    /// A new upstream skill has the name of a skill that already exists here.
    NewSkillNameTaken {
        name: String,
        /// Its upstream name, the one `exclude` takes.
        upstream: String,
        origin: String,
    },
    /// A new upstream skill cannot be vendored (bad name, unreadable files).
    NewSkillInvalid {
        name: String,
        origin: String,
        why: String,
    },
}

impl UpdateDiagnostic {
    pub fn code(&self) -> &'static str {
        match self {
            Self::SourceUnreachable { .. } => "skill_source_unreachable",
            Self::UpstreamRemoved { .. } => "skill_upstream_removed",
            Self::SkillModified { .. } => "skill_modified",
            Self::NewSkillNameTaken { .. } => "skill_name_taken",
            Self::NewSkillInvalid { .. } => "skill_invalid",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UpdatePlan {
    pub planned: Vec<PlannedUpdate>,
    pub skipped: Vec<SkippedUpdate>,
    pub diagnostics: Vec<UpdateDiagnostic>,
}

fn upstream_removed_message(name: &str, origin: &str) -> String {
    format!(
        "skill '{name}' was removed from source '{origin}'; nothing to update to. Keep it with \
         `muster skill rm {name} --detach --yes` or delete it with `muster skill rm {name} --yes`"
    )
}

fn modified_message(name: &str) -> String {
    format!(
        "skill '{name}' has local modifications that the update would overwrite; \
         to preserve your changes, detach it as an own skill with \
         `muster skill rm {name} --detach --yes` or move additions into \
         `muster skill customize {name} --append <text>` (then run `muster sync`), \
         or re-run with `--force` to discard local edits"
    )
}

/// Work out what `skill update` would do, touching nothing on disk.
///
/// Local edits are never overwritten without `force`. For `Named`, a refusal
/// is an error; for `All` it is a skipped entry plus a diagnostic. `All` also
/// plans the skills that sources without `include` published since.
pub fn plan_update(
    selection: &UpdateSelection,
    force: bool,
    manifest: &Manifest,
    skills_dir: &Path,
    lock: &SkillsLock,
    fetcher: &dyn UpstreamFetcher,
) -> Result<UpdatePlan, MusterError> {
    let mut sources = Sources::new(manifest, fetcher);
    plan_update_with_sources(selection, force, skills_dir, lock, &mut sources)
}

pub fn plan_update_with_sources(
    selection: &UpdateSelection,
    force: bool,
    skills_dir: &Path,
    lock: &SkillsLock,
    sources: &mut Sources<'_>,
) -> Result<UpdatePlan, MusterError> {
    let named = matches!(selection, UpdateSelection::Named(_));
    let targets: Vec<LockEntry> = match selection {
        UpdateSelection::Named(name) => {
            let entry = lock.get(name).ok_or_else(|| {
                MusterError::Usage(format!("skill '{name}' is not in skills.lock"))
            })?;
            if entry.is_local() {
                return Err(MusterError::Usage(format!(
                    "skill '{name}' is an own skill; edit it in place"
                )));
            }
            vec![entry.clone()]
        }
        UpdateSelection::All => lock
            .skills
            .iter()
            .filter(|e| !e.is_local())
            .cloned()
            .collect(),
    };

    let mut plan = UpdatePlan::default();
    for entry in targets {
        let skill_dir = contained(skills_dir, &entry.name, None)?;
        let (remote, checkout) = match sources.checkout(&entry.origin) {
            Ok(found) => found,
            Err(e) => {
                if named {
                    return Err(MusterError::Operational(format!(
                        "cannot update skill '{}': {e}",
                        entry.name
                    )));
                }
                plan.diagnostics.push(UpdateDiagnostic::SourceUnreachable {
                    origin: entry.origin.clone(),
                    why: e,
                });
                plan.skipped.push(SkippedUpdate {
                    name: entry.name.clone(),
                    reason: SkipReason::Unreachable,
                });
                continue;
            }
        };
        let upstream = read_upstream(&checkout, &remote, entry.upstream_name())?;
        let disk = if upstream.is_some() {
            Some(read_skill_files(&skill_dir)?)
        } else {
            None
        };
        let disk_hash = disk.as_ref().map(content_hash).unwrap_or_default();
        let action = evaluate_update_action(
            &entry.content_hash,
            &disk_hash,
            upstream.as_ref().map(|s| s.hash.as_str()),
            force,
        );
        match action {
            UpdateAction::SkipUpstreamRemoved => {
                if named {
                    return Err(MusterError::Usage(upstream_removed_message(
                        &entry.name,
                        &entry.origin,
                    )));
                }
                plan.diagnostics.push(UpdateDiagnostic::UpstreamRemoved {
                    name: entry.name.clone(),
                    origin: entry.origin.clone(),
                });
                plan.skipped.push(SkippedUpdate {
                    name: entry.name,
                    reason: SkipReason::UpstreamRemoved,
                });
            }
            UpdateAction::UpToDate => {}
            UpdateAction::SkipModified => {
                if named {
                    return Err(MusterError::Usage(modified_message(&entry.name)));
                }
                plan.diagnostics.push(UpdateDiagnostic::SkillModified {
                    name: entry.name.clone(),
                });
                plan.skipped.push(SkippedUpdate {
                    name: entry.name,
                    reason: SkipReason::Modified,
                });
            }
            UpdateAction::ApplyUpdate => {
                let skill = upstream.expect("apply update requires upstream skill");
                let disk = disk.expect("apply update requires disk files");
                plan.planned.push(PlannedUpdate {
                    diff: SkillDiff::between(&disk, &skill.files),
                    name: entry.name.clone(),
                    upstream: entry.upstream.clone(),
                    origin: entry.origin.clone(),
                    commit: checkout.commit.clone(),
                    skill,
                    forced: disk_hash != entry.content_hash && force,
                    new: false,
                });
            }
        }
    }
    if !named {
        let (new, diagnostics) = discover_new(lock, sources);
        for d in diagnostics {
            // A source that is down was already reported by its vendored skills.
            if !plan.diagnostics.contains(&d) {
                plan.diagnostics.push(d);
            }
        }
        for n in new {
            // Files nobody pinned (an own skill in progress) are never overwritten.
            if crate::platform::exists(&contained(skills_dir, &n.name, None)?) {
                plan.diagnostics.push(UpdateDiagnostic::NewSkillNameTaken {
                    upstream: n.upstream.unwrap_or_else(|| n.name.clone()),
                    name: n.name,
                    origin: n.origin,
                });
                continue;
            }
            plan.planned.push(PlannedUpdate {
                diff: SkillDiff::between(&BTreeMap::new(), &n.skill.files),
                name: n.name,
                upstream: n.upstream,
                origin: n.origin,
                commit: n.commit,
                skill: n.skill,
                forced: false,
                new: true,
            });
        }
    }
    Ok(plan)
}

impl UpdateDiagnostic {
    /// Human message for the diagnostic.
    pub fn message(&self) -> String {
        match self {
            Self::SourceUnreachable { origin, why } => {
                format!("cannot check skill source '{origin}': {why}")
            }
            Self::UpstreamRemoved { name, origin } => upstream_removed_message(name, origin),
            Self::SkillModified { name } => modified_message(name),
            Self::NewSkillNameTaken { name, origin, .. } => format!(
                "source '{origin}' has a new skill '{name}', but a skill with that name already \
                 exists here; the existing one is kept"
            ),
            Self::NewSkillInvalid { name, origin, why } => {
                format!("new skill '{name}' of source '{origin}' was skipped: {why}")
            }
        }
    }
}

/// What `apply_update` did.
#[derive(Debug, Clone)]
pub struct AppliedUpdates {
    pub names: Vec<String>,
    /// The status cache could not be written (a hint only, not fatal).
    pub cache_error: Option<String>,
}

/// Vendor every planned skill, re-pin `skills.lock` and refresh the status
/// cache. Files that already match upstream are not rewritten.
pub fn apply_update(
    plan: &UpdatePlan,
    skills_dir: &Path,
    config_dir: &Path,
    state_dir: &Path,
    lock: &mut SkillsLock,
    updated_at: &str,
) -> Result<AppliedUpdates, MusterError> {
    let mut cache = StatusCache::load(state_dir);
    for p in &plan.planned {
        let skill_dir = contained(skills_dir, &p.name, None)?;
        if p.new || content_hash(&read_skill_files(&skill_dir)?) != p.skill.hash {
            write_skill(skills_dir, &p.name, &p.skill.files)?;
        }
        lock.upsert(LockEntry {
            name: p.name.clone(),
            origin: p.origin.clone(),
            commit: Some(p.commit.clone()),
            upstream: p.upstream.clone(),
            content_hash: p.skill.hash.clone(),
            version: p.skill.version.clone(),
            updated_at: updated_at.to_string(),
        });
        observe(
            &mut cache,
            &p.name,
            &p.skill.hash,
            &p.skill.upstream(),
            p.skill.deprecated.clone(),
            Some(p.commit.clone()),
            updated_at,
        );
    }
    lock.save(config_dir)?;
    Ok(AppliedUpdates {
        names: plan.planned.iter().map(|p| p.name.clone()).collect(),
        cache_error: cache.save(state_dir).err().map(|e| e.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_lists_added_changed_removed() {
        let old = BTreeMap::from([
            ("SKILL.md".to_string(), "a\n".to_string()),
            ("gone.md".to_string(), "x".to_string()),
            ("same.md".to_string(), "s\r\n".to_string()),
        ]);
        let new = BTreeMap::from([
            ("SKILL.md".to_string(), "b\n".to_string()),
            ("new.md".to_string(), "n".to_string()),
            ("same.md".to_string(), "s\n".to_string()),
        ]);
        let diff = SkillDiff::between(&old, &new);
        assert_eq!(diff.added, ["new.md"]);
        assert_eq!(diff.changed, ["SKILL.md"]);
        assert_eq!(diff.removed, ["gone.md"]);
    }

    #[test]
    fn prefetch_parallel_deduplicates_shared_url_and_ref() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingFetcher(AtomicUsize);
        impl UpstreamFetcher for CountingFetcher {
            fn fetch(&self, remote: &SkillRemote) -> Result<Checkout, MusterError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Checkout {
                    dir: PathBuf::from("/tmp/fake"),
                    commit: format!("commit-for-{}", remote.url),
                })
            }
        }

        let manifest = Manifest {
            agents: Some(crate::adapters::config::AgentsConfig {
                skills: Some(crate::adapters::config::SkillsConfig {
                    source: "skills".into(),
                    auto_update: false,
                    customize: BTreeMap::new(),
                    remote: vec![
                        SkillRemote {
                            name: "repo-a-sub1".into(),
                            url: "https://example.com/mono.git".into(),
                            git_ref: Some("main".into()),
                            path: Some("skills/a".into()),
                            include: Vec::new(),
                            exclude: Vec::new(),
                            rename: Default::default(),
                        },
                        SkillRemote {
                            name: "repo-a-sub2".into(),
                            url: "https://example.com/mono.git".into(),
                            git_ref: Some("main".into()),
                            path: Some("skills/b".into()),
                            include: Vec::new(),
                            exclude: Vec::new(),
                            rename: Default::default(),
                        },
                        SkillRemote {
                            name: "repo-b".into(),
                            url: "https://example.com/other.git".into(),
                            git_ref: None,
                            path: None,
                            include: Vec::new(),
                            exclude: Vec::new(),
                            rename: Default::default(),
                        },
                    ],
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let fetcher = CountingFetcher(AtomicUsize::new(0));
        let mut sources = Sources::new(&manifest, &fetcher);
        sources.prefetch_parallel(&["repo-a-sub1", "repo-a-sub2", "repo-b"], &fetcher);
        assert_eq!(fetcher.0.load(Ordering::SeqCst), 2);
        assert_eq!(
            sources.checkout("repo-a-sub1").unwrap().1.commit,
            "commit-for-https://example.com/mono.git"
        );
        assert_eq!(
            sources.checkout("repo-a-sub2").unwrap().1.commit,
            "commit-for-https://example.com/mono.git"
        );
        assert_eq!(
            sources.checkout("repo-b").unwrap().1.commit,
            "commit-for-https://example.com/other.git"
        );
        // Subsequent checkouts hit the cache and do not re-fetch.
        assert_eq!(fetcher.0.load(Ordering::SeqCst), 2);
    }

    /// Refs of one URL share a checkout directory: never fetched at once, and
    /// always in the same order, while other URLs fill the rest of the limit.
    #[test]
    fn prefetch_parallel_keeps_refs_of_one_url_in_sequence() {
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;
        #[derive(Default)]
        struct Seen {
            running: Vec<String>,
            peak: usize,
            overlap: bool,
            refs: Vec<String>,
        }
        #[derive(Default)]
        struct Waiting(Mutex<Seen>, Condvar);
        impl UpstreamFetcher for Waiting {
            fn fetch(&self, remote: &SkillRemote) -> Result<Checkout, MusterError> {
                let mut seen = self.0.lock().unwrap();
                seen.overlap |= seen.running.contains(&remote.url);
                seen.running.push(remote.url.clone());
                seen.peak = seen.peak.max(seen.running.len());
                seen.refs.extend(remote.git_ref.clone());
                self.1.notify_all();
                // Wait for a full set of fetches, then a little for one too many.
                let full = |s: &mut Seen| s.peak < MAX_PARALLEL_FETCHES;
                let limit = Duration::from_secs(20);
                seen = self.1.wait_timeout_while(seen, limit, full).unwrap().0;
                let more = |s: &mut Seen| s.peak <= MAX_PARALLEL_FETCHES;
                let grace = Duration::from_millis(50);
                seen = self.1.wait_timeout_while(seen, grace, more).unwrap().0;
                let at = seen.running.iter().position(|u| *u == remote.url).unwrap();
                seen.running.remove(at);
                if remote.name == "dead" {
                    return Err(MusterError::Operational("network down".into()));
                }
                Ok(Checkout {
                    dir: PathBuf::from("/tmp/fake"),
                    commit: format!("commit-for-{}", remote.name),
                })
            }
        }

        let mut text = String::from("version = 1\n[agents.skills]\nsource = \"skills\"\n");
        let mut names = Vec::new();
        let mut source = |name: &str, url: &str, git_ref: &str| {
            text += &format!(
                "[[agents.skills.remote]]\nname = \"{name}\"\nurl = \"https://example.com/{url}\"\n{git_ref}\n"
            );
            names.push(name.to_string());
        };
        for i in 0..4 {
            source(&format!("before-{i}"), &format!("a{i}"), "");
        }
        for r in ["v3", "v1", "v2"] {
            source(r, "mono", &format!("ref = \"{r}\""));
        }
        source("dead", "n", "");
        for i in 0..4 {
            source(&format!("after-{i}"), &format!("z{i}"), "");
        }
        let manifest = Manifest::parse(&text, "muster.toml").unwrap();

        let fetcher = Waiting::default();
        let mut sources = Sources::new(&manifest, &fetcher);
        let origins: Vec<&str> = names.iter().map(String::as_str).collect();
        sources.prefetch_parallel(&origins, &fetcher);
        for name in &names {
            match sources.checkout(name) {
                Ok((_, checkout)) => assert_eq!(checkout.commit, format!("commit-for-{name}")),
                Err(why) => assert!(name == "dead" && why.contains("network down"), "{name}"),
            }
        }
        let seen = fetcher.0.lock().unwrap();
        assert_eq!(seen.peak, MAX_PARALLEL_FETCHES);
        assert!(!seen.overlap, "two refs of one URL were fetched at once");
        assert_eq!(seen.refs, ["v1", "v2", "v3"]);
    }

    /// Too many open files or processes for parallel fetches: one at a time
    /// still works, so the source is not reported as unreachable.
    #[test]
    fn a_fetch_that_could_not_start_in_parallel_is_tried_again_alone() {
        struct OnlyOn(std::thread::ThreadId);
        impl UpstreamFetcher for OnlyOn {
            fn fetch(&self, remote: &SkillRemote) -> Result<Checkout, MusterError> {
                if std::thread::current().id() != self.0 {
                    return Err(MusterError::Unavailable("cannot run git".into()));
                }
                Ok(Checkout {
                    dir: PathBuf::from("/tmp/fake"),
                    commit: remote.name.clone(),
                })
            }
        }
        let text = "version = 1\n[agents.skills]\nsource = \"skills\"\n\
            [[agents.skills.remote]]\nname = \"a\"\nurl = \"https://example.com/a\"\n\
            [[agents.skills.remote]]\nname = \"b\"\nurl = \"https://example.com/b\"\n";
        let manifest = Manifest::parse(text, "muster.toml").unwrap();
        let fetcher = OnlyOn(std::thread::current().id());
        let mut sources = Sources::new(&manifest, &fetcher);
        sources.prefetch_parallel(&["a", "b"], &fetcher);
        assert_eq!(sources.checkout("a").unwrap().1.commit, "a");
        assert_eq!(sources.checkout("b").unwrap().1.commit, "b");
    }
}
