//! Local audit history: `<state>/history.jsonl`, one event per line.
//!
//! Records sensitive actions such as secret reveals (who/what/when, never
//! values). Lives in local state: it describes this machine, not the fleet.

use std::io::Write;
use std::path::Path;

use serde_json::{json, Value};

use crate::errors::MusterError;

const FILE: &str = "history.jsonl";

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
}
