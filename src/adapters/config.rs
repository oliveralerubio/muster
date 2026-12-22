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
    /// Top-level `SKILL.md` frontmatter keys set or replaced at render time
    /// (`frontmatter = { description = "...", "disable-model-invocation" = false }`).
    /// Values are strings, booleans, numbers or arrays of those. `name` is not
    /// allowed: rename a subscribed skill with `rename` on its source instead.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub frontmatter: BTreeMap<String, serde_json::Value>,
}

impl SkillCustomization {
    pub fn is_empty(&self) -> bool {
        self.append.is_none() && self.frontmatter.is_empty()
    }
}

/// A frontmatter override key: a plain YAML key (ASCII letters, digits, `-`,
/// `_`, `.`), never `name`.
pub fn validate_frontmatter_key(key: &str) -> Result<(), String> {
    let plain = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !plain {
        return Err(format!(
            "frontmatter key `{key}` must use ASCII letters, digits, '-', '_' or '.'"
        ));
    }
    if key == "name" {
        return Err(
            "frontmatter key `name` cannot be overridden; rename a subscribed skill with \
             `rename` on its `[[agents.skills.remote]]` entry"
                .into(),
        );
    }
    Ok(())
}

/// A frontmatter override value: a string, boolean, number, or an array of those.
pub fn validate_frontmatter_value(key: &str, value: &serde_json::Value) -> Result<(), String> {
    use serde_json::Value;
    let scalar = |v: &Value| matches!(v, Value::String(_) | Value::Bool(_) | Value::Number(_));
    let ok = match value {
        Value::Array(items) => items.iter().all(scalar),
        other => scalar(other),
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "frontmatter `{key}` must be a string, boolean, number or an array of those"
        ))
    }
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
    /// Always upstream directory names, even when renamed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// Upstream names never vendored from a source without `include`, which
    /// otherwise picks up every new skill. `muster skill rm` adds to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Vendor upstream skills under another local name
    /// (`rename = { teach = "aprender" }`: upstream directory → local name).
    /// The local name is used in the skills folder, `skills.lock`, every
    /// `muster skill` command and the rendered `SKILL.md` frontmatter `name`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename: BTreeMap<String, String>,
}

impl SkillRemote {
    /// Whether the subscription covers every skill under `path`, including
    /// ones published later (no `include`, not a single-skill source).
    pub fn follows_all(&self) -> bool {
        self.include.is_empty()
            && crate::skills::upstream::single_skill_parent(self.path.as_deref()).is_none()
    }

    /// The local name of upstream skill `upstream`.
    pub fn local_name<'a>(&'a self, upstream: &'a str) -> &'a str {
        self.rename.get(upstream).map_or(upstream, String::as_str)
    }

    /// Check `rename`: valid skill names on both sides, a renamed skill listed
    /// in `include` (when `include` is set), and no two upstream skills sharing
    /// one local name.
    pub fn validate_rename(&self) -> Result<(), String> {
        let mut targets = std::collections::BTreeSet::new();
        for (from, to) in &self.rename {
            for n in [from, to] {
                if !crate::skills::lock::is_valid_name(n) {
                    return Err(format!(
                        "rename: invalid skill name `{n}`: use lowercase letters, digits and '-'"
                    ));
                }
            }
            if from == to {
                return Err(format!("rename: `{from}` is renamed to itself"));
            }
            if !self.include.is_empty() && !self.include.contains(from) {
                return Err(format!(
                    "rename: `{from}` is not in `include` (include lists upstream names)"
                ));
            }
            if !targets.insert(to) {
                return Err(format!("rename: two skills are renamed to `{to}`"));
            }
        }
        // A target may not shadow another upstream skill kept under its own name.
        for to in &targets {
            if !self.rename.contains_key(*to) && self.include.contains(to) {
                return Err(format!(
                    "rename: `{to}` is also an included upstream skill of this source"
                ));
            }
        }
        Ok(())
    }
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

#[cfg(test)]
mod skill_config_tests {
    use super::*;

    fn remote(include: &[&str], rename: &[(&str, &str)]) -> SkillRemote {
        SkillRemote {
            name: "up".into(),
            url: "u".into(),
            git_ref: None,
            path: None,
            include: include.iter().map(|s| s.to_string()).collect(),
            exclude: Vec::new(),
            rename: rename
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        }
    }

    #[test]
    fn rename_validation() {
        assert!(remote(&["teach"], &[("teach", "aprender")])
            .validate_rename()
            .is_ok());
        assert!(remote(&[], &[("teach", "aprender")])
            .validate_rename()
            .is_ok());
        assert_eq!(
            remote(&[], &[("teach", "aprender")]).local_name("teach"),
            "aprender"
        );
        assert_eq!(remote(&[], &[]).local_name("teach"), "teach");
        for bad in [
            remote(&["other"], &[("teach", "aprender")]),
            remote(&[], &[("teach", "Bad")]),
            remote(&[], &[("teach", "teach")]),
            remote(&[], &[("a", "x"), ("b", "x")]),
            remote(&["a", "b"], &[("a", "b")]),
        ] {
            assert!(bad.validate_rename().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn frontmatter_override_validation() {
        assert!(validate_frontmatter_key("disable-model-invocation").is_ok());
        assert!(validate_frontmatter_key("name").is_err());
        assert!(validate_frontmatter_key("a b").is_err());
        assert!(validate_frontmatter_key("").is_err());
        assert!(validate_frontmatter_value("k", &serde_json::json!(["a", 1, true])).is_ok());
        assert!(validate_frontmatter_value("k", &serde_json::json!({"a": 1})).is_err());
        assert!(validate_frontmatter_value("k", &serde_json::json!([["a"]])).is_err());
    }
}
