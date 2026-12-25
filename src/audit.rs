//! Local audit history: `<state>/history.jsonl`, one event per line.
//!
//! Records sensitive actions such as secret reveals (who/what/when, never
//! values). Lives in local state: it describes this machine, not the fleet.

use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde_json::{json, Value};

use crate::errors::MusterError;

const FILE: &str = "history.jsonl";
/// Bytes [`page`] reads from the end of the log before it looks further back.
const TAIL_WINDOW: u64 = 64 * 1024;

/// Append an event `{at, action, subject}`. Failing to record is an
/// error: callers must not perform the audited action without its record.
pub fn record(state_dir: &Path, action: &str, subject: &str) -> Result<(), MusterError> {
    record_event(
        state_dir,
        action,
        subject,
        crate::machine::load_name(state_dir).as_deref(),
    )
}

/// Append an event attributed to the calling agent, without secret values.
pub fn record_with_actor(
    state_dir: &Path,
    action: &str,
    subject: &str,
    actor: &str,
) -> Result<(), MusterError> {
    record_event(state_dir, action, subject, Some(actor))
}

/// Append an event with extra fields (`secret.fetch`: method, host, path,
/// status, outcome, reason). Callers never pass values or query strings.
pub fn record_fields(
    state_dir: &Path,
    action: &str,
    subject: &str,
    actor: &str,
    fields: serde_json::Map<String, Value>,
) -> Result<(), MusterError> {
    write_event(state_dir, action, subject, Some(actor), fields)
}

fn record_event(
    state_dir: &Path,
    action: &str,
    subject: &str,
    actor: Option<&str>,
) -> Result<(), MusterError> {
    write_event(state_dir, action, subject, actor, serde_json::Map::new())
}

fn write_event(
    state_dir: &Path,
    action: &str,
    subject: &str,
    actor: Option<&str>,
    fields: serde_json::Map<String, Value>,
) -> Result<(), MusterError> {
    let at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let mut line = json!({ "at": at, "action": action, "subject": subject, "actor": actor });
    for (key, value) in fields {
        line[key] = value;
    }
    let path = state_dir.join(FILE);
    let io = |e: std::io::Error| MusterError::Operational(format!("{}: {e}", path.display()));
    crate::lock::create_private_dir(state_dir)?;
    let mut options = crate::platform::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path).map_err(io)?;
    // One write per event: formatting straight into the file issues dozens, and
    // the lines of commands running at the same time would mix.
    file.write_all(format!("{line}\n").as_bytes()).map_err(io)
}

/// Recorded events, oldest first. A missing file means no events.
pub fn events(state_dir: &Path) -> Result<Vec<Value>, MusterError> {
    let path = state_dir.join(FILE);
    let text = match crate::platform::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(MusterError::Operational(format!("{}: {e}", path.display()))),
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

/// The newest `limit` events recorded before byte `before` (default: the end
/// of the log), oldest first, and the byte where the oldest of them starts:
/// the `before` of the next page. The log only grows at its end, so that byte
/// keeps its meaning while events are appended. Reads just the end of the log
/// and, like [`events`], skips lines that do not parse.
pub(crate) fn page(
    state_dir: &Path,
    limit: usize,
    before: Option<u64>,
) -> Result<(Vec<Value>, u64), MusterError> {
    let path = state_dir.join(FILE);
    match open(&path)? {
        Some(mut log) => tail(&mut log, limit, before).map_err(|e| io_error(&path, e)),
        None => Ok((Vec::new(), 0)),
    }
}

/// How many events the log holds before byte `end`. It has to read all of
/// them, because a line that does not parse is not an event, but it keeps one
/// line in memory at a time and builds no values.
pub(crate) fn count_before(state_dir: &Path, end: u64) -> Result<usize, MusterError> {
    let path = state_dir.join(FILE);
    let Some(log) = open(&path)? else {
        return Ok(0);
    };
    let mut log = std::io::BufReader::with_capacity(TAIL_WINDOW as usize, log.take(end));
    let (mut events, mut line) = (0, String::new());
    while log.read_line(&mut line).map_err(|e| io_error(&path, e))? > 0 {
        events += usize::from(serde_json::from_str::<serde::de::IgnoredAny>(&line).is_ok());
        line.clear();
    }
    Ok(events)
}

fn open(path: &Path) -> Result<Option<crate::platform::fs::File>, MusterError> {
    match crate::platform::fs::File::open(path) {
        Ok(log) => Ok(Some(log)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path, e)),
    }
}

fn io_error(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

fn tail(
    log: &mut (impl Read + Seek),
    limit: usize,
    before: Option<u64>,
) -> std::io::Result<(Vec<Value>, u64)> {
    let len = log.seek(SeekFrom::End(0))?;
    let end = before.map_or(len, |byte| byte.min(len));
    let mut window = TAIL_WINDOW;
    loop {
        let from = end.saturating_sub(window);
        log.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        log.by_ref().take(end - from).read_to_end(&mut bytes)?;
        // A window that opens mid-log may cut its first line: leave that line
        // to a wider window.
        let whole = match from {
            0 => 0,
            _ => bytes
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |i| i + 1),
        };
        let mut start = from + bytes.len() as u64;
        let mut events = Vec::new();
        for line in bytes[whole..].split_inclusive(|b| *b == b'\n').rev() {
            if events.len() == limit {
                break;
            }
            start -= line.len() as u64;
            // The same failure as reading the whole log into a string.
            let line = std::str::from_utf8(line).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                )
            })?;
            events.extend(serde_json::from_str::<Value>(line).ok());
        }
        if events.len() == limit || from == 0 {
            events.reverse();
            return Ok((events, start));
        }
        window = window.saturating_mul(4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_recorded_at_the_same_time_stay_whole() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..200 {
                        record_with_actor(dir.path(), "secret.exec", "op://a/b/c", "claude")
                            .unwrap();
                    }
                });
            }
        });
        // `events` skips lines it cannot parse: a torn one is a lost record.
        assert_eq!(events(dir.path()).unwrap().len(), 8 * 200);
    }

    /// A log that counts the bytes read from it.
    struct Counted(std::io::Cursor<Vec<u8>>, usize);

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1 += n;
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }

    fn event(n: usize) -> String {
        json!({ "at": "2026-12-01T00:00:00Z", "action": "secret.get", "subject": format!("app/{n}"), "actor": null })
            .to_string()
    }

    fn subjects(events: &[Value]) -> Vec<&str> {
        events
            .iter()
            .map(|e| e["subject"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_page_reads_only_the_end_of_a_long_log() {
        let text: String = (0..50_000).map(|n| event(n) + "\n").collect();
        let total = text.len();
        let mut log = Counted(std::io::Cursor::new(text.into_bytes()), 0);
        let (newest, start) = tail(&mut log, 10, None).unwrap();
        assert_eq!(subjects(&newest)[0], "app/49990");
        assert_eq!(subjects(&newest)[9], "app/49999");
        let (older, _) = tail(&mut log, 10, Some(start)).unwrap();
        assert_eq!(subjects(&older)[9], "app/49989");
        assert!(total > 4_000_000);
        assert!(log.1 as u64 <= 2 * TAIL_WINDOW, "{} bytes read", log.1);
    }

    /// Pages of every size, joined, are exactly what `events` returns, with
    /// torn and blank lines, a line longer than the window and no final
    /// newline; `count_before` agrees at every cursor.
    #[test]
    fn pages_and_counts_add_up_to_all_events() {
        let dir = tempfile::tempdir().unwrap();
        let long = json!({ "subject": "x".repeat(3 * TAIL_WINDOW as usize) }).to_string();
        let torn = r#"{"at":"2026{"at":"2026-12-01T00:00:00Z"}"#.to_string();
        let mut lines: Vec<String> = (0..40).map(event).collect();
        lines.insert(35, torn.clone());
        lines.insert(20, long);
        lines.insert(10, String::new());
        lines.insert(0, torn.clone());
        for ending in ["", "\n", "\r\n", "\n{\"at\":\"20"] {
            let log = lines.join("\n") + ending;
            std::fs::write(dir.path().join(FILE), log).unwrap();
            let all = events(dir.path()).unwrap();
            assert_eq!(all.len(), 41);
            for limit in [1, 7, 41, 100] {
                let (mut joined, mut before) = (Vec::new(), None);
                while before != Some(0) {
                    let (mut page, start) = page(dir.path(), limit, before).unwrap();
                    assert!(page.len() <= limit);
                    page.append(&mut joined);
                    joined = page;
                    assert_eq!(
                        count_before(dir.path(), start).unwrap(),
                        all.len() - joined.len()
                    );
                    before = Some(start);
                }
                assert_eq!(joined, all, "limit {limit}, ending {ending:?}");
            }
        }
    }

    #[test]
    fn a_cursor_keeps_its_place_while_events_are_appended() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..5 {
            record_with_actor(dir.path(), "secret.get", &n.to_string(), "box").unwrap();
        }
        let (_, start) = page(dir.path(), 2, None).unwrap();
        record_with_actor(dir.path(), "secret.get", "5", "box").unwrap();
        let (older, _) = page(dir.path(), 2, Some(start)).unwrap();
        assert_eq!(subjects(&older), ["1", "2"]);
    }

    #[test]
    fn a_log_that_is_not_text_fails_like_a_full_read() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(page(dir.path(), 3, None).unwrap(), (Vec::new(), 0));
        assert_eq!(count_before(dir.path(), 9).unwrap(), 0);
        std::fs::write(dir.path().join(FILE), b"{}\n\xff\n").unwrap();
        let full = events(dir.path()).unwrap_err().to_string();
        assert_eq!(page(dir.path(), 3, None).unwrap_err().to_string(), full);
        assert_eq!(count_before(dir.path(), 9).unwrap_err().to_string(), full);
    }
}
