use std::borrow::Cow;
use std::fmt;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use super::*;

struct ParsedCodexPayload {
    kind: Option<String>,
    id: Option<String>,
    cwd: Option<String>,
    name: Option<String>,
    input: Option<String>,
    arguments: Option<Value>,
    invocation_server: Option<String>,
}

struct ParsedCodexLine {
    kind: Option<String>,
    timestamp: Option<String>,
    payload: Option<ParsedCodexPayload>,
}

struct MaybeCodexLine(Option<ParsedCodexLine>);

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

struct InvocationSeed<'a>(&'a mut Option<String>);
impl<'de> DeserializeSeed<'de> for InvocationSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Option<String>);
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
                    if key.as_ref() == "server" {
                        *self.0 = map.next_value::<OptStr>()?.0;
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

struct PayloadSeed<'a>(&'a mut Option<ParsedCodexPayload>);
impl<'de> DeserializeSeed<'de> for PayloadSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut Option<ParsedCodexPayload>);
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
                let mut kind = None;
                let mut id = None;
                let mut cwd = None;
                let mut name = None;
                let mut input = None;
                let mut arguments = None;
                let mut invocation_server = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "type" => kind = map.next_value::<OptStr>()?.0,
                        "id" => id = map.next_value::<OptStr>()?.0,
                        "cwd" => cwd = map.next_value::<OptStr>()?.0,
                        "name" => name = map.next_value::<OptStr>()?.0,
                        "input" => input = map.next_value::<OptStr>()?.0,
                        "arguments" => arguments = Some(map.next_value::<Value>()?),
                        "invocation" => {
                            map.next_value_seed(InvocationSeed(&mut invocation_server))?
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                *self.0 = Some(ParsedCodexPayload {
                    kind,
                    id,
                    cwd,
                    name,
                    input,
                    arguments,
                    invocation_server,
                });
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

impl<'de> Deserialize<'de> for MaybeCodexLine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LineVisitor;
        impl<'de> Visitor<'de> for LineVisitor {
            type Value = MaybeCodexLine;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeCodexLine(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaybeCodexLine(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaybeCodexLine(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeCodexLine(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MaybeCodexLine(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeCodexLine(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeCodexLine(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind: Option<String> = None;
                let mut timestamp: Option<String> = None;
                let mut payload: Option<ParsedCodexPayload> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "type" => kind = map.next_value::<OptStr>()?.0,
                        "timestamp" => timestamp = map.next_value::<OptStr>()?.0,
                        "payload" => {
                            if kind.as_deref().is_some_and(|k| {
                                !matches!(k, "session_meta" | "event_msg" | "response_item")
                            }) {
                                let _ = map.next_value::<IgnoredAny>()?;
                            } else {
                                map.next_value_seed(PayloadSeed(&mut payload))?;
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(MaybeCodexLine(Some(ParsedCodexLine {
                    kind,
                    timestamp,
                    payload,
                })))
            }
        }
        deserializer.deserialize_any(LineVisitor)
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
        if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            files.push(path);
        }
    }
}

pub(super) fn scan_codex(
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
                file_stamp(&metadata).map(|st| (path_cache_key("codex", path), st))
            } else {
                None
            };
            if let (Some(c), Some((key, stamp))) = (cache, &cache_key_and_stamp) {
                if let Some(entry) = c.get(key) {
                    if entry.stamp == *stamp && entry.max_limit >= options.max {
                        apply_cached_summary(
                            entry,
                            "codex",
                            options.cutoff,
                            &mut local_counts,
                            &mut local_malformed,
                            &mut local_sessions,
                        );
                        continue;
                    }
                }
            }

            let mut session: Option<String> = None;
            let mut cwd: Option<String> = None;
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
                let parsed = match serde_json::from_str::<MaybeCodexLine>(line) {
                    Ok(MaybeCodexLine(Some(rec))) => rec,
                    Ok(MaybeCodexLine(None)) => continue,
                    Err(_) => {
                        file_malformed += 1;
                        continue;
                    }
                };
                let rec_type = parsed.kind.as_deref().unwrap_or("");
                if rec_type == "session_meta" {
                    if let Some(payload) = parsed.payload {
                        session = payload
                            .id
                            .as_deref()
                            .map(|id| format!("{:x}", Sha256::digest(id.as_bytes())));
                        cwd = payload.cwd;
                    } else {
                        session = None;
                        cwd = None;
                    }
                    continue;
                }
                if let Some(project) = options.project {
                    let Some(cwd_str) = cwd.as_deref() else {
                        continue;
                    };
                    if !cwd_in_project(cwd_str, project) {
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
                let Some(session_str) = session.as_ref() else {
                    continue;
                };
                let ts_ns = timestamp.unix_timestamp_nanos();
                if options.project.is_none() {
                    file_session_max_ts
                        .entry(session_str.clone())
                        .and_modify(|prev| {
                            if ts_ns > *prev {
                                *prev = ts_ns;
                            }
                        })
                        .or_insert(ts_ns);
                }
                let in_window = timestamp >= options.cutoff;
                if in_window {
                    local_sessions.insert(session_str.clone());
                }
                let Some(payload) = parsed.payload else {
                    continue;
                };
                let payload_type = payload.kind.as_deref().unwrap_or("");
                if rec_type == "event_msg" && payload_type == "mcp_tool_call_end" {
                    if let Some(server) = payload
                        .invocation_server
                        .as_deref()
                        .filter(|s| valid_item_name(s))
                    {
                        if options.project.is_none() {
                            file_events.push(CachedEvent {
                                ts_ns,
                                session: session_str.clone(),
                                kind: "mcp".into(),
                                name: server.into(),
                            });
                        }
                        if in_window {
                            let count = local_counts
                                .entry(("mcp".into(), server.into()))
                                .or_default();
                            count.uses += 1;
                            let breakdown = count.agents.entry("codex".into()).or_default();
                            breakdown.0 += 1;
                            breakdown.1.insert(session_str.clone());
                            count.sessions.insert(session_str.clone());
                            count.last = Some(count.last.map_or(timestamp, |t| t.max(timestamp)));
                        }
                    }
                    continue;
                }
                if rec_type == "response_item" && payload_type == "function_call" {
                    if matches!(
                        payload.name.as_deref(),
                        Some("exec_command" | "shell_command" | "shell")
                    ) {
                        let arguments = payload
                            .arguments
                            .as_ref()
                            .map(Value::to_string)
                            .unwrap_or_else(|| "null".to_owned());
                        count_skill_reads(
                            &arguments,
                            timestamp,
                            ts_ns,
                            in_window,
                            session_str,
                            options.project.is_none(),
                            &mut local_counts,
                            &mut file_events,
                        );
                    }
                    continue;
                }
                if rec_type != "response_item"
                    || payload_type != "custom_tool_call"
                    || payload.name.as_deref() != Some("exec")
                {
                    continue;
                }
                let Some(input) = payload.input.as_deref() else {
                    continue;
                };
                if !input.contains("tools.exec_command") {
                    continue;
                }
                count_skill_reads(
                    input,
                    timestamp,
                    ts_ns,
                    in_window,
                    session_str,
                    options.project.is_none(),
                    &mut local_counts,
                    &mut file_events,
                );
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

#[allow(clippy::too_many_arguments)]
fn count_skill_reads(
    text: &str,
    timestamp: OffsetDateTime,
    ts_ns: i128,
    in_window: bool,
    session: &str,
    record_cache: bool,
    counts: &mut BTreeMap<(String, String), Count>,
    file_events: &mut Vec<CachedEvent>,
) {
    let reads_with_reader = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| matches!(token, "cat" | "sed" | "head" | "less" | "bat" | "rg"));
    if !reads_with_reader {
        return;
    }
    for suffix in text.split("/skills/").skip(1) {
        let Some((name, _)) = suffix.split_once("/SKILL.md") else {
            continue;
        };
        if !valid_item_name(name) {
            continue;
        }
        if record_cache {
            file_events.push(CachedEvent {
                ts_ns,
                session: session.to_owned(),
                kind: "skill".into(),
                name: name.into(),
            });
        }
        if in_window {
            let count = counts.entry(("skill".into(), name.into())).or_default();
            count.uses += 1;
            let breakdown = count.agents.entry("codex".into()).or_default();
            breakdown.0 += 1;
            breakdown.1.insert(session.to_owned());
            count.sessions.insert(session.to_owned());
            count.last = Some(count.last.map_or(timestamp, |t| t.max(timestamp)));
        }
    }
}
