use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use super::*;

struct ParsedToolUse {
    kind: &'static str,
    name: String,
}

struct ParsedClaudeLine {
    kind: Option<String>,
    cwd: Option<String>,
    timestamp: Option<String>,
    session_id: Option<String>,
    tools: Vec<ParsedToolUse>,
}

/// Zero-DOM streaming deserializer for a single JSONL line.
/// Never buffers unknown fields or non-object JSON values into a `Content` tree
/// (avoiding `#[serde(untagged)]` overhead), while still validating 100% of
/// JSON syntax so `malformed` line counts match `serde_json::from_str::<Value>`.
struct MaybeClaudeLine(Option<ParsedClaudeLine>);

impl<'de> Deserialize<'de> for MaybeClaudeLine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LineVisitor;
        impl<'de> Visitor<'de> for LineVisitor {
            type Value = MaybeClaudeLine;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeClaudeLine(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaybeClaudeLine(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaybeClaudeLine(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeClaudeLine(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MaybeClaudeLine(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeClaudeLine(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeClaudeLine(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind: Option<String> = None;
                let mut cwd: Option<String> = None;
                let mut timestamp: Option<String> = None;
                let mut session_id: Option<String> = None;
                let mut tools: Vec<ParsedToolUse> = Vec::new();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "type" => kind = map.next_value::<OptStr>()?.0,
                        "cwd" => cwd = map.next_value::<OptStr>()?.0,
                        "timestamp" => timestamp = map.next_value::<OptStr>()?.0,
                        "sessionId" => session_id = map.next_value::<OptStr>()?.0,
                        "message" => {
                            // If `type` was already seen and isn't "assistant", skip the
                            // entire message payload with zero allocations.
                            if kind.as_deref().is_some_and(|k| k != "assistant") {
                                let _ = map.next_value::<IgnoredAny>()?;
                            } else {
                                map.next_value_seed(MessageSeed(&mut tools))?;
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(MaybeClaudeLine(Some(ParsedClaudeLine {
                    kind,
                    cwd,
                    timestamp,
                    session_id,
                    tools,
                })))
            }
        }
        deserializer.deserialize_any(LineVisitor)
    }
}

/// Accepts any JSON value, extracting `Some(String)` if it is a string, or `None` otherwise (zero DOM).
struct OptStr(Option<String>);
impl<'de> Deserialize<'de> for OptStr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptStr;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptStr(Some(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptStr(Some(v)))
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

struct MessageSeed<'a>(&'a mut Vec<ParsedToolUse>);
impl<'de> DeserializeSeed<'de> for MessageSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Vec<ParsedToolUse>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_bool<E>(self, _: bool) -> Result<(), E> {
                Ok(())
            }
            fn visit_i64<E>(self, _: i64) -> Result<(), E> {
                Ok(())
            }
            fn visit_u64<E>(self, _: u64) -> Result<(), E> {
                Ok(())
            }
            fn visit_f64<E>(self, _: f64) -> Result<(), E> {
                Ok(())
            }
            fn visit_str<E>(self, _: &str) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == "content" {
                        map.next_value_seed(ContentSeed(self.0))?;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct ContentSeed<'a>(&'a mut Vec<ParsedToolUse>);
impl<'de> DeserializeSeed<'de> for ContentSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Vec<ParsedToolUse>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_bool<E>(self, _: bool) -> Result<(), E> {
                Ok(())
            }
            fn visit_i64<E>(self, _: i64) -> Result<(), E> {
                Ok(())
            }
            fn visit_u64<E>(self, _: u64) -> Result<(), E> {
                Ok(())
            }
            fn visit_f64<E>(self, _: f64) -> Result<(), E> {
                Ok(())
            }
            fn visit_str<E>(self, _: &str) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while seq.next_element_seed(BlockSeed(self.0))?.is_some() {}
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct BlockSeed<'a>(&'a mut Vec<ParsedToolUse>);
impl<'de> DeserializeSeed<'de> for BlockSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Vec<ParsedToolUse>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_bool<E>(self, _: bool) -> Result<(), E> {
                Ok(())
            }
            fn visit_i64<E>(self, _: i64) -> Result<(), E> {
                Ok(())
            }
            fn visit_u64<E>(self, _: u64) -> Result<(), E> {
                Ok(())
            }
            fn visit_f64<E>(self, _: f64) -> Result<(), E> {
                Ok(())
            }
            fn visit_str<E>(self, _: &str) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                let mut is_tool_use: Option<bool> = None;
                let mut name: Option<String> = None;
                let mut skill: Option<String> = None;
                let mut subagent_type: Option<String> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "type" => {
                            let t = map.next_value::<OptStr>()?.0;
                            is_tool_use = Some(t.as_deref() == Some("tool_use"));
                        }
                        "name" => {
                            if is_tool_use == Some(false) {
                                let _ = map.next_value::<IgnoredAny>()?;
                            } else {
                                name = map.next_value::<OptStr>()?.0;
                            }
                        }
                        "input" => {
                            if is_tool_use == Some(false)
                                || name
                                    .as_deref()
                                    .is_some_and(|n| n != "Skill" && n != "Agent")
                            {
                                let _ = map.next_value::<IgnoredAny>()?;
                            } else {
                                map.next_value_seed(InputSeed(&mut skill, &mut subagent_type))?;
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                if is_tool_use == Some(true) {
                    let tool = name.as_deref().unwrap_or("");
                    let item = if tool == "Skill" {
                        skill.map(|n| ("skill", n))
                    } else if tool == "Agent" {
                        subagent_type.map(|n| ("subagent", n))
                    } else {
                        tool.strip_prefix("mcp__")
                            .and_then(|s| s.split_once("__"))
                            .map(|(n, _)| ("mcp", n.to_owned()))
                    };
                    if let Some((kind, item_name)) = item {
                        if valid_item_name(&item_name) {
                            self.0.push(ParsedToolUse {
                                kind,
                                name: item_name,
                            });
                        }
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct InputSeed<'a>(&'a mut Option<String>, &'a mut Option<String>);
impl<'de> DeserializeSeed<'de> for InputSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Option<String>, &'a mut Option<String>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_bool<E>(self, _: bool) -> Result<(), E> {
                Ok(())
            }
            fn visit_i64<E>(self, _: i64) -> Result<(), E> {
                Ok(())
            }
            fn visit_u64<E>(self, _: u64) -> Result<(), E> {
                Ok(())
            }
            fn visit_f64<E>(self, _: f64) -> Result<(), E> {
                Ok(())
            }
            fn visit_str<E>(self, _: &str) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "skill" => *self.0 = map.next_value::<OptStr>()?.0,
                        "subagent_type" => *self.1 = map.next_value::<OptStr>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0, self.1))
    }
}

fn collect_jsonl_files(dir: &Path, files: &mut Vec<PathBuf>, skipped: &mut Skipped) {
    let entries = match crate::platform::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            skipped.count(SkipReason::Unreadable);
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            skipped.count(SkipReason::Unreadable);
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            skipped.count(SkipReason::Unreadable);
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_jsonl_files(&path, files, skipped);
            continue;
        }
        if path.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            files.push(path);
        }
    }
}

pub(super) fn scan(
    dir: &Path,
    options: &Options,
    cache: Option<&FileSummaryCache>,
    counts: &mut BTreeMap<(String, String), Count>,
    malformed: &mut u64,
    skipped: &mut Skipped,
    sessions: &mut BTreeSet<String>,
) -> Vec<(String, CachedFileSummary)> {
    let mut paths = Vec::new();
    collect_jsonl_files(dir, &mut paths, skipped);
    if paths.is_empty() {
        return Vec::new();
    }

    let scan_chunk = |chunk: &[PathBuf]| {
        let mut local_counts: BTreeMap<(String, String), Count> = BTreeMap::new();
        let mut local_malformed = 0u64;
        let mut local_skipped = Skipped::default();
        let mut local_sessions: BTreeSet<String> = BTreeSet::new();
        let mut new_cache_entries: Vec<(String, CachedFileSummary)> = Vec::new();
        let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
        let mut session_hashes: HashMap<String, String> = HashMap::new();

        for path in chunk {
            let Ok(file) = crate::platform::fs::File::open(path) else {
                local_skipped.count(SkipReason::Unreadable);
                continue;
            };
            let Ok(metadata) = file.metadata() else {
                local_skipped.count(SkipReason::Unreadable);
                continue;
            };
            if !metadata.is_file() {
                local_skipped.count(SkipReason::Unreadable);
                continue;
            }
            if metadata
                .modified()
                .ok()
                .is_some_and(|m| OffsetDateTime::from(m) < options.cutoff)
            {
                local_skipped.count(SkipReason::OlderThanWindow);
                continue;
            }
            if metadata.len() > options.max {
                local_skipped.count(SkipReason::TooLarge);
                continue;
            }

            let cache_key_and_stamp = if options.project.is_none() && cache.is_some() {
                file_stamp(&metadata).map(|st| (path_cache_key("claude", path), st))
            } else {
                None
            };
            if let (Some(c), Some((key, stamp))) = (cache, &cache_key_and_stamp) {
                if let Some(entry) = c.get(key) {
                    if entry.stamp == *stamp && entry.max_limit >= options.max {
                        apply_cached_summary(
                            entry,
                            "claude",
                            options.cutoff,
                            &mut local_counts,
                            &mut local_malformed,
                            &mut local_sessions,
                        );
                        continue;
                    }
                }
            }

            session_hashes.clear();
            let mut file_malformed = 0u64;
            let mut file_unreadable = false;
            let mut file_session_max_ts: BTreeMap<String, i128> = BTreeMap::new();
            let mut file_events: Vec<CachedEvent> = Vec::new();

            let mut reader =
                BufReader::with_capacity(64 * 1024, file.take(options.max.saturating_add(1)));
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => {
                        file_unreadable = true;
                        break;
                    }
                }
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                let Ok(line) = std::str::from_utf8(&buf) else {
                    file_unreadable = true;
                    break;
                };
                let parsed = match serde_json::from_str::<MaybeClaudeLine>(line) {
                    Ok(MaybeClaudeLine(Some(rec))) => rec,
                    Ok(MaybeClaudeLine(None)) => continue,
                    Err(_) => {
                        file_malformed += 1;
                        continue;
                    }
                };
                if parsed.kind.as_deref() != Some("assistant") {
                    continue;
                }
                if let Some(project) = options.project {
                    let Some(cwd) = parsed.cwd.as_deref() else {
                        continue;
                    };
                    if !cwd_in_project(cwd, project) {
                        continue;
                    }
                }
                let Some(timestamp) = parsed
                    .timestamp
                    .as_deref()
                    .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
                else {
                    continue;
                };
                let Some(raw_session) = parsed.session_id.as_deref() else {
                    continue;
                };
                let session = if let Some(h) = session_hashes.get(raw_session) {
                    h.clone()
                } else {
                    let h = format!("{:x}", Sha256::digest(raw_session.as_bytes()));
                    session_hashes.insert(raw_session.to_owned(), h.clone());
                    h
                };

                let ts_ns = timestamp.unix_timestamp_nanos();
                if options.project.is_none() {
                    file_session_max_ts
                        .entry(session.clone())
                        .and_modify(|prev| {
                            if ts_ns > *prev {
                                *prev = ts_ns;
                            }
                        })
                        .or_insert(ts_ns);
                }

                let in_window = timestamp >= options.cutoff;
                if in_window {
                    local_sessions.insert(session.clone());
                }

                for tool in parsed.tools {
                    if options.project.is_none() {
                        file_events.push(CachedEvent {
                            ts_ns,
                            session: session.clone(),
                            kind: tool.kind.to_owned(),
                            name: tool.name.clone(),
                        });
                    }
                    if in_window {
                        let count = local_counts
                            .entry((tool.kind.to_owned(), tool.name))
                            .or_default();
                        count.uses += 1;
                        let breakdown = count.agents.entry("claude".into()).or_default();
                        breakdown.0 += 1;
                        breakdown.1.insert(session.clone());
                        count.sessions.insert(session.clone());
                        count.last = Some(count.last.map_or(timestamp, |t| t.max(timestamp)));
                    }
                }
            }
            if file_unreadable {
                local_skipped.count(SkipReason::Unreadable);
            }
            local_malformed += file_malformed;

            if !file_unreadable {
                if let Some((key, stamp)) = cache_key_and_stamp {
                    new_cache_entries.push((
                        key,
                        CachedFileSummary {
                            stamp,
                            max_limit: options.max,
                            malformed: file_malformed,
                            session_max_ts: file_session_max_ts.into_iter().collect(),
                            events: file_events,
                        },
                    ));
                }
            }
        }
        (
            local_counts,
            local_malformed,
            local_skipped,
            local_sessions,
            new_cache_entries,
        )
    };

    let mut all_new_cache = Vec::new();
    #[cfg(feature = "native")]
    {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(1);
        if workers > 1 && paths.len() >= 8 {
            let chunk_size = paths.len().div_ceil(workers);
            let parts: Vec<_> = std::thread::scope(|s| {
                let handles: Vec<_> = paths
                    .chunks(chunk_size)
                    .map(|chunk| s.spawn(move || scan_chunk(chunk)))
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for (lc, lm, ls, lses, lcache) in parts {
                merge_counts(counts, lc);
                *malformed += lm;
                skipped.merge(&ls);
                sessions.extend(lses);
                all_new_cache.extend(lcache);
            }
            return all_new_cache;
        }
    }
    let (lc, lm, ls, lses, lcache) = scan_chunk(&paths);
    merge_counts(counts, lc);
    *malformed += lm;
    skipped.merge(&ls);
    sessions.extend(lses);
    all_new_cache.extend(lcache);
    all_new_cache
}
