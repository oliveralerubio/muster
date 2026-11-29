//! The output contract: one JSON envelope on stdout (JSON mode) or plain text;
//! diagnostics and progress always go to stderr in text mode.

use std::io::Write;

use serde::Serialize;
use serde_json::Value;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub code: String,
    pub message: String,
    pub severity: Severity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// How to fix the problem (a command or a short instruction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

impl Diagnostic {
    pub fn new(severity: Severity, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            severity,
            path: None,
            suggestion: None,
        }
    }

    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, code, message)
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }
}

#[derive(Debug, Serialize)]
pub struct Envelope {
    pub schema_version: u32,
    pub command: String,
    pub ok: bool,
    pub result: Value,
    pub diagnostics: Vec<Diagnostic>,
}

impl Envelope {
    pub fn new(command: &str, ok: bool, result: Value, diagnostics: Vec<Diagnostic>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: command.to_string(),
            ok,
            result,
            diagnostics,
        }
    }
}

/// The JSON text of an envelope, as printed by `--format json` (and returned
/// verbatim by MCP tools).
pub fn json_text(envelope: &Envelope) -> String {
    serde_json::to_string_pretty(envelope).expect("envelope serializes")
}

/// Print an envelope. Write errors (e.g. a closed pipe) are ignored on purpose.
pub fn render(envelope: &Envelope, format: Format, quiet: bool) {
    let mut stdout = std::io::stdout().lock();
    match format {
        Format::Json => {
            let _ = writeln!(stdout, "{}", json_text(envelope));
        }
        Format::Text => {
            if envelope.command == "why" {
                if let Some(matches) = envelope.result["matches"].as_array() {
                    for item in matches {
                        let agents = item["agents"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_default();
                        let _ = writeln!(
                            stdout,
                            "{}:{}  [{}, {}]  {}",
                            item["file"].as_str().unwrap_or_default(),
                            item["line"],
                            item["layer"].as_str().unwrap_or_default(),
                            agents,
                            item["excerpt"].as_str().unwrap_or_default()
                        );
                    }
                }
            } else if envelope.command == "skill.add"
                && envelope.result["skills"].as_array().is_some_and(|skills| {
                    skills.first().is_some_and(|item| {
                        item.as_object()
                            .is_some_and(|obj| obj.contains_key("description"))
                    })
                })
            {
                let source = envelope.result["source"].as_str().unwrap_or_default();
                let path = envelope.result["path"].as_str().unwrap_or(".");
                let commit = envelope.result["commit"].as_str().unwrap_or_default();
                let short_commit = &commit[..commit.len().min(7)];
                let _ = writeln!(
                    stdout,
                    "Source: {source} (path: {path}, commit: {short_commit})"
                );
                if let Some(skills) = envelope.result["skills"].as_array() {
                    for item in skills {
                        let name = item["name"].as_str().unwrap_or_default();
                        let version = item["version"]
                            .as_str()
                            .map(|v| format!(" ({v})"))
                            .unwrap_or_default();
                        let desc = item["description"]
                            .as_str()
                            .map(|d| format!(" - {d}"))
                            .unwrap_or_default();
                        let dep = item["deprecated"]
                            .as_str()
                            .map(|r| {
                                if r.is_empty() {
                                    " [deprecated]".to_string()
                                } else {
                                    format!(" [deprecated: {r}]")
                                }
                            })
                            .unwrap_or_default();
                        let _ = writeln!(stdout, "  {name}{version}{desc}{dep}");
                    }
                }
            } else if envelope.command == "secret.run" && envelope.result["stdout"].is_string() {
                if let Some(out) = envelope.result["stdout"].as_str() {
                    let _ = write!(stdout, "{out}");
                }
                if let Some(err) = envelope.result["stderr"].as_str() {
                    let mut stderr = std::io::stderr().lock();
                    let _ = write!(stderr, "{err}");
                }
            } else {
                match &envelope.result {
                    Value::Null => {}
                    Value::String(s) => {
                        let _ = writeln!(stdout, "{s}");
                    }
                    other => {
                        let text = serde_json::to_string_pretty(other).expect("result serializes");
                        let _ = writeln!(stdout, "{text}");
                    }
                }
            }
            let mut stderr = std::io::stderr().lock();
            for d in &envelope.diagnostics {
                if quiet && d.severity != Severity::Error {
                    continue;
                }
                let severity = d.severity.as_str();
                let at = d
                    .path
                    .as_deref()
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default();
                let _ = writeln!(stderr, "{severity}[{}]: {}{at}", d.code, d.message);
                if let Some(suggestion) = &d.suggestion {
                    let _ = writeln!(stderr, "  hint: {suggestion}");
                }
            }
        }
    }
}
