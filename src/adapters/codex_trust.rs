//! Codex hook trust.
//!
//! Codex skips a non-managed hook until the user trusts its exact definition
//! (`/hooks`), and stores that trust in `config.toml` as
//! `[hooks.state."<key>"] trusted_hash`. The hash is Codex's own and may
//! change between releases, so Muster never computes it: it asks
//! `codex app-server` (`hooks/list`) for the current hash of the hooks it
//! wrote and records it with `config/batchWrite`, as the Codex TUI does.
//!
//! This runs only after `muster sync` applied hooks the user approved, and
//! only for the hooks Muster wrote (same file, event and command); hooks the
//! user added by hand are left for `/hooks`. A record in the state directory
//! skips the app server when neither the hooks, the Codex version nor the
//! recorded trust changed.

use crate::platform::time::Instant;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::config::Hook;
use crate::output::{Diagnostic, Severity};

/// Record of the trust Muster last wrote, keyed by hooks file.
const RECORD: &str = "codex-hook-trust.json";
/// Upper bound for the whole app-server exchange.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Hooks Muster wrote to one Codex `hooks.json`, to be trusted after apply.
#[derive(Debug, Clone)]
pub(crate) struct HookTrust {
    /// The `hooks.json` Muster manages.
    pub hooks_file: PathBuf,
    /// Directory whose hooks Codex lists (the home directory or the project).
    pub cwd: PathBuf,
    /// Native event name (`PreToolUse`) -> hook, only events Codex supports.
    pub hooks: BTreeMap<String, Hook>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Record {
    codex: String,
    hooks: String,
    trusted: BTreeMap<String, String>,
}

/// What [`ensure`] did.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub diagnostics: Vec<Diagnostic>,
    /// Codex rewrote its `config.toml` to record the trust.
    pub wrote_config: bool,
}

/// Make Codex trust the hooks Muster wrote. Never fails the sync: problems
/// come back as warnings that say how to trust the hooks by hand.
pub(crate) fn ensure(
    trust: &HookTrust,
    codex_home: &Path,
    bin_dir: &Path,
    state_dir: &Path,
) -> Outcome {
    let (diagnostics, written) = check(trust, codex_home, bin_dir, state_dir);
    Outcome {
        diagnostics,
        wrote_config: written > 0,
    }
}

fn check(
    trust: &HookTrust,
    codex_home: &Path,
    bin_dir: &Path,
    state_dir: &Path,
) -> (Vec<Diagnostic>, usize) {
    let local = bin_dir.join("codex");
    let Some(exe) = local
        .is_file()
        .then_some(local)
        .or_else(|| crate::machine::find_executable("codex"))
    else {
        return (vec![untrusted("the `codex` command is not installed")], 0);
    };
    let version = match crate::machine::version_output(&exe) {
        Ok(version) => version,
        Err(why) => {
            return (
                vec![untrusted(&format!("`codex --version` failed: {why}"))],
                0,
            )
        }
    };
    let fingerprint = serde_json::to_string(&trust.hooks).expect("hooks serialize");
    let record_path = state_dir.join(RECORD);
    let mut records: BTreeMap<String, Record> = crate::platform::fs::read_to_string(&record_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let file_key = trust.hooks_file.display().to_string();
    if let Some(record) = records.get(&file_key) {
        if record.codex == version
            && record.hooks == fingerprint
            && record.trusted.len() == trust.hooks.len()
            && trusted_hashes(codex_home, record.trusted.keys())
                .is_some_and(|current| current == record.trusted)
        {
            return (Vec::new(), 0);
        }
    }

    let result = trust_with_app_server(&exe, codex_home, trust);
    let (trusted, written) = match result {
        Ok(outcome) => outcome,
        Err(why) => return (vec![untrusted(&why)], 0),
    };
    let mut diagnostics = Vec::new();
    let missing: Vec<&str> = trust
        .hooks
        .keys()
        .filter(|event| !trusted.contains_key(*event))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        diagnostics.push(untrusted(&format!(
            "Codex did not load hook(s) {} from {}{}",
            missing.join(", "),
            trust.hooks_file.display(),
            if trust.cwd.join(".codex/hooks.json") == trust.hooks_file {
                " (Codex loads project hooks only from projects it trusts)"
            } else {
                ""
            }
        )));
    }
    if written > 0 {
        diagnostics.push(
            Diagnostic::new(
                Severity::Info,
                "codex_hooks_trusted",
                format!("Codex now trusts {written} hook(s) Muster installed"),
            )
            .with_path(file_key.clone()),
        );
    }
    if missing.is_empty() {
        records.insert(
            file_key,
            Record {
                codex: version,
                hooks: fingerprint,
                trusted: trusted.into_values().collect(),
            },
        );
        let text = serde_json::to_string_pretty(&records).expect("record serializes");
        if let Err(error) = crate::platform::fs::write(&record_path, text) {
            diagnostics.push(Diagnostic::new(
                Severity::Warning,
                "codex_hook_trust_record",
                format!("cannot write {}: {error}", record_path.display()),
            ));
        }
    }
    (diagnostics, written)
}

fn untrusted(why: &str) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        "codex_hooks_untrusted",
        format!("Codex hooks Muster installed may not run yet: {why}"),
    )
    .with_suggestion("open Codex, run /hooks and trust the hooks Muster installed")
}

/// `trusted_hash` of each key in Codex's `config.toml`; `None` when any is
/// missing or the file cannot be read.
fn trusted_hashes<'k>(
    codex_home: &Path,
    keys: impl Iterator<Item = &'k String>,
) -> Option<BTreeMap<String, String>> {
    let text = crate::platform::fs::read_to_string(codex_home.join("config.toml")).ok()?;
    let config: toml::Table = toml::from_str(&text).ok()?;
    let state = config.get("hooks")?.get("state")?;
    keys.map(|key| {
        let hash = state.get(key)?.get("trusted_hash")?.as_str()?;
        Some((key.clone(), hash.to_owned()))
    })
    .collect()
}

/// Event -> (key, hash) for each of our hooks Codex lists, and how many
/// trust entries were written.
type Trusted = BTreeMap<String, (String, String)>;

fn trust_with_app_server(
    exe: &Path,
    codex_home: &Path,
    trust: &HookTrust,
) -> Result<(Trusted, usize), String> {
    let mut server = AppServer::start(exe, codex_home)?;
    server.request(
        "initialize",
        json!({"clientInfo": {"name": "muster", "version": env!("CARGO_PKG_VERSION")}}),
    )?;
    server.notify("initialized")?;
    let listing = server.request("hooks/list", json!({"cwds": [trust.cwd]}))?;
    let ours = same_file(&trust.hooks_file);
    let mut trusted = Trusted::new();
    let mut updates = serde_json::Map::new();
    for entry in listing["data"].as_array().into_iter().flatten() {
        for hook in entry["hooks"].as_array().into_iter().flatten() {
            let Some(source) = hook["sourcePath"].as_str() else {
                continue;
            };
            if same_file(Path::new(source)) != ours || hook["isManaged"] == true {
                continue;
            }
            let Some(event) = native_event(hook["eventName"].as_str().unwrap_or_default()) else {
                continue;
            };
            let Some(wanted) = trust.hooks.get(&event) else {
                continue;
            };
            if hook["command"].as_str() != Some(wanted.command.as_str()) {
                continue;
            }
            let (Some(key), Some(hash)) = (hook["key"].as_str(), hook["currentHash"].as_str())
            else {
                continue;
            };
            if hook["trustStatus"] != "trusted" {
                updates.insert(key.to_owned(), json!({"trusted_hash": hash}));
            }
            trusted.insert(event, (key.to_owned(), hash.to_owned()));
        }
    }
    let written = updates.len();
    if written > 0 {
        server.request(
            "config/batchWrite",
            json!({
                "edits": [{
                    "keyPath": "hooks.state",
                    "value": Value::Object(updates),
                    "mergeStrategy": "upsert",
                }],
                "reloadUserConfig": true,
            }),
        )?;
    }
    Ok((trusted, written))
}

fn same_file(path: &Path) -> PathBuf {
    crate::platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `preToolUse` -> `PreToolUse`.
fn native_event(camel: &str) -> Option<String> {
    let mut chars = camel.chars();
    let first = chars.next()?;
    Some(first.to_ascii_uppercase().to_string() + chars.as_str())
}

/// A `codex app-server` speaking JSON-RPC over stdio, one message per line.
struct AppServer {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    deadline: Instant,
}

impl AppServer {
    fn start(exe: &Path, codex_home: &Path) -> Result<Self, String> {
        let mut child = Command::new(exe)
            .arg("app-server")
            .env("CODEX_HOME", codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start `codex app-server`: {e}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
            next_id: 1,
            deadline: Instant::now() + TIMEOUT,
        })
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        writeln!(self.stdin, "{message}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("`codex app-server` closed its input: {e}"))
    }

    fn notify(&mut self, method: &str) -> Result<(), String> {
        self.send(&json!({"method": method}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).map_err(|_| {
                format!("`codex app-server` did not answer `{method}` in time or exited")
            })?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            // Skip notifications and requests from the server.
            if message.get("method").is_some() || message["id"] != id {
                continue;
            }
            if let Some(error) = message.get("error") {
                let text = error["message"].as_str().unwrap_or("unknown error");
                return Err(format!("`codex app-server` refused `{method}`: {text}"));
            }
            return Ok(message["result"].clone());
        }
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::native_event;

    #[test]
    fn native_event_restores_pascal_case() {
        assert_eq!(native_event("preToolUse").as_deref(), Some("PreToolUse"));
        assert_eq!(native_event("stop").as_deref(), Some("Stop"));
        assert_eq!(native_event(""), None);
    }
}
