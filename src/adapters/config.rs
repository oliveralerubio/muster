//! Canonical agent configuration as declared in `muster.toml` (`[agents]`, `[mcp.*]`).
//! Adapters translate it into each agent's native files.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// `[agents]`: which adapters run and the configuration they share.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    /// Adapter ids to apply (`claude`, `codex`, `opencode`, `antigravity`, `pi`). Default: every stable adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<Vec<String>>,
    /// Adapter ids that skip shared instructions at user scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_instructions: Option<Vec<String>>,
    /// Per-item deployment overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toggles: Option<Toggles>,
    /// Shared instructions (AGENTS.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Instructions>,
    /// Model per adapter id (model identifiers are not portable between agents).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    /// Extension packages per adapter id (only Pi supports them). Entries are
    /// package sources (`npm:name@1.0.0`, `git:host/repo@ref`, URLs) or local
    /// paths; `./` and `../` paths resolve against the config repository.
    /// Muster owns the whole list when declared.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, Vec<String>>,
    /// Selected provider id per adapter.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(rename = "providers")]
    pub ai_providers: BTreeMap<String, String>,
    /// Extra native settings per adapter id (`[agents.settings.claude]`), written
    /// verbatim as top-level keys. Keys Muster manages itself are rejected.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// Tool permission rules (Claude Code syntax).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permissions>,
    /// Lifecycle hooks keyed by snake_case event (`pre_tool_use`, `stop`...).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hooks: BTreeMap<String, Hook>,
    /// Agent Skills installed from the config repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsConfig>,
    /// Custom subagents installed from the config repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<SubagentsConfig>,
}

/// Toggle entries in one configuration layer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Toggles {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enable: Vec<String>,
}

/// Claude `settings.json` keys Muster manages through dedicated config; generic
/// `[agents.settings.claude]` entries must not touch them.
pub const CLAUDE_RESERVED_SETTINGS: &[&str] =
    &["apiKeyHelper", "env", "model", "permissions", "hooks"];

/// Codex config keys rendered by dedicated Muster configuration.
pub const CODEX_RESERVED_SETTINGS: &[&str] =
    &["model", "model_provider", "model_providers", "mcp_servers"];

pub fn parse_toggle(item: &str) -> Result<(&str, &str, Option<&str>), String> {
    let (kind, rest) = item
        .split_once(':')
        .ok_or_else(|| format!("invalid toggle `{item}`: expected kind:name[@adapter]"))?;
    if !matches!(kind, "skill" | "mcp" | "subagent") {
        return Err(format!("unknown toggle kind `{kind}`"));
    }
    let (name, agent) = match rest.split_once('@') {
        Some((name, agent)) => (name, Some(agent)),
        None => (rest, None),
    };
    if !is_valid_item_name(name) {
        return Err(format!(
            "invalid toggle name `{name}` in `{item}`: names are lowercase letters \
             or digits first, then lowercase letters, digits, `.`, `_` or `-` \
             (no `/`, `\\`, `..` or leading punctuation)"
        ));
    }
    if let Some(agent) = agent {
        if crate::adapters::find(agent).is_none() {
            return Err(format!("unknown toggle adapter `{agent}`"));
        }
    }
    Ok((kind, name, agent))
}

/// A toggle item name is matched against file and directory names (skills,
/// subagents) and table keys (MCP servers), so it follows the identifier rule
/// of `is_valid_agent_name`/`machine::validate_name`: a lowercase letter or
/// digit first, then lowercase letters, digits, dots, underscores or hyphens.
/// `/`, `\\` and `..` are rejected so a name can never traverse a path.
pub(crate) fn is_valid_item_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        && !name.contains("..")
}

/// `[agents.skills]`: a directory of the config repository holding one
/// subdirectory per skill (`<source>/<skill>/SKILL.md` plus any extra files).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    /// Path of the skills directory, relative to the config repository.
    /// Empty when a layer only declares `customize` entries.
    #[serde(default)]
    pub source: String,
    /// Per-skill customizations stitched on top at render time
    /// (`[agents.skills.customize.<name>]`). Merged by skill name across layers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub customize: BTreeMap<String, SkillCustomization>,
    /// External git repositories whose skills are vendored into `source`
    /// (`muster skill add --url`). Provenance is pinned in `skills.lock`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote: Vec<SkillRemote>,
    /// Apply upstream updates of subscribed skills during `muster sync`,
    /// unattended. Locally modified skills are never overwritten.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_update: bool,
}

/// `[agents.skills.customize.<name>]`: an overlay applied on top of a skill
/// when it is rendered; the vendored files and their lock pin stay untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillCustomization {
    /// Markdown appended to `SKILL.md` after a divider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append: Option<String>,
}

/// `[[agents.skills.remote]]`: one subscribed upstream skills repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillRemote {
    /// Source id, recorded as the `origin` of its skills in `skills.lock`.
    pub name: String,
    /// Git source over HTTPS, SSH or a local file URL/path.
    pub url: String,
    /// Branch or tag to follow. Default: the remote's default branch.
    #[serde(
        default,
        rename = "ref",
        deserialize_with = "deserialize_git_ref",
        skip_serializing_if = "Option::is_none"
    )]
    pub git_ref: Option<String>,
    /// Subdirectory of the repository holding one directory per skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Only these skills are vendored. Empty: every skill under `path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
}

pub fn validate_git_ref(reference: &str) -> Result<(), String> {
    if reference.starts_with('-')
        || reference
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(
            "skill source ref must not start with '-' or contain whitespace or control characters"
                .into(),
        );
    }
    Ok(())
}

fn deserialize_git_ref<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let reference = Option::<String>::deserialize(deserializer)?;
    if let Some(reference) = &reference {
        validate_git_ref(reference).map_err(serde::de::Error::custom)?;
    }
    Ok(reference)
}

/// `[agents.subagents]`: a directory of the config repository holding one
/// Markdown file per subagent (`<source>/<name>.md`, YAML frontmatter with
/// `name` and `description`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubagentsConfig {
    /// Path of the subagents directory, relative to the config repository.
    pub source: String,
}

/// `[agents.instructions]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Instructions {
    /// Path of the canonical AGENTS.md, relative to the config repository.
    #[serde(default = "default_instructions_source")]
    pub source: String,
}

pub const DEFAULT_INSTRUCTIONS_SOURCE: &str = "AGENTS.md";

fn default_instructions_source() -> String {
    DEFAULT_INSTRUCTIONS_SOURCE.to_string()
}

/// `[agents.permissions]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

/// `[agents.hooks.<event>]`: one shell command run on that event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub command: String,
    /// Tool-name pattern for tool events (e.g. `Bash`, `Edit|Write`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
}

/// `[mcp.<name>]`: either a stdio server (`command`) or a remote one (`url`).
/// `env`/`headers` values may be secret references (`native://group/name`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Resolve stdio environment secrets when the server starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_secrets: Option<bool>,
    /// Seconds Codex may wait for the server process to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_sec: Option<u64>,
    /// Seconds an MCP tool call may run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// Transport of an MCP server after validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport<'a> {
    Stdio { command: &'a str },
    Remote { url: &'a str },
}

impl McpServer {
    pub(crate) fn uses_runtime_secrets(&self) -> bool {
        self.runtime_secrets == Some(true) && self.command.is_some() && self.url.is_none()
    }

    /// `Err` with a message when the server declares both or neither of `command`/`url`.
    pub fn transport(&self) -> Result<Transport<'_>, String> {
        match (&self.command, &self.url) {
            (Some(command), None) => Ok(Transport::Stdio { command }),
            (None, Some(url)) => Ok(Transport::Remote { url }),
            (Some(_), Some(_)) => Err("declares both `command` and `url`".into()),
            (None, None) => Err("needs either `command` (stdio) or `url` (remote)".into()),
        }
    }
}

/// A named AI endpoint. Credentials must remain secret references here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AiProvider {
    pub kind: AiProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Resolve Claude Code credentials at runtime instead of storing plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_helper: Option<bool>,
}

/// Field-wise profile override. Only a first declaration needs `kind`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AiProviderOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AiProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Resolve Claude Code credentials at runtime instead of storing plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_helper: Option<bool>,
}

impl From<AiProvider> for AiProviderOverride {
    fn from(provider: AiProvider) -> Self {
        Self {
            kind: Some(provider.kind),
            base_url: provider.base_url,
            default_model: provider.default_model,
            key: provider.key,
            api_key_helper: provider.api_key_helper,
        }
    }
}

impl AiProviderOverride {
    pub fn merge_into(&self, current: &mut AiProvider) {
        if let Some(kind) = self.kind {
            current.kind = kind;
        }
        if self.base_url.is_some() {
            current.base_url = self.base_url.clone();
        }
        if self.default_model.is_some() {
            current.default_model = self.default_model.clone();
        }
        if self.api_key_helper.is_some() {
            current.api_key_helper = self.api_key_helper;
        }
        if self.key.is_some() {
            current.key = self.key.clone();
        }
    }
    pub fn declared(&self) -> Option<AiProvider> {
        Some(AiProvider {
            kind: self.kind?,
            base_url: self.base_url.clone(),
            default_model: self.default_model.clone(),
            key: self.key.clone(),
            api_key_helper: self.api_key_helper,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AiProviderKind {
    Anthropic,
    Openai,
    OpenaiCompatible,
    Ollama,
    Google,
}
