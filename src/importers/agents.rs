//! Read the configuration the stable agents already keep on this machine
//! (user scope) into canonical manifest pieces. Reads only; `muster import
//! agents` merges the result and writes it.
//!
//! Secrets never pass through: MCP `env`/`headers` keep references, turn
//! `${VAR}` into `env://VAR` and drop literals under secret-looking keys or
//! that look like tokens (see [`super::cuartel::sanitize`]). A server, hook or
//! permission that embeds a literal token elsewhere is skipped whole. AI
//! providers come from [`super::ai_providers::detect`], which only proposes
//! placeholder references and never reads login stores.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlEmitter};

use super::cuartel::{env_var, looks_secret};
use crate::adapters::config::{AiProvider, Hook, McpServer, Permissions};
use crate::adapters::{unwrap_markdown_block, Base};
use crate::engine::{ParsedFrontmatter, Roots};
use crate::output::{Diagnostic, Severity};
use crate::secrets;

/// Native shape of an agent's user-scope MCP server list.
#[derive(Clone, Copy)]
enum McpFormat {
    /// `{"mcpServers": {name: {command, args, env, url|serverUrl, headers}}}`.
    McpServers,
    /// Codex `config.toml`: `[mcp_servers.<name>]`.
    Codex,
    /// OpenCode `opencode.json`: `{"mcp": {name: {type, command[], environment, url, headers}}}`.
    OpenCode,
}

/// Native shape of an agent's subagent files.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubagentFormat {
    /// The canonical Markdown format (Claude Code, Antigravity, Pi).
    Canonical,
    /// Codex `<name>.toml` custom agents.
    CodexToml,
    /// OpenCode Markdown agents (`description`, `mode`, `model`).
    OpenCode,
}

/// Where one stable agent keeps its user-scope configuration.
struct Layout {
    id: &'static str,
    /// Instruction files, in reading order.
    instructions: &'static [(Base, &'static str)],
    mcp: Option<(Base, &'static str, McpFormat)>,
    /// Files holding the model and other settings.
    settings: &'static [(Base, &'static str)],
    subagents: (Base, &'static str, SubagentFormat),
    /// Skills folder, which also marks the agent as present.
    skills: Option<(Base, &'static str)>,
}

const LAYOUTS: &[Layout] = &[
    Layout {
        id: "claude",
        instructions: &[(Base::Home, CLAUDE_MD), (Base::Home, CLAUDE_AGENTS_MD)],
        mcp: Some((Base::Home, ".claude.json", McpFormat::McpServers)),
        settings: &[(Base::Home, ".claude/settings.json")],
        subagents: (Base::Home, ".claude/agents", SubagentFormat::Canonical),
        skills: Some((Base::Home, ".claude/skills")),
    },
    Layout {
        id: "codex",
        instructions: &[(Base::Home, ".codex/AGENTS.md")],
        mcp: Some((Base::Home, ".codex/config.toml", McpFormat::Codex)),
        settings: &[(Base::Home, ".codex/config.toml")],
        subagents: (Base::Home, ".codex/agents", SubagentFormat::CodexToml),
        skills: Some((Base::Home, ".agents/skills")),
    },
    Layout {
        id: "opencode",
        instructions: &[(Base::XdgConfig, "opencode/AGENTS.md")],
        mcp: Some((
            Base::XdgConfig,
            "opencode/opencode.json",
            McpFormat::OpenCode,
        )),
        settings: &[(Base::XdgConfig, "opencode/opencode.json")],
        subagents: (Base::XdgConfig, "opencode/agents", SubagentFormat::OpenCode),
        skills: Some((Base::XdgConfig, "opencode/skills")),
    },
    Layout {
        id: "antigravity",
        instructions: &[(Base::Home, ".gemini/AGENTS.md")],
        mcp: Some((
            Base::Home,
            ".gemini/config/mcp_config.json",
            McpFormat::McpServers,
        )),
        settings: &[],
        subagents: (
            Base::Home,
            ".gemini/antigravity-cli/agents",
            SubagentFormat::Canonical,
        ),
        skills: Some((Base::Home, ".gemini/antigravity-cli/skills")),
    },
    Layout {
        id: "pi",
        instructions: &[(Base::Home, ".pi/agent/AGENTS.md")],
        mcp: Some((Base::Home, ".pi/agent/mcp.json", McpFormat::McpServers)),
        settings: &[(Base::Home, ".pi/agent/settings.json")],
        subagents: (Base::Home, ".pi/agent/agents", SubagentFormat::Canonical),
        skills: Some((Base::Home, ".pi/agent/skills")),
    },
];

const CLAUDE_MD: &str = ".claude/CLAUDE.md";
const CLAUDE_AGENTS_MD: &str = ".claude/AGENTS.md";
/// The line Muster writes into CLAUDE.md so it loads the AGENTS.md copy.
const CLAUDE_IMPORT_STUB: &str = "@AGENTS.md";

/// Adapter ids this importer reads, in priority order: the first agent with
/// instructions provides the shared AGENTS.md.
pub fn supported() -> Vec<&'static str> {
    LAYOUTS.iter().map(|l| l.id).collect()
}

/// Stable agents with at least one native user-scope file on this machine.
pub fn present(roots: &Roots) -> Vec<&'static str> {
    LAYOUTS
        .iter()
        .filter(|layout| {
            let subagents = (layout.subagents.0, layout.subagents.1);
            layout
                .instructions
                .iter()
                .chain(
                    layout
                        .mcp
                        .iter()
                        .map(|(b, p, _)| (*b, *p))
                        .collect::<Vec<_>>()
                        .iter(),
                )
                .chain(layout.settings)
                .chain(std::iter::once(&subagents))
                .chain(layout.skills.iter())
                .any(|(base, path)| crate::platform::exists(&roots.base(*base).join(path)))
        })
        .map(|layout| layout.id)
        .collect()
}

/// One agent's instructions after removing Muster's own markup.
pub struct FoundInstructions {
    pub agent: &'static str,
    /// What the agent reads, ready to become AGENTS.md (ends with `\n`).
    pub text: String,
    /// Each native file that contributed, with its whole text minus Muster's
    /// block markers (what the file says once the import adopts it).
    pub files: Vec<(PathBuf, String)>,
}

pub struct FoundMcp {
    pub agent: &'static str,
    pub name: String,
    pub server: McpServer,
}

/// A literal credential found in an imported MCP server's `env` or `headers`.
/// The server now names it by `reference`; the import stores `value` in the
/// vault under that reference.
pub struct FoundLiteral {
    pub agent: &'static str,
    pub server: String,
    pub reference: String,
    pub value: crate::secrets::SecretValue,
}

pub struct FoundSubagent {
    pub agent: &'static str,
    pub name: String,
    /// Canonical `<name>.md` contents.
    pub text: String,
    pub path: PathBuf,
}

#[derive(Default)]
pub struct Scan {
    pub instructions: Vec<FoundInstructions>,
    pub mcp: Vec<FoundMcp>,
    /// MCP servers left in an agent's own file (agent, name): another
    /// agent's same-named server must not replace them on apply.
    pub mcp_kept_native: Vec<(&'static str, String)>,
    /// Literal credentials of imported MCP servers, to store in the vault.
    pub mcp_literals: Vec<FoundLiteral>,
    /// Model per adapter id.
    pub models: BTreeMap<String, String>,
    pub permissions: Option<Permissions>,
    pub hooks: BTreeMap<String, Hook>,
    pub packages: BTreeMap<String, Vec<String>>,
    pub ai_providers: BTreeMap<String, AiProvider>,
    pub subagents: Vec<FoundSubagent>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Scan {
    fn warn(&mut self, code: &str, message: String, path: &Path) {
        self.diagnostics.push(
            Diagnostic::new(Severity::Warning, code, message).with_path(path.display().to_string()),
        );
    }

    fn info(&mut self, code: &str, message: String, path: &Path) {
        self.diagnostics.push(
            Diagnostic::new(Severity::Info, code, message).with_path(path.display().to_string()),
        );
    }
}

/// Read the native configuration of `agents` (ids from [`supported`]).
pub fn scan(roots: &Roots, agents: &[&str]) -> Scan {
    let mut scan = Scan::default();
    for layout in LAYOUTS.iter().filter(|l| agents.contains(&l.id)) {
        read_instructions(roots, layout, &mut scan);
        if let Some((base, path, format)) = layout.mcp {
            read_mcp(layout.id, &roots.base(base).join(path), format, &mut scan);
        }
        for (base, path) in layout.settings {
            read_settings(layout.id, &roots.base(*base).join(path), &mut scan);
        }
        let (base, dir, format) = layout.subagents;
        read_subagents(layout.id, &roots.base(base).join(dir), format, &mut scan);
    }
    // Provider endpoints, only from the agents being imported and from the
    // file each one really reads (OpenCode's honours $XDG_CONFIG_HOME).
    for (agent, native, base, rel) in [
        (
            "claude",
            ".claude/settings.json",
            Base::Home,
            ".claude/settings.json",
        ),
        (
            "codex",
            ".codex/config.toml",
            Base::Home,
            ".codex/config.toml",
        ),
        (
            "opencode",
            ".config/opencode/opencode.json",
            Base::XdgConfig,
            "opencode/opencode.json",
        ),
    ] {
        if !agents.contains(&agent) {
            continue;
        }
        let path = roots.base(base).join(rel);
        let Some(text) = read_text(&path, &mut scan) else {
            continue;
        };
        match super::ai_providers::detect(native, &text) {
            Ok(found) => scan.ai_providers.extend(found),
            Err(_) => scan.warn(
                "import_unreadable",
                format!(
                    "{} is not valid; its AI providers were not imported",
                    path.display()
                ),
                &path,
            ),
        }
    }
    scan
}

// ---------------------------------------------------------------------------
// files
// ---------------------------------------------------------------------------

fn read_text(path: &Path, scan: &mut Scan) -> Option<String> {
    match crate::platform::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => None,
        Err(e) => {
            scan.warn(
                "import_unreadable",
                format!("cannot read {}: {e}; skipped", path.display()),
                path,
            );
            None
        }
    }
}

/// JSON or TOML (by extension) as JSON. Parser messages can quote the file,
/// secrets included, so they are never repeated.
fn read_structured(path: &Path, scan: &mut Scan) -> Option<Value> {
    let text = read_text(path, scan)?;
    if text.trim().is_empty() {
        return None;
    }
    let parsed = if path.extension().is_some_and(|e| e == "toml") {
        toml::from_str::<toml::Value>(&text)
            .ok()
            .and_then(|v| serde_json::to_value(v).ok())
    } else {
        serde_json::from_str::<Value>(&text).ok()
    };
    if parsed.is_none() {
        scan.warn(
            "import_unreadable",
            format!(
                "{} is not valid; nothing was imported from it",
                path.display()
            ),
            path,
        );
    }
    parsed
}

// ---------------------------------------------------------------------------
// instructions
// ---------------------------------------------------------------------------

fn read_instructions(roots: &Roots, layout: &Layout, scan: &mut Scan) {
    let mut files = Vec::new();
    for (base, rel) in layout.instructions {
        let path = roots.base(*base).join(rel);
        if let Some(text) = read_text(&path, scan) {
            let text = unwrap_markdown_block(&text).trim().to_string();
            if !text.is_empty() {
                files.push((*rel, path, text));
            }
        }
    }
    let text = if layout.id == "claude" {
        // CLAUDE.md is what Claude Code reads; ~/.claude/AGENTS.md only
        // counts when CLAUDE.md loads it through the `@AGENTS.md` line.
        let claude = files.iter().find(|(rel, ..)| *rel == CLAUDE_MD);
        let copy = files
            .iter()
            .find(|(rel, ..)| *rel == CLAUDE_AGENTS_MD)
            .map(|(_, _, text)| text.clone());
        let (rest, loads_copy) = match claude {
            Some((_, _, text)) => {
                let loads = text.lines().any(|l| l.trim() == CLAUDE_IMPORT_STUB);
                let rest: Vec<&str> = text
                    .lines()
                    .filter(|l| l.trim() != CLAUDE_IMPORT_STUB)
                    .collect();
                (rest.join("\n").trim().to_string(), loads)
            }
            None => (String::new(), true),
        };
        if !loads_copy {
            files.retain(|(rel, ..)| *rel != CLAUDE_AGENTS_MD);
        }
        let parts: Vec<&str> = [copy.as_deref().filter(|_| loads_copy), Some(rest.as_str())]
            .into_iter()
            .flatten()
            .filter(|t| !t.is_empty())
            .collect();
        parts.join("\n\n")
    } else {
        files
            .first()
            .map(|(_, _, text)| text.clone())
            .unwrap_or_default()
    };
    if text.trim().is_empty() {
        return;
    }
    if text_has_secret(&text) {
        let path = files.first().map(|(_, p, _)| p.clone()).unwrap_or_default();
        scan.diagnostics.push(literal_dropped(
            format!(
                "the instructions of {} contain what looks like a credential; they were not \
                 imported. Remove it from {} (store it with `muster secret add`) and run the \
                 import again",
                layout.id,
                path.display()
            ),
            path.display().to_string(),
        ));
        return;
    }
    scan.instructions.push(FoundInstructions {
        agent: layout.id,
        text: format!("{}\n", text.trim_end()),
        files: files
            .into_iter()
            .map(|(_, path, text)| (path, text))
            .collect(),
    });
}

// ---------------------------------------------------------------------------
// MCP servers
// ---------------------------------------------------------------------------

fn read_mcp(agent: &'static str, path: &Path, format: McpFormat, scan: &mut Scan) {
    let Some(value) = read_structured(path, scan) else {
        return;
    };
    let key = match format {
        McpFormat::McpServers => "mcpServers",
        McpFormat::Codex => "mcp_servers",
        McpFormat::OpenCode => "mcp",
    };
    let Some(servers) = value.get(key).and_then(Value::as_object) else {
        return;
    };
    for (name, entry) in servers {
        if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
            scan.info(
                "import_skipped",
                format!("MCP server `{name}` of {agent} is disabled; not imported"),
                path,
            );
            continue;
        }
        let server = match format {
            McpFormat::McpServers => McpServer {
                command: string(entry, "command"),
                args: strings(entry.get("args")),
                env: string_map(entry.get("env")),
                url: string(entry, "url").or_else(|| string(entry, "serverUrl")),
                headers: string_map(entry.get("headers")),
                runtime_secrets: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            },
            McpFormat::Codex => {
                if entry.get("bearer_token_env_var").is_some() {
                    scan.warn(
                        "import_untranslated",
                        format!(
                            "Codex MCP server `{name}` sends its token from \
                             `bearer_token_env_var`, which Muster cannot express; it was not \
                             imported and stays as it is in {}",
                            path.display()
                        ),
                        path,
                    );
                    scan.mcp_kept_native.push((agent, name.clone()));
                    continue;
                }
                let mut headers = string_map(entry.get("http_headers"));
                // `env_http_headers` names the variable holding each value.
                for (header, var) in string_map(entry.get("env_http_headers")) {
                    headers.insert(header, format!("${{{var}}}"));
                }
                McpServer {
                    command: string(entry, "command"),
                    args: strings(entry.get("args")),
                    env: string_map(entry.get("env")),
                    url: string(entry, "url"),
                    headers,
                    runtime_secrets: None,
                    startup_timeout_sec: entry.get("startup_timeout_sec").and_then(Value::as_u64),
                    tool_timeout_sec: entry.get("tool_timeout_sec").and_then(Value::as_u64),
                }
            }
            McpFormat::OpenCode => {
                let mut argv = strings(entry.get("command")).into_iter();
                McpServer {
                    command: argv.next(),
                    args: argv.collect(),
                    env: string_map(entry.get("environment")),
                    url: string(entry, "url"),
                    headers: string_map(entry.get("headers")),
                    runtime_secrets: None,
                    startup_timeout_sec: None,
                    tool_timeout_sec: entry
                        .get("timeout")
                        .and_then(Value::as_u64)
                        .filter(|milliseconds| milliseconds % 1_000 == 0)
                        .map(|milliseconds| milliseconds / 1_000),
                }
            }
        };
        if let Err(why) = server.transport() {
            scan.warn(
                "import_skipped",
                format!("MCP server `{name}` of {agent} {why}; not imported"),
                path,
            );
            continue;
        }
        match scrub_server(
            agent,
            name,
            server,
            &mut scan.mcp_literals,
            &mut scan.diagnostics,
        ) {
            Some(server) => scan.mcp.push(FoundMcp {
                agent,
                name: name.clone(),
                server,
            }),
            None => scan.mcp_kept_native.push((agent, name.clone())),
        }
    }
}

/// Secret-free copy of `server`, or `None` (with a warning) when a literal
/// secret sits where it cannot be replaced by a reference. A literal credential
/// that is a whole `env` or header value becomes a `native://imported/...`
/// reference, and its value goes to `literals` for the vault.
fn scrub_server(
    agent: &'static str,
    name: &str,
    mut server: McpServer,
    literals: &mut Vec<FoundLiteral>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<McpServer> {
    // A credential built around a variable (`Bearer $TOKEN`) cannot become a
    // reference, and dropping it would break the server's authentication on
    // the next apply: leave the server where it is. Other values keep their
    // text as written.
    let embedded = server
        .env
        .iter()
        .map(|kv| ("env", kv))
        .chain(server.headers.iter().map(|kv| ("headers", kv)))
        .find(|(_, (key, value))| {
            secret_key(key) && !is_placeholder(value) && mentions_variable(value)
        });
    if let Some((field, (key, _))) = embedded {
        diagnostics.push(
            Diagnostic::new(
                Severity::Warning,
                "import_untranslated",
                format!(
                    "MCP server `{name}` {field} `{key}` builds its value around a variable; \
                     Muster references must be the whole value, so the server was not \
                     imported and stays in the agent's own file"
                ),
            )
            .with_path(format!("mcp.{name}.{field}.{key}")),
        );
        return None;
    }
    // `${VAR}` and `$VAR` become `env://VAR`; literal credentials are
    // handled below.
    for value in server.env.values_mut().chain(server.headers.values_mut()) {
        if let Some(var) = env_var(value).map(str::to_owned) {
            *value = format!("env://{var}");
        }
    }
    for (field, values) in [("env", &mut server.env), ("headers", &mut server.headers)] {
        for (key, value) in values.iter_mut() {
            let secret_key = !is_placeholder(value) && (secret_key(key) || looks_secret(key));
            if (!secret_key && !looks_like_token(value)) || crate::secrets::is_reference(value) {
                continue;
            }
            let reference = literal_reference(agent, name, key, value, literals);
            if !literals.iter().any(|l| l.reference == reference) {
                literals.push(FoundLiteral {
                    agent,
                    server: name.to_string(),
                    reference: reference.clone(),
                    value: crate::secrets::SecretValue::new(value.clone()),
                });
                diagnostics.push(
                    Diagnostic::new(
                        Severity::Info,
                        "literal_secret_imported",
                        format!(
                            "MCP server `{name}` {field} `{key}` held a credential; it is \
                             stored encrypted in the vault as {reference}, readable only by the \
                             agents whose own config held it"
                        ),
                    )
                    .with_path(format!("mcp.{name}.{field}.{key}")),
                );
            }
            secrecy::zeroize::Zeroize::zeroize(value);
            *value = reference;
        }
    }
    let leaks = secret_in_args(&server.args)
        || server.command.as_deref().is_some_and(looks_like_token)
        || server.url.as_deref().is_some_and(url_has_secret);
    if leaks {
        diagnostics.push(literal_dropped(
            format!(
                "MCP server `{name}` passes a literal secret in its command line or URL; the \
                 server was not imported. Move the secret into an environment variable or \
                 header, store it with `muster secret add`, then add the server with \
                 `muster mcp-server add`"
            ),
            format!("mcp.{name}"),
        ));
        return None;
    }
    Some(server)
}

/// `native://imported/<server>-<key>`, or with `-<agent>` appended when
/// another agent's same-named server holds a different value.
fn literal_reference(
    agent: &str,
    server: &str,
    key: &str,
    value: &str,
    literals: &[FoundLiteral],
) -> String {
    let clean = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_start_matches('.')
            .to_string()
    };
    let base = format!("native://imported/{}-{}", clean(server), clean(key));
    match literals.iter().find(|l| l.reference == base) {
        Some(found) if found.value.expose() != value => format!("{base}-{agent}"),
        _ => base,
    }
}

fn literal_dropped(message: String, path: String) -> Diagnostic {
    Diagnostic::new(Severity::Warning, "literal_secret_dropped", message).with_path(path)
}

/// `--token=abc`, `--api-key abc` or a bare token among the arguments.
fn secret_in_args(args: &[String]) -> bool {
    args.iter().enumerate().any(|(i, arg)| {
        if looks_like_token(arg) {
            return true;
        }
        let Some(flag) = arg.strip_prefix('-').map(|f| f.trim_start_matches('-')) else {
            return false;
        };
        let (flag, inline) = match flag.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (flag, None),
        };
        let value = inline.or_else(|| args.get(i + 1).map(String::as_str));
        // `curl -u user:password`, `--user=user:password`.
        if matches!(flag, "u" | "user" | "proxy-user")
            && value.is_some_and(|v| v.contains(':') && !is_placeholder(v))
        {
            return true;
        }
        if !looks_secret(&flag.replace('-', "_")) {
            return false;
        }
        value.is_some_and(|v| !v.is_empty() && !v.starts_with('-') && !is_placeholder(v))
    })
}

/// Credentials in the URL itself: `user:pass@host` or a secret query key.
fn url_has_secret(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return true;
    }
    rest.split_once('?').is_some_and(|(_, query)| {
        query.split('&').any(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (looks_secret(key) && !value.is_empty() && !is_placeholder(value))
                || looks_like_token(value)
        })
    })
}

/// Header and variable names that carry credentials, `X-Api-Key` and
/// `Cookie` included.
fn secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase().replace('-', "_");
    looks_secret(&upper) || upper.contains("COOKIE") || upper.contains("SESSION")
}

/// `$VAR` or `${VAR}` somewhere inside a longer value.
fn mentions_variable(value: &str) -> bool {
    value.match_indices('$').any(|(i, _)| {
        let rest = value[i + 1..].strip_prefix('{').unwrap_or(&value[i + 1..]);
        rest.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    })
}

/// Free text (instructions, prompts, skill files, shell commands) holding a
/// literal credential: a known token shape, a URL with credentials, or a
/// secret flag with its value.
pub(crate) fn text_has_secret(text: &str) -> bool {
    // Words split at whitespace, quotes and list punctuation, so
    // `-u'user:pw'` and `sk-...,then` are seen as their parts too.
    let words: Vec<String> = text
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
                )
        })
        .map(|w| w.trim_end_matches(['.', '!', '?', ':']))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    let joined_user = text.split_whitespace().any(|w| {
        let flag = w.trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
        flag.strip_prefix("-u")
            .filter(|rest| !rest.is_empty() && !rest.starts_with('-'))
            .map(|rest| rest.trim_matches(|c: char| matches!(c, '"' | '\'' | '=')))
            .is_some_and(|v| v.contains(':') && !is_placeholder(v))
    });
    joined_user
        || words
            .iter()
            .any(|w| looks_like_token(w) || url_has_secret(w))
        || secret_in_args(&words)
}

/// Structured text (`api_key: abc`, `"token": "abc"`, `PASSWORD=abc`) with a
/// literal value under a credential-looking key. For data files, not prose.
pub(crate) fn data_has_secret(text: &str) -> bool {
    text_has_secret(text)
        || text.lines().any(|line| {
            let Some(at) = line.find([':', '=']) else {
                return false;
            };
            let key = line[..at]
                .trim()
                .trim_start_matches(['-', ' '])
                .trim_matches(|c: char| matches!(c, '"' | '\'' | ' '));
            let value = line[at + 1..]
                .trim()
                .trim_end_matches(',')
                .trim_matches(|c: char| matches!(c, '"' | '\''));
            !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                && secret_key(key.rsplit('.').next().unwrap_or(key))
                && value.len() >= 4
                && !value.contains(char::is_whitespace)
                && !is_placeholder(value)
                && !matches!(value, "null" | "true" | "false" | "~" | "\"\"")
        })
}

fn is_placeholder(value: &str) -> bool {
    secrets::is_reference(value) || env_var(value).is_some()
}

/// Well-known API token shapes, whatever key they sit under.
pub(crate) fn looks_like_token(value: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_live_",
        "sk_test_",
        "rk_live_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xapp-",
        "AKIA",
        "AIza",
        "hf_",
        "npm_",
        "pplx-",
        "gsk_",
    ];
    let value = value.trim();
    let value = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .unwrap_or(value);
    value.split([' ', '=', ':', '"', '\'']).any(|word| {
        word.len() >= 12
            && PREFIXES.iter().any(|p| word.starts_with(p))
            && word
                .chars()
                .skip(4)
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    })
}

fn string(entry: &Value, key: &str) -> Option<String> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// models, permissions, hooks, packages
// ---------------------------------------------------------------------------

fn read_settings(agent: &'static str, path: &Path, scan: &mut Scan) {
    let Some(value) = read_structured(path, scan) else {
        return;
    };
    match agent {
        "pi" => {
            let provider = string(&value, "defaultProvider");
            match (provider, string(&value, "defaultModel")) {
                (Some(provider), Some(model)) => {
                    scan.models
                        .insert(agent.into(), format!("{provider}/{model}"));
                }
                (None, Some(model)) if !model.contains('/') => {
                    scan.models.insert(agent.into(), model);
                }
                (None, Some(_)) => scan.info(
                    "import_untranslated",
                    "Pi `defaultModel` names a provider path without `defaultProvider`; \
                     the model was not imported"
                        .into(),
                    path,
                ),
                _ => {}
            }
            if let Some(entries) = value.get("packages").and_then(Value::as_array) {
                // Muster owns the whole list once declared, so one entry it
                // cannot carry over would be lost on apply: then the list
                // stays Pi's own. Local paths resolve against the config repo
                // in Muster but against ~/.pi/agent in Pi.
                let packages: Option<Vec<String>> = entries
                    .iter()
                    .map(|entry| {
                        entry
                            .as_str()
                            .filter(|s| {
                                // Anything else is a local path to Pi.
                                ["npm:", "git:", "git@", "https://", "http://", "ssh://"]
                                    .iter()
                                    .any(|p| s.starts_with(p))
                                    && !text_has_secret(s)
                            })
                            .map(str::to_owned)
                    })
                    .collect();
                match packages {
                    Some(packages) if !packages.is_empty() => {
                        scan.packages.insert(agent.into(), packages);
                    }
                    Some(_) => {}
                    None => scan.warn(
                        "import_untranslated",
                        "Pi packages include a local path, a filtered entry or a credential; \
                         the list was not imported and stays in Pi's own settings"
                            .into(),
                        path,
                    ),
                }
            }
        }
        _ => {
            if let Some(model) = string(&value, "model") {
                scan.models.insert(agent.into(), model);
            }
        }
    }
    if agent == "claude" {
        read_claude_permissions(&value, path, scan);
        read_claude_hooks(&value, path, scan);
    }
}

fn read_claude_permissions(value: &Value, path: &Path, scan: &mut Scan) {
    let Some(native) = value.get("permissions").and_then(Value::as_object) else {
        return;
    };
    let mut leaked = false;
    let mut list = |key: &str| -> Vec<String> {
        let rules = strings(native.get(key));
        let before = rules.len();
        let rules: Vec<String> = rules.into_iter().filter(|r| !text_has_secret(r)).collect();
        leaked |= rules.len() != before;
        rules
    };
    let permissions = Permissions {
        allow: list("allow"),
        ask: list("ask"),
        deny: list("deny"),
    };
    if leaked {
        scan.diagnostics.push(literal_dropped(
            "a Claude Code permission rule embeds what looks like a token; that rule was \
             not imported"
                .into(),
            path.display().to_string(),
        ));
    }
    if permissions != Permissions::default() {
        scan.permissions = Some(permissions);
    }
}

fn read_claude_hooks(value: &Value, path: &Path, scan: &mut Scan) {
    let Some(events) = value.get("hooks").and_then(Value::as_object) else {
        return;
    };
    for (event, entries) in events {
        let one = |v: Option<&Value>| -> Option<Value> {
            match v.and_then(Value::as_array).map(Vec::as_slice) {
                Some([only]) => Some(only.clone()),
                _ => None,
            }
        };
        let hook = one(Some(entries)).and_then(|entry| {
            let command = one(entry.get("hooks"))?;
            if command.get("type").and_then(Value::as_str) != Some("command") {
                return None;
            }
            Some(Hook {
                command: string(&command, "command")?,
                matcher: string(&entry, "matcher"),
            })
        });
        let Some(hook) = hook else {
            scan.warn(
                "import_untranslated",
                format!(
                    "Claude Code hook `{event}` has several entries or a non-command hook; \
                     Muster keeps one command per event, so it was not imported"
                ),
                path,
            );
            continue;
        };
        if text_has_secret(&hook.command) {
            scan.diagnostics.push(literal_dropped(
                format!(
                    "Claude Code hook `{event}` embeds what looks like a token; it was not \
                     imported"
                ),
                path.display().to_string(),
            ));
            continue;
        }
        scan.hooks.insert(snake_case(event), hook);
    }
}

/// `PreToolUse` -> `pre_tool_use` (the inverse of the adapters' PascalCase).
fn snake_case(pascal: &str) -> String {
    let mut out = String::new();
    for (i, c) in pascal.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// subagents
// ---------------------------------------------------------------------------

fn read_subagents(agent: &'static str, dir: &Path, format: SubagentFormat, scan: &mut Scan) {
    let Ok(entries) = crate::platform::fs::read_dir(dir) else {
        return;
    };
    let extension = match format {
        SubagentFormat::CodexToml => "toml",
        _ => "md",
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| crate::platform::is_file(&p) && p.extension().is_some_and(|e| e == extension))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    paths.sort();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let Some(source) = read_text(&path, scan) else {
            continue;
        };
        let translated = match format {
            SubagentFormat::Canonical => Ok((stem.clone(), source)),
            SubagentFormat::CodexToml => from_codex(&stem, &source),
            SubagentFormat::OpenCode => from_opencode(&stem, &source, &path, scan),
        };
        let checked = translated.and_then(|(name, text)| {
            crate::engine::parse_subagent(&name, &text).map(|_| (name, text))
        });
        let checked = checked.and_then(|(name, text)| {
            if text_has_secret(&text) {
                Err("it contains what looks like a credential; remove it and import again".into())
            } else {
                Ok((name, text))
            }
        });
        match checked {
            Ok((name, text)) => scan.subagents.push(FoundSubagent {
                agent,
                name,
                text,
                path,
            }),
            Err(why) if why.is_empty() => {}
            Err(why) => scan.warn(
                "subagent_import_skipped",
                format!("{agent} subagent `{stem}` was not imported: {why}"),
                &path,
            ),
        }
    }
}

fn from_codex(stem: &str, source: &str) -> Result<(String, String), String> {
    let table: toml::Table = source
        .parse()
        .map_err(|_| "not a valid Codex agent file".to_string())?;
    let text = |key: &str| {
        table
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let name = text("name").unwrap_or_else(|| stem.to_owned());
    let description = text("description").ok_or("it has no `description`")?;
    let body = text("developer_instructions").unwrap_or_default();
    Ok((
        name.clone(),
        canonical(&name, &description, text("model").as_deref(), &body)?,
    ))
}

/// OpenCode agents are named by file; `mode: primary` agents are not
/// subagents and are left alone.
fn from_opencode(
    stem: &str,
    source: &str,
    path: &Path,
    scan: &mut Scan,
) -> Result<(String, String), String> {
    let (frontmatter, body) = match crate::engine::parse_frontmatter(source) {
        ParsedFrontmatter::Ok(frontmatter, body) => (frontmatter, body),
        ParsedFrontmatter::Missing => return Err("no YAML frontmatter".into()),
        ParsedFrontmatter::Invalid(why) => return Err(format!("invalid YAML frontmatter: {why}")),
    };
    let text = |key: &str| {
        frontmatter
            .get(&Yaml::String(key.into()))
            .and_then(Yaml::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    if text("mode").as_deref() == Some("primary") {
        scan.info(
            "import_skipped",
            format!("OpenCode agent `{stem}` is a primary agent, not a subagent; not imported"),
            path,
        );
        return Err(String::new());
    }
    let dropped: Vec<String> = frontmatter
        .keys()
        .filter_map(|k| k.as_str())
        .filter(|k| !matches!(*k, "description" | "mode" | "model" | "name"))
        .map(|k| format!("`{k}`"))
        .collect();
    if !dropped.is_empty() {
        scan.info(
            "import_untranslated",
            format!(
                "OpenCode agent `{stem}`: {} have no canonical equivalent and were not imported",
                dropped.join(", ")
            ),
            path,
        );
    }
    let description = text("description").ok_or("it has no `description`")?;
    Ok((
        stem.to_owned(),
        canonical(stem, &description, text("model").as_deref(), &body)?,
    ))
}

/// A canonical subagent file: YAML frontmatter plus the Markdown body.
fn canonical(
    name: &str,
    description: &str,
    model: Option<&str>,
    body: &str,
) -> Result<String, String> {
    let mut frontmatter = Hash::new();
    frontmatter.insert(Yaml::String("name".into()), Yaml::String(name.into()));
    frontmatter.insert(
        Yaml::String("description".into()),
        Yaml::String(description.into()),
    );
    if let Some(model) = model {
        frontmatter.insert(Yaml::String("model".into()), Yaml::String(model.into()));
    }
    let mut rendered = String::new();
    {
        let mut emitter = YamlEmitter::new(&mut rendered);
        emitter.multiline_strings(true);
        emitter
            .dump(&Yaml::Hash(frontmatter))
            .map_err(|e| format!("cannot write its frontmatter: {e}"))?;
    }
    let yaml = rendered.strip_prefix("---\n").unwrap_or(&rendered);
    Ok(format!("---\n{yaml}\n---\n\n{}\n", body.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_recognised_wherever_they_sit() {
        assert!(looks_like_token("sk-live-test-123456"));
        assert!(looks_like_token("Bearer ghp_abcdefghijklmnop"));
        assert!(!looks_like_token("env://GITHUB_TOKEN"));
        assert!(!looks_like_token("debug"));
        assert!(secret_in_args(&["--api-key".into(), "abc123".into()]));
        assert!(secret_in_args(&["--token=abc123".into()]));
        assert!(!secret_in_args(&["--token".into(), "${TOKEN}".into()]));
        assert!(!secret_in_args(&["-y".into(), "@scope/server".into()]));
        assert!(url_has_secret("https://user:pw@example.com/mcp"));
        assert!(url_has_secret("https://example.com/mcp?api_key=abc"));
        assert!(!url_has_secret("https://example.com/mcp?region=eu"));
        assert!(!url_has_secret("npm:pi-tools@1.0.0"));
        assert!(text_has_secret("curl --user demo:pw https://x")); // gitleaks:allow (test fixture)
        assert!(text_has_secret("Use key sk-live-test-123456 here."));
        assert!(text_has_secret("Call with sk-live-test-123456."));
        assert!(text_has_secret("{\"key\": \"sk-live-test-123456\"}"));
        assert!(text_has_secret("curl -u'user:password' https://x"));
        assert!(text_has_secret("use sk-live-test-123456,then go"));
        assert!(data_has_secret("api_key: abcdef123"));
        assert!(!data_has_secret("api_key: ${API_KEY}"));
        assert!(!data_has_secret("description: Uses a token"));
        assert!(!text_has_secret("Always answer in Spanish."));
        assert!(secret_key("Cookie") && secret_key("X-Api-Key"));
        assert!(mentions_variable("Bearer $TOKEN") && mentions_variable("Bearer ${TOKEN}"));
        assert!(!mentions_variable("cost: $5"));
    }

    #[test]
    fn hook_events_return_to_snake_case() {
        assert_eq!(snake_case("PreToolUse"), "pre_tool_use");
        assert_eq!(snake_case("Stop"), "stop");
    }

    #[test]
    fn codex_agents_become_canonical_markdown() {
        let (name, text) = from_codex(
            "reviewer",
            "name = \"reviewer\"\ndescription = \"Reviews code: carefully\"\nmodel = \"gpt-5\"\n\
             developer_instructions = \"Review the diff.\"\n",
        )
        .unwrap();
        assert_eq!(name, "reviewer");
        let parsed = crate::engine::parse_subagent("reviewer", &text).unwrap();
        assert_eq!(parsed.description, "Reviews code: carefully");
        assert_eq!(parsed.model.as_deref(), Some("gpt-5"));
        assert_eq!(parsed.body.trim(), "Review the diff.");
    }
}
