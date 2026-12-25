use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

use crate::errors::MusterError;

const USAGE_CACHE_FILE: &str = "usage-cache-v1.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UsageFileStamp {
    pub dev: u64,
    pub ino: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CachedEvent {
    pub ts_ns: i128,
    pub session: String,
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CachedFileSummary {
    pub stamp: UsageFileStamp,
    pub max_limit: u64,
    pub malformed: u64,
    pub session_max_ts: Vec<(String, i128)>,
    pub events: Vec<CachedEvent>,
}

pub(super) type FileSummaryCache = HashMap<String, CachedFileSummary>;

#[cfg(all(feature = "native", unix))]
pub(super) fn file_stamp(meta: &crate::platform::fs::Metadata) -> Option<UsageFileStamp> {
    use std::os::unix::fs::MetadataExt;
    Some(UsageFileStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec() as u32,
        size: meta.size(),
    })
}

#[cfg(not(all(feature = "native", unix)))]
pub(super) fn file_stamp(_meta: &crate::platform::fs::Metadata) -> Option<UsageFileStamp> {
    None
}

pub(super) fn path_cache_key(agent: &str, path: &Path) -> String {
    let mut h = Sha256::new();
    h.update(agent.as_bytes());
    h.update(b"\0");
    h.update(path.as_os_str().as_encoded_bytes());
    format!("{:x}", h.finalize())
}

pub(super) fn apply_cached_summary(
    entry: &CachedFileSummary,
    agent: &str,
    cutoff: OffsetDateTime,
    counts: &mut BTreeMap<(String, String), Count>,
    malformed: &mut u64,
    sessions: &mut BTreeSet<String>,
) {
    let cutoff_ns = cutoff.unix_timestamp_nanos();
    *malformed += entry.malformed;
    for (sess, max_ts) in &entry.session_max_ts {
        if *max_ts >= cutoff_ns {
            sessions.insert(sess.clone());
        }
    }
    for ev in &entry.events {
        if ev.ts_ns < cutoff_ns {
            continue;
        }
        let Ok(ts) = OffsetDateTime::from_unix_timestamp_nanos(ev.ts_ns) else {
            continue;
        };
        let count = counts
            .entry((ev.kind.clone(), ev.name.clone()))
            .or_default();
        count.uses += 1;
        let breakdown = count.agents.entry(agent.into()).or_default();
        breakdown.0 += 1;
        breakdown.1.insert(ev.session.clone());
        count.sessions.insert(ev.session.clone());
        count.last = Some(count.last.map_or(ts, |t| t.max(ts)));
    }
}

pub(super) fn merge_counts(
    dst: &mut BTreeMap<(String, String), Count>,
    src: BTreeMap<(String, String), Count>,
) {
    for (k, v) in src {
        let entry = dst.entry(k).or_default();
        entry.uses += v.uses;
        entry.sessions.extend(v.sessions);
        if let Some(last) = v.last {
            entry.last = Some(entry.last.map_or(last, |t| t.max(last)));
        }
        for (agent, (uses, sess)) in v.agents {
            let b = entry.agents.entry(agent).or_default();
            b.0 += uses;
            b.1.extend(sess);
        }
    }
}

fn load_usage_cache(state: &Path) -> FileSummaryCache {
    if crate::platform::env::var_os("MUSTER_USAGE_NO_CACHE").is_some() {
        return HashMap::new();
    }
    let path = state.join(USAGE_CACHE_FILE);
    let Ok(bytes) = crate::platform::fs::read(&path) else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_usage_cache(state: &Path, cache: &FileSummaryCache) {
    if crate::platform::env::var_os("MUSTER_USAGE_NO_CACHE").is_some() {
        return;
    }
    // Never create `state_dir` on a read-only `usage` run if Muster has not
    // initialized state on this machine yet.
    if !crate::platform::fs::metadata(state).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let dst = state.join(USAGE_CACHE_FILE);
    let tmp = state.join(format!(
        "{USAGE_CACHE_FILE}.tmp-{}",
        crate::platform::process::id()
    ));
    let Ok(bytes) = serde_json::to_vec(cache) else {
        return;
    };
    let mut opts = crate::platform::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(all(feature = "native", unix))]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    if let Ok(mut f) = opts.open(&tmp) {
        if f.write_all(&bytes).is_ok() {
            let _ = crate::platform::fs::rename(&tmp, &dst);
        } else {
            let _ = crate::platform::fs::remove_file(&tmp);
        }
    }
}

#[derive(Default)]
pub(super) struct Count {
    uses: u64,
    sessions: BTreeSet<String>,
    last: Option<OffsetDateTime>,
    agents: BTreeMap<String, (u64, BTreeSet<String>)>,
}

struct Options<'a> {
    cutoff: OffsetDateTime,
    max: u64,
    project: Option<&'a Path>,
}

/// Why a transcript file (or directory) was not read. Reported as an
/// aggregate count only: transcript paths contain session ids and encoded
/// project paths, so they are never emitted.
#[derive(Default)]
pub(super) struct Skipped {
    older_than_window: u64,
    too_large: u64,
    unreadable: u64,
}

impl Skipped {
    pub(super) fn count(&mut self, reason: SkipReason) {
        match reason {
            SkipReason::OlderThanWindow => self.older_than_window += 1,
            SkipReason::TooLarge => self.too_large += 1,
            SkipReason::Unreadable => self.unreadable += 1,
        }
    }

    pub(super) fn merge(&mut self, other: &Self) {
        self.older_than_window += other.older_than_window;
        self.too_large += other.too_large;
        self.unreadable += other.unreadable;
    }

    fn into_json(self) -> Value {
        json!({
            "older_than_window": self.older_than_window,
            "too_large": self.too_large,
            "unreadable": self.unreadable,
        })
    }
}

pub(super) enum SkipReason {
    OlderThanWindow,
    TooLarge,
    Unreadable,
}

pub(super) fn valid_item_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Does a transcript `cwd` belong to `project`? Trailing slashes are
/// normalized away and subdirectories count as the same project; `project`
/// is already canonicalized, so component-wise comparison is safe.
pub(super) fn cwd_in_project(cwd: &str, project: &Path) -> bool {
    let cwd = cwd.strip_suffix('/').unwrap_or(cwd);
    let cwd = Path::new(cwd);
    cwd == project || cwd.starts_with(project)
}

/// Read `file` through the buffer of the previous file. A new 64 KiB buffer per
/// transcript makes musl's allocator map and unmap memory for each one.
fn reuse_reader<R: Read>(reader: &mut Option<BufReader<R>>, file: R) -> &mut BufReader<R> {
    match reader {
        Some(reader) => {
            // A file that is not UTF-8 is left half read.
            reader.consume(reader.buffer().len());
            *reader.get_mut() = file;
            reader
        }
        None => reader.insert(BufReader::with_capacity(64 * 1024, file)),
    }
}

/// A JSON object key, borrowed from the line unless it has escapes. A plain
/// `Cow<str>` always allocates: serde borrows it only in a field marked `borrow`.
#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct Key<'a>(#[serde(borrow)] pub Cow<'a, str>);

/// Accepts any JSON value, extracting `Some` if it is a string, or `None`
/// otherwise (zero DOM). Borrows from the line unless the string has escapes.
pub(super) struct OptStr<'de>(pub Option<Cow<'de, str>>);
impl<'de> Deserialize<'de> for OptStr<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptStr<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptStr(Some(Cow::Owned(v.to_owned()))))
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(OptStr(Some(Cow::Borrowed(v))))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptStr(Some(Cow::Owned(v))))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptStr(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptStr(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptStr(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

mod claude;
mod codex;

/// Transcript support per agent, mirroring the verified findings in
/// docs/research/session-transcripts.md.
fn transcript_status(id: &str) -> &'static str {
    match id {
        "claude" => "supported",
        "codex" => "partial",
        _ => "unsupported",
    }
}

/// Home-relative transcript directory, when one is known.
fn transcript_directory(id: &str) -> Option<&'static str> {
    match id {
        "claude" => Some("~/.claude/projects"),
        "codex" => Some("~/.codex/sessions"),
        "opencode" => Some("~/.local/share/opencode"),
        "antigravity" => Some("~/.gemini"),
        _ => None,
    }
}

/// The effective merged configuration: the machine's user-scope layers, plus
/// the project layer with `--project` (which inherits global toggles, like
/// the engine does for project sync). A project directory without its own
/// configuration contributes no managed items; the global merge is kept and
/// `--project` still filters transcripts.
fn effective_merge(
    config: &Path,
    state: &Path,
    manifest: Option<&crate::manifest::Manifest>,
    project: Option<&Path>,
) -> Option<crate::engine::layer::Merged> {
    let global = manifest.map(|m| crate::engine::layer::global_merge(config, state, m));
    let project = project.and_then(|dir| {
        let layers = crate::engine::layer::project_layers(dir).ok()?;
        let mut merged = crate::engine::layer::merge(&layers);
        let mut toggles = global
            .as_ref()
            .map(|g| g.toggles.clone())
            .unwrap_or_default();
        toggles.extend(merged.toggles.iter().cloned());
        merged.toggles = toggles;
        Some(merged)
    });
    project.or(global)
}

/// Managed skills: direct subdirectories of the skills directory with a
/// regular (non-symlink) `SKILL.md`. The directory itself is contained in the
/// config repo by `Merged::skills_path`; entry names are filtered so only
/// safe identifiers are ever reported.
fn collect_skills(dir: &Path, managed: &mut BTreeSet<(String, String)>) {
    let entries = match crate::platform::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks: a link could point outside the repo.
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if crate::skills::is_ignored_skill_name(&name, true) || !valid_item_name(&name) {
            continue;
        }
        let skill_md = entry.path().join("SKILL.md");
        if crate::platform::fs::symlink_metadata(&skill_md).is_ok_and(|m| m.is_file()) {
            managed.insert(("skill".to_owned(), name));
        }
    }
}

/// Managed subagents: stems of regular (non-symlink) `.md` files.
fn collect_subagents(dir: &Path, managed: &mut BTreeSet<(String, String)>) {
    let entries = match crate::platform::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if crate::skills::is_ignored_skill_name(&stem, false) || !valid_item_name(&stem) {
            continue;
        }
        managed.insert(("subagent".to_owned(), stem));
    }
}

pub fn report(
    days: i64,
    config: &Path,
    state: &Path,
    agent: Option<&str>,
    max: u64,
    project: Option<&Path>,
) -> Result<Value, MusterError> {
    let options = Options {
        cutoff: OffsetDateTime::now_utc() - Duration::days(days),
        max,
        project,
    };
    let manifest = crate::manifest::Manifest::load(config).ok();
    let merged = effective_merge(config, state, manifest.as_ref(), project);

    // Considered adapters: the requested agent, or the effective enabled set.
    let considered: Vec<&'static crate::adapters::Adapter> = match agent {
        Some(id) => vec![crate::adapters::find(id).ok_or_else(|| {
            crate::adapters::unknown_agent_error_for(
                id,
                format!("unknown agent `{id}`; run `muster agents` to list adapters"),
            )
        })?],
        None => crate::engine::enabled_adapters(merged.as_ref().map(|m| &m.agents))?,
    };

    let mut counts = BTreeMap::new();
    let mut stats: BTreeMap<&'static str, (u64, Value)> = BTreeMap::new();
    let mut session_counts: BTreeMap<&'static str, usize> =
        considered.iter().map(|a| (a.id, 0usize)).collect();
    let use_cache = options.project.is_none()
        && crate::platform::env::var_os("MUSTER_USAGE_NO_CACHE").is_none();
    let mut cache = if use_cache {
        load_usage_cache(state)
    } else {
        HashMap::new()
    };
    let mut cache_updates: Vec<(String, CachedFileSummary)> = Vec::new();
    if let Some(home) = crate::platform::env::var_os("HOME") {
        let home = Path::new(&home);
        for adapter in &considered {
            let mut malformed = 0;
            let mut skipped = Skipped::default();
            let mut sessions = BTreeSet::new();
            let cache_ref = use_cache.then_some(&cache);
            match adapter.id {
                "claude" => {
                    let updates = claude::scan(
                        &home.join(".claude/projects"),
                        &options,
                        cache_ref,
                        &mut counts,
                        &mut malformed,
                        &mut skipped,
                        &mut sessions,
                    );
                    cache_updates.extend(updates);
                }
                "codex" => {
                    let updates = codex::scan_codex(
                        &home.join(".codex/sessions"),
                        &options,
                        cache_ref,
                        &mut counts,
                        &mut malformed,
                        &mut skipped,
                        &mut sessions,
                    );
                    cache_updates.extend(updates);
                }
                _ => {}
            }
            session_counts.insert(adapter.id, sessions.len());
            stats.insert(adapter.id, (malformed, skipped.into_json()));
        }
    }
    if use_cache && !cache_updates.is_empty() {
        for (k, v) in cache_updates {
            cache.insert(k, v);
        }
        save_usage_cache(state, &cache);
    }

    // Managed items come from the effective merged configuration.
    let mut managed = BTreeSet::new();
    if let Some(merged) = &merged {
        for name in merged.mcp.keys() {
            if valid_item_name(name) {
                managed.insert(("mcp".to_owned(), name.clone()));
            }
        }
        // A declared-but-escaping source (absolute or `..`) yields no
        // managed subagents at all.
        let subagents_dir: Option<PathBuf> = merged.subagents_path().unwrap_or_default();
        if let Some(dir) = subagents_dir {
            collect_subagents(&dir, &mut managed);
        }
        // Undeclared skills default to `<layer>/skills`, contained like a
        // declared source.
        let skills_dir = match merged.skills_path() {
            Ok(Some(dir)) => Some(dir),
            Ok(None) => Some(merged.skills_dir.join("skills")),
            Err(_) => None,
        };
        if let Some(dir) = skills_dir {
            collect_skills(&dir, &mut managed);
        }
    }

    // Coverage: `none` when nothing was scanned (no unused advice on zero
    // evidence), `partial` when a considered agent has unsupported or partial
    // transcripts.
    let total_sessions: usize = session_counts.values().sum();
    let coverage = if total_sessions == 0 {
        "none"
    } else if considered
        .iter()
        .any(|a| transcript_status(a.id) != "supported")
    {
        "partial"
    } else {
        "full"
    };

    let unused: Vec<Value> = if coverage == "none" {
        Vec::new()
    } else {
        managed
            .iter()
            .filter(|key| !counts.contains_key(key))
            .filter(|(kind, name)| {
                // An item disabled for every considered adapter is not
                // "unused" advice; it is already off everywhere.
                !considered.iter().all(|a| {
                    merged
                        .as_ref()
                        .is_some_and(|m| m.disabled(kind, name, a.id).is_some())
                })
            })
            .map(|(kind, name)| {
                let mut item = json!({"kind": kind, "name": name});
                // `muster disable` only accepts toggle-safe names; for any
                // other managed name the suggestion is omitted.
                if crate::adapters::config::is_valid_item_name(name) {
                    item["suggestion"] = json!(format!("muster disable {kind}:{name}"));
                }
                item
            })
            .collect()
    };
    for key in &managed {
        counts.entry(key.clone()).or_default();
    }
    let items: Vec<Value> = counts.into_iter().map(|((kind, name), c)| json!({"kind": kind, "name": name, "uses": c.uses, "sessions": c.sessions.len(), "last_used": c.last.and_then(|t| t.format(&Rfc3339).ok()), "agents": c.agents.into_iter().map(|(a, (uses, sessions))| (a, json!({"uses": uses, "sessions": sessions.len()}))).collect::<BTreeMap<_,_>>()})).collect();
    let sources: Vec<Value> = considered
        .iter()
        .map(|adapter| {
            let mut entry = json!({
                "agent": adapter.id,
                "status": transcript_status(adapter.id),
            });
            if let Some(dir) = transcript_directory(adapter.id) {
                entry["directory"] = json!(dir);
            }
            if let Some((malformed, skipped)) = stats.remove(adapter.id) {
                entry["malformed_lines"] = json!(malformed);
                entry["skipped"] = skipped;
            }
            entry
        })
        .collect();
    Ok(json!({
        "items": items,
        "unused": unused,
        "coverage": coverage,
        "sessions_scanned": session_counts,
        "sources": sources,
    }))
}

#[cfg(all(test, feature = "native"))]
mod streaming_tests {
    use super::*;

    #[test]
    fn claude_streaming_parser_matches_malformed_and_invalidates_cache_on_growth() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let transcript = proj.join("session.jsonl");
        let now_str = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
        let line1 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{now_str}\",\"sessionId\":\"s1\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"name\":\"Skill\",\"input\":{{\"skill\":\"my-skill\"}}}},{{\"type\":\"tool_use\",\"name\":\"mcp__linear__list_issues\",\"input\":{{}}}}]}}}}"
        );
        let content = format!("{line1}\n123\n[\"non-object\"]\n{{bad json\n");
        std::fs::write(&transcript, &content).unwrap();

        let opts = Options {
            cutoff: OffsetDateTime::now_utc() - Duration::days(7),
            max: 1024 * 1024,
            project: None,
        };
        let mut counts = BTreeMap::new();
        let mut malformed = 0;
        let mut skipped = Skipped::default();
        let mut sessions = BTreeSet::new();
        let empty_cache = HashMap::new();
        let updates = claude::scan(
            dir.path(),
            &opts,
            Some(&empty_cache),
            &mut counts,
            &mut malformed,
            &mut skipped,
            &mut sessions,
        );
        assert_eq!(malformed, 1);
        assert_eq!(sessions.len(), 1);
        assert_eq!(counts[&("skill".into(), "my-skill".into())].uses, 1);
        assert_eq!(counts[&("mcp".into(), "linear".into())].uses, 1);
        assert_eq!(updates.len(), 1);

        // Cache hit replays identical counts.
        let cache: FileSummaryCache = updates.into_iter().collect();
        let mut counts2 = BTreeMap::new();
        let mut malformed2 = 0;
        let mut skipped2 = Skipped::default();
        let mut sessions2 = BTreeSet::new();
        let updates2 = claude::scan(
            dir.path(),
            &opts,
            Some(&cache),
            &mut counts2,
            &mut malformed2,
            &mut skipped2,
            &mut sessions2,
        );
        assert!(updates2.is_empty(), "unchanged file must hit cache");
        assert_eq!(malformed2, 1);
        assert_eq!(counts2[&("skill".into(), "my-skill".into())].uses, 1);

        // Appending a second use invalidates the cached entry via size/mtime change.
        std::fs::write(&transcript, format!("{content}{line1}\n")).unwrap();
        let mut counts3 = BTreeMap::new();
        let mut malformed3 = 0;
        let mut skipped3 = Skipped::default();
        let mut sessions3 = BTreeSet::new();
        let updates3 = claude::scan(
            dir.path(),
            &opts,
            Some(&cache),
            &mut counts3,
            &mut malformed3,
            &mut skipped3,
            &mut sessions3,
        );
        assert_eq!(updates3.len(), 1);
        assert_eq!(counts3[&("skill".into(), "my-skill".into())].uses, 2);
    }
}
