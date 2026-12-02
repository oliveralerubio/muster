//! OpenAI Codex CLI adapter (`codex`).
//!
//! Managed files:
//! - `~/.codex/config.toml`: `model`, `[mcp_servers.<name>]`. Uses `toml_edit`
//!   to preserve formatting, comments and unmanaged sections.
//! - `~/.codex/AGENTS.md`: canonical instructions.
//! - `~/.codex/hooks.json` (project `.codex/hooks.json`): `hooks.<Event>`,
//!   the same shape as Claude Code. Events Codex lacks are skipped with a
//!   warning. Codex runs a non-managed hook only once its definition is
//!   trusted; after applying, Muster records that trust through
//!   `codex app-server` (see `codex_trust`).
//! - `~/.agents/skills/<skill>/...` (project `.agents/skills/`, shared with
//!   Antigravity): Agent Skills declared in `[agents.skills]`.
//! - `~/.codex/agents/<name>.toml` (project `.codex/agents/`): custom
//!   subagents declared in `[agents.subagents]`, translated to Codex's TOML
//!   custom-agent files. Fields with no equivalent (`tools` — Codex custom
//!   agents cannot restrict tools — and any non-canonical frontmatter key)
//!   are skipped with a warning.

use serde_json::{Map, Value as JsonValue};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

use super::{
    json_object, json_text, markdown_block, push_skills, render_native_hooks, render_stdio,
    resolve_mcp_map, transport, untranslated_field, Adapter, Base, Capability, Current, Desired,
    FileFormat, ManagedFile, RenderPlan, RenderedFile, Scope, Transport,
};
use crate::errors::MusterError;

/// Cross-agent skills directory, the same in `$HOME` and in a project.
const SKILLS_DIR: &str = ".agents/skills";
/// Custom subagents directory, the same in `$HOME` and in a project.
const AGENTS_DIR: &str = ".codex/agents";

const CONFIG: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".codex/config.toml",
    project: Some(".codex/config.toml"),
    scope: Scope::User,
    format: FileFormat::Toml,
    purpose: "Codex CLI configuration and MCP servers",
};

pub(crate) const HOOKS: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".codex/hooks.json",
    project: Some(".codex/hooks.json"),
    scope: Scope::User,
    format: FileFormat::Json,
    purpose: "Codex lifecycle hooks",
};

/// Hook events Codex runs (`hooks.json` keys).
pub(crate) const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "SubagentStart",
    "SubagentStop",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PreCompact",
    "PostCompact",
    "UserPromptSubmit",
    "Stop",
    "PreModelRequest",
    "PostModelRequest",
    "Interrupt",
];

const INSTRUCTIONS: ManagedFile = ManagedFile {
    base: Base::Home,
    path: ".codex/AGENTS.md",
    project: Some("AGENTS.md"),
    scope: Scope::User,
    format: FileFormat::Markdown,
    purpose: "User instructions",
};

pub static ADAPTER: Adapter = Adapter {
    id: "codex",
    name: "Codex",
    binary: "codex",
    experimental: false,
    platforms: &["linux", "macos", "windows"],
    min_version: "0.100.0",
    capabilities: &[
        Capability::Instructions,
        Capability::McpStdio,
        Capability::McpRemote,
        Capability::Models,
        Capability::AiProviders,
        Capability::Hooks,
        Capability::Skills,
        Capability::Subagents,
        Capability::McpStartupTimeout,
        Capability::McpToolTimeout,
    ],
    files: &[CONFIG, HOOKS, INSTRUCTIONS],
    provider_kinds: &[
        super::config::AiProviderKind::Openai,
        super::config::AiProviderKind::OpenaiCompatible,
        super::config::AiProviderKind::Ollama,
    ],
    runtime_key_helper: false,
    login_kind: Some(super::config::AiProviderKind::Openai),
    provider_diagnostics: |_, _| Vec::new(),
    sensitive_values: |_, _| Default::default(),
    context_roots: super::ContextRoots {
        base: Base::Home,
        skills: SKILLS_DIR,
        project_skills: SKILLS_DIR,
        subagents: Some(AGENTS_DIR),
        project_subagents: Some(AGENTS_DIR),
    },
    shared_project_instructions: true,
    render_project: None,
    render: Some(render),
};

fn render(desired: &Desired, current: &Current, plan: &mut RenderPlan) -> Result<(), MusterError> {
    render_config(desired, current.get(CONFIG.path), plan)?;
    render_hooks(desired, current.get(HOOKS.path), plan)?;
    render_instructions(desired, current.get(INSTRUCTIONS.path), plan);
    push_skills(desired, Base::Home, SKILLS_DIR, SKILLS_DIR, plan);
    for subagent in desired.subagents.values() {
        if !subagent.tools.is_empty() {
            untranslated_field(
                &ADAPTER,
                &subagent.name,
                "tools",
                "Codex custom agents cannot restrict tools",
                plan,
            );
        }
        for field in &subagent.extra_fields {
            untranslated_field(
                &ADAPTER,
                &subagent.name,
                field,
                "no equivalent in Codex custom-agent files",
                plan,
            );
        }
        let mut doc = DocumentMut::new();
        doc["name"] = toml_edit::value(subagent.name.clone());
        doc["description"] = toml_edit::value(subagent.description.clone());
        if let Some(model) = &subagent.model {
            doc["model"] = toml_edit::value(model.clone());
        }
        doc["developer_instructions"] = toml_edit::value(subagent.body.clone());
        plan.tree.push(super::RenderedTreeFile {
            base: Base::Home,
            path: format!("{AGENTS_DIR}/{}.toml", subagent.name),
            project: Some(format!("{AGENTS_DIR}/{}.toml", subagent.name)),
            contents: doc.to_string(),
        });
    }
    Ok(())
}

fn render_config(
    desired: &Desired,
    current: Option<&String>,
    plan: &mut RenderPlan,
) -> Result<(), MusterError> {
    let mut doc: DocumentMut = match current {
        Some(text) if !text.trim().is_empty() => {
            text.parse().map_err(|e| MusterError::InvalidConfig {
                message: format!(
                    "cannot merge into existing .codex/config.toml: {e}; file left untouched"
                ),
                path: Some(CONFIG.path.into()),
            })?
        }
        _ => DocumentMut::new(),
    };

    if let Some(provider) = super::selected_ai_provider(desired, &ADAPTER, plan) {
        let id = provider.id;
        doc["model_provider"] = toml_edit::value(id);
        if let Some(model) = provider.default_model {
            doc["model"] = toml_edit::value(model);
        }
        if doc.get("model_providers").is_none() {
            doc["model_providers"] = Item::Table(Table::new());
        }
        let ai_providers = doc["model_providers"].as_table_like_mut().ok_or_else(|| {
            MusterError::InvalidConfig {
                message: "model_providers must be a table".into(),
                path: Some(CONFIG.path.into()),
            }
        })?;
        if ai_providers.get(id).is_none() {
            ai_providers.insert(id, Item::Table(Table::new()));
        }
        let entry = ai_providers
            .get_mut(id)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| MusterError::InvalidConfig {
                message: "provider must be a table".into(),
                path: Some(CONFIG.path.into()),
            })?;
        entry.insert("name", toml_edit::value(id));
        if let Some(url) = provider.base_url {
            entry.insert("base_url", toml_edit::value(url));
        }
        entry.insert("wire_api", toml_edit::value("chat"));
        if let Some(var) = provider.env_key {
            entry.insert("env_key", toml_edit::value(var));
        } else if let Some(key) = provider.key {
            entry.insert("experimental_bearer_token", toml_edit::value(key.expose()));
        }
    }

    if let Some(model) = desired.agents.models.get("codex") {
        doc["model"] = toml_edit::value(model.clone());
    }

    render_settings(desired, &mut doc)?;

    if !desired.mcp.is_empty() {
        if !doc.contains_key("mcp_servers") {
            let mut table = Table::new();
            table.set_implicit(true);
            doc.insert("mcp_servers", Item::Table(table));
        }

        let Some(mcp) = doc["mcp_servers"].as_table_mut() else {
            return Err(MusterError::InvalidConfig {
                message: "cannot merge into existing .codex/config.toml: `mcp_servers` is not a \
                          table; file left untouched"
                    .into(),
                path: Some(CONFIG.path.into()),
            });
        };
        {
            for (name, server) in desired.mcp {
                let mut table = Table::new();
                match transport(name, server)? {
                    Transport::Stdio { command } => {
                        let super::StdioCommand { command, args, env } =
                            render_stdio(name, server, command, desired, &ADAPTER, plan);
                        table.insert("command", toml_edit::value(command.to_string()));
                        if !args.is_empty() {
                            let mut arr = Array::new();
                            for arg in args.iter() {
                                arr.push(arg.clone());
                            }
                            table.insert("args", Item::Value(Value::Array(arr)));
                        }
                        if !env.is_empty() {
                            let mut inline = InlineTable::new();
                            for (k, v) in env {
                                inline.insert(k, v.into());
                            }
                            table.insert("env", Item::Value(Value::InlineTable(inline)));
                        }
                    }
                    Transport::Remote { url } => {
                        table.insert("url", toml_edit::value(url.to_string()));
                        let headers =
                            resolve_mcp_map(&server.headers, desired, &ADAPTER, name, plan);
                        if !headers.is_empty() {
                            let mut inline = InlineTable::new();
                            for (k, v) in headers {
                                inline.insert(k, v.into());
                            }
                            table.insert("http_headers", Item::Value(Value::InlineTable(inline)));
                        }
                    }
                }
                if let Some(timeout) = server.startup_timeout_sec {
                    table.insert(
                        "startup_timeout_sec",
                        toml_edit::value(timeout_value(timeout, name, "startup_timeout_sec")?),
                    );
                }
                if let Some(timeout) = server.tool_timeout_sec {
                    table.insert(
                        "tool_timeout_sec",
                        toml_edit::value(timeout_value(timeout, name, "tool_timeout_sec")?),
                    );
                }
                mcp.insert(name, Item::Table(table));
            }
        }
    }

    plan.files.push(RenderedFile {
        file: &CONFIG,
        contents: doc.to_string(),
    });
    Ok(())
}

fn timeout_value(timeout: u64, server: &str, field: &str) -> Result<i64, MusterError> {
    i64::try_from(timeout).map_err(|_| MusterError::InvalidConfig {
        message: format!("MCP server `{server}` {field} is too large for Codex"),
        path: Some(format!("mcp.{server}.{field}")),
    })
}

fn render_settings(desired: &Desired, doc: &mut DocumentMut) -> Result<(), MusterError> {
    let Some(extra) = desired.agents.settings.get("codex") else {
        return Ok(());
    };
    for (key, value) in extra {
        let item = json_to_toml_item(value)?;
        if key == "features" {
            let extra_features =
                item.as_table_like()
                    .ok_or_else(|| MusterError::InvalidConfig {
                        message: "agents.settings.codex.features must be a table".into(),
                        path: Some("agents.settings.codex.features".into()),
                    })?;
            if doc.get("features").is_none() {
                doc.insert(key, item);
                continue;
            }
            let features =
                doc[key]
                    .as_table_like_mut()
                    .ok_or_else(|| MusterError::InvalidConfig {
                        message: "cannot merge Codex features: existing `features` is not a table"
                            .into(),
                        path: Some(CONFIG.path.into()),
                    })?;
            for (feature, value) in extra_features.iter() {
                features.insert(feature, value.clone());
            }
        } else {
            doc.insert(key, item);
        }
    }
    Ok(())
}

fn json_to_toml_item(value: &JsonValue) -> Result<Item, MusterError> {
    json_to_toml_value(value).map(Item::Value)
}

fn json_to_toml_value(value: &JsonValue) -> Result<Value, MusterError> {
    match value {
        JsonValue::Null => Err(MusterError::InvalidConfig {
            message: "Codex settings cannot contain null values".into(),
            path: Some("agents.settings.codex".into()),
        }),
        JsonValue::Bool(value) => Ok(Value::from(*value)),
        JsonValue::Number(value) => value
            .as_i64()
            .map(Value::from)
            .or_else(|| value.as_f64().map(Value::from))
            .ok_or_else(|| MusterError::InvalidConfig {
                message: "Codex settings contain an unsupported number".into(),
                path: Some("agents.settings.codex".into()),
            }),
        JsonValue::String(value) => Ok(Value::from(value.clone())),
        JsonValue::Array(values) => {
            let mut array = Array::new();
            for value in values {
                array.push(json_to_toml_value(value)?);
            }
            Ok(Value::Array(array))
        }
        JsonValue::Object(values) => {
            let mut table = InlineTable::new();
            for (key, value) in values {
                table.insert(key, json_to_toml_value(value)?);
            }
            Ok(Value::InlineTable(table))
        }
    }
}

fn render_hooks(
    desired: &Desired,
    current: Option<&String>,
    plan: &mut RenderPlan,
) -> Result<(), MusterError> {
    if !desired
        .agents
        .hooks
        .keys()
        .any(|event| ADAPTER.installs_hook(event))
    {
        // Still warn about the skipped events, without touching the file.
        render_native_hooks(&mut Map::new(), desired, &ADAPTER, Some(HOOK_EVENTS), plan);
        return Ok(());
    }
    let mut object = json_object(current, HOOKS.path)?;
    render_native_hooks(&mut object, desired, &ADAPTER, Some(HOOK_EVENTS), plan);
    plan.files.push(RenderedFile {
        file: &HOOKS,
        contents: json_text(object),
    });
    Ok(())
}

fn render_instructions(desired: &Desired, current: Option<&String>, plan: &mut RenderPlan) {
    if let Some(text) = desired.instructions {
        plan.files.push(RenderedFile {
            file: &INSTRUCTIONS,
            contents: markdown_block(current, text),
        });
    }
}
