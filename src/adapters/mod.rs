//! Agent adapters: translate the canonical agent configuration into each
//! agent's native files.
//!
//! Every adapter is a static [`Adapter`] declaring its managed files, scopes,
//! capabilities, platforms and minimum version, plus a PURE render step:
//! `(Desired, Current) -> RenderPlan`. Render never touches the disk; callers
//! (`muster agents apply`, the sync engine) read the current contents, call
//! [`Adapter::render`] and write the results. Render only rewrites the keys it
//! manages and keeps everything else in the file.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub(crate) mod codex_trust;
pub mod config;
pub mod copilot;
pub mod cursor;
pub mod definitions;
pub mod hermes;
pub mod opencode;
pub mod pi;
pub(crate) mod yaml;

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::errors::MusterError;
use crate::output::{Diagnostic, Severity};
use crate::secrets::{SecretAccess, SecretValue};
use config::{AgentsConfig, McpServer, Transport};

/// Where a managed path is rooted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Base {
    /// `$HOME`.
    Home,
    /// `$XDG_CONFIG_HOME`, else `$HOME/.config`.
    XdgConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Applies to every project of the user.
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFormat {
    Json,
    Toml,
    Yaml,
    Markdown,
    /// Whole file owned by Muster (managed dotfiles).
    Text,
}

/// A file an adapter manages (only some keys/blocks inside it).
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ManagedFile {
    pub base: Base,
    /// Path relative to `base`. Also the key of this file in [`Current`].
    pub path: &'static str,
    /// Path relative to a project root when the agent reads a project-scoped
    /// equivalent of this file; `None` = user scope only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<&'static str>,
    pub scope: Scope,
    pub format: FileFormat,
    pub purpose: &'static str,
}

impl ManagedFile {
    /// Where the installed agent keeps this file in user scope (relative to
    /// `base`): `path`, unless the adapter definitions moved it.
    pub fn native_path(&self) -> &'static str {
        definitions::native_path(self)
    }

    /// Where the installed agent reads the project-scoped equivalent.
    pub fn native_project(&self) -> Option<&'static str> {
        definitions::native_project(self)
    }
}

/// Canonical features an adapter may (or may not) translate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Instructions,
    McpStdio,
    McpRemote,
    Models,
    AiProviders,
    Permissions,
    Hooks,
    Skills,
    Subagents,
    Packages,
    McpStartupTimeout,
    McpToolTimeout,
}

impl Capability {
    fn label(self) -> &'static str {
        match self {
            Self::Instructions => "instructions",
            Self::McpStdio => "stdio MCP servers",
            Self::McpRemote => "remote MCP servers",
            Self::Models => "models",
            Self::AiProviders => "providers",
            Self::Permissions => "permissions",
            Self::Hooks => "hooks",
            Self::Skills => "skills",
            Self::Subagents => "subagents",
            Self::Packages => "packages",
            Self::McpStartupTimeout => "MCP startup timeouts",
            Self::McpToolTimeout => "MCP tool timeouts",
        }
    }
}

/// Desired canonical state handed to every adapter. Secret references in MCP
/// `env`/`headers` stay references in `mcp`; their values, already resolved by
/// the caller through the provider layer, come in `secrets` (render never
/// calls a provider).
#[derive(Debug, Clone, Copy)]
pub struct Desired<'a> {
    /// Absolute config repository path used by runtime secret helpers.
    pub config_dir: &'a std::path::Path,
    pub agents: &'a AgentsConfig,
    pub ai_providers: &'a BTreeMap<String, config::AiProvider>,
    pub mcp: &'a BTreeMap<String, McpServer>,
    /// Contents of the canonical AGENTS.md, when declared and present.
    pub instructions: Option<&'a str>,
    /// Resolved secrets injected into MCP env and headers; render stays pure.
    pub secrets: &'a BTreeMap<String, SecretValue>,
    /// Which agents may receive which of those secrets (deny by default).
    pub access: &'a SecretAccess,
    /// Agent Skills read from `[agents.skills]`: skill name -> file path
    /// relative to the skill directory (`SKILL.md`, `refs/x.md`) -> contents.
    pub skills: &'a Skills,
    /// Custom subagents read from `[agents.subagents]`: file stem -> subagent.
    pub subagents: &'a Subagents,
}

/// Skill name -> relative file path -> contents.
pub type Skills = BTreeMap<String, BTreeMap<String, String>>;

/// One canonical subagent: `<source>/<name>.md`, YAML frontmatter with
/// `name`/`description` (required) and `tools`/`model` (optional), Markdown
/// body as the system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subagent {
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    pub model: Option<String>,
    /// Frontmatter keys beyond the canonical `name`/`description`/`tools`/
    /// `model`; adapters that rewrite the file (Codex, OpenCode) cannot
    /// carry them over and warn `subagent_field_untranslated` (the adapters
    /// that install the file byte-exact preserve them silently).
    pub extra_fields: Vec<String>,
    /// Markdown after the frontmatter (the system prompt).
    pub body: String,
    /// The whole source file, installed byte-exact by adapters whose native
    /// format matches the canonical one.
    pub source: String,
}

/// Subagent name (file stem) -> subagent.
pub type Subagents = BTreeMap<String, Subagent>;

impl Desired<'_> {
    /// Features this configuration uses (drives "not supported" diagnostics).
    fn features(&self) -> Vec<Capability> {
        let mut used = Vec::new();
        if self.instructions.is_some() {
            used.push(Capability::Instructions);
        }
        let transports: Vec<_> = self
            .mcp
            .values()
            .filter_map(|s| s.transport().ok())
            .collect();
        if transports
            .iter()
            .any(|t| matches!(t, Transport::Stdio { .. }))
        {
            used.push(Capability::McpStdio);
        }
        if transports
            .iter()
            .any(|t| matches!(t, Transport::Remote { .. }))
        {
            used.push(Capability::McpRemote);
        }
        if !self.agents.ai_providers.is_empty() {
            used.push(Capability::AiProviders);
        }
        if !self.agents.models.is_empty() {
            used.push(Capability::Models);
        }
        if self.agents.permissions.is_some() {
            used.push(Capability::Permissions);
        }
        if !self.agents.hooks.is_empty() {
            used.push(Capability::Hooks);
        }
        if !self.skills.is_empty() {
            used.push(Capability::Skills);
        }
        if !self.subagents.is_empty() {
            used.push(Capability::Subagents);
        }
        if !self.agents.packages.is_empty() {
            used.push(Capability::Packages);
        }
        if self
            .mcp
            .values()
            .any(|server| server.startup_timeout_sec.is_some())
        {
            used.push(Capability::McpStartupTimeout);
        }
        if self
            .mcp
            .values()
            .any(|server| server.tool_timeout_sec.is_some())
        {
            used.push(Capability::McpToolTimeout);
        }
        used
    }
}

/// Current contents of an adapter's managed files, keyed by `ManagedFile::path`.
/// A missing key means the file does not exist.
pub type Current = BTreeMap<&'static str, String>;

/// New full contents for one managed file. Contents may hold resolved secrets,
/// so `Debug` shows only their length.
#[derive(Clone, PartialEq, Eq)]
pub struct RenderedFile {
    pub file: &'static ManagedFile,
    pub contents: String,
}

impl std::fmt::Debug for RenderedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedFile")
            .field("file", &self.file.path)
            .field("contents", &format_args!("<{} bytes>", self.contents.len()))
            .finish()
    }
}

/// A whole file Muster owns at a path computed at render time (one file of
/// an installed skill), outside the adapter's static [`ManagedFile`] list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedTreeFile {
    pub base: Base,
    /// Path relative to `base`.
    pub path: String,
    /// Path relative to a project root; `None` = user scope only.
    pub project: Option<String>,
    pub contents: String,
}

#[derive(Debug, Default)]
pub struct RenderPlan {
    pub files: Vec<RenderedFile>,
    /// Whole files at render-time paths (always [`FileFormat::Text`]).
    pub tree: Vec<RenderedTreeFile>,
    /// Keys Muster owns in each file (by logical path), when a native
    /// layout moved them; otherwise callers derive them from the contents.
    pub owned: BTreeMap<&'static str, Vec<Vec<String>>>,
    pub diagnostics: Vec<Diagnostic>,
}

type ProjectRenderFn = fn(&Desired, &Current, Option<&str>, &mut RenderPlan);

type RenderFn = fn(&Desired, &Current, &mut RenderPlan) -> Result<(), MusterError>;

/// Native directories searched for installed context, in each target scope.
#[derive(Clone, Copy)]
pub struct ContextRoots {
    pub base: Base,
    pub skills: &'static str,
    pub project_skills: &'static str,
    pub subagents: Option<&'static str>,
    pub project_subagents: Option<&'static str>,
}

/// One agent adapter. `render: None` means listed but not implemented.
#[derive(Clone, Copy, Serialize)]
pub struct Adapter {
    pub id: &'static str,
    pub name: &'static str,
    /// Executable name on `PATH` (detection, doctor, installer default).
    pub binary: &'static str,
    pub experimental: bool,
    pub platforms: &'static [&'static str],
    pub capabilities: &'static [Capability],
    pub files: &'static [ManagedFile],
    /// Logical context directories; see [`Adapter::context_roots`].
    #[serde(skip)]
    context: ContextRoots,
    /// Whether project instructions share their destination with other agents.
    #[serde(skip)]
    pub shared_project_instructions: bool,
    #[serde(skip)]
    render_project: Option<ProjectRenderFn>,
    #[serde(skip)]
    pub provider_kinds: &'static [config::AiProviderKind],
    #[serde(skip)]
    pub runtime_key_helper: bool,
    #[serde(skip)]
    pub login_kind: Option<config::AiProviderKind>,
    #[serde(skip)]
    pub provider_diagnostics: fn(&str, &config::AiProvider) -> Vec<Diagnostic>,
    #[serde(skip)]
    sensitive_values: fn(&std::path::Path, &str) -> BTreeMap<String, SecretValue>,
    #[serde(skip)]
    render: Option<RenderFn>,
}

#[cfg(test)]
thread_local! {
    /// Bytes of current files handed to the renderers on this thread.
    pub(crate) static RENDERED_AGAINST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Adapter {
    pub fn available(&self) -> bool {
        self.render.is_some()
    }

    /// Oldest supported agent version (from the adapter definitions).
    pub fn min_version(&self) -> String {
        definitions::active()
            .definitions
            .agent(self.id)
            .map_or_else(|| "0.0.0".to_owned(), |a| a.min_version.clone())
    }

    /// Native directories searched for installed context, after any move the
    /// adapter definitions record for the installed agent version.
    pub fn context_roots(&self) -> ContextRoots {
        let Some(layout) = definitions::layout(self) else {
            return self.context;
        };
        ContextRoots {
            base: self.context.base,
            skills: layout.dir(self.context.skills),
            project_skills: layout.dir(self.context.project_skills),
            subagents: self.context.subagents.map(|d| layout.dir(d)),
            project_subagents: self.context.project_subagents.map(|d| layout.dir(d)),
        }
    }

    /// A skill's files as this adapter installs them (see [`skill_files`]).
    pub(crate) fn skill_files<'a>(
        &self,
        files: &'a BTreeMap<String, String>,
    ) -> std::borrow::Cow<'a, BTreeMap<String, String>> {
        skill_files(self.context.skills, self.context.project_skills, files)
    }

    pub(crate) fn reads_shared_project_mcp(&self) -> bool {
        self.files
            .iter()
            .any(|file| file.native_project() == Some(SHARED_PROJECT_MCP))
    }

    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// Whether this agent installs a hook declared for `event` (snake_case).
    pub(crate) fn installs_hook(&self, event: &str) -> bool {
        self.supports(Capability::Hooks)
            && (self.id != codex::ADAPTER.id
                || codex::HOOK_EVENTS.contains(&pascal_case(event).as_str()))
    }

    pub(crate) fn supports_ai_provider(&self, kind: config::AiProviderKind) -> bool {
        self.provider_kinds.contains(&kind)
    }

    pub fn uses_runtime_key_helper(&self, provider: &config::AiProvider) -> bool {
        self.runtime_key_helper && provider.api_key_helper == Some(true)
    }

    pub fn subscription_login(&self, kind: config::AiProviderKind) -> bool {
        self.login_kind == Some(kind)
    }

    pub fn provider_diagnostics(&self, id: &str, provider: &config::AiProvider) -> Vec<Diagnostic> {
        (self.provider_diagnostics)(id, provider)
    }

    pub fn sensitive_values(
        &self,
        path: &std::path::Path,
        contents: &str,
    ) -> BTreeMap<String, SecretValue> {
        (self.sensitive_values)(path, contents)
    }

    /// Compose canonical instructions with the overlay this destination can accept.
    pub fn instruction_text(
        &self,
        canonical: Option<&str>,
        overlay: Option<&str>,
        project: bool,
        enabled_agents: usize,
    ) -> Option<String> {
        let overlay = if project && (!self.shared_project_instructions || enabled_agents > 1) {
            None
        } else {
            overlay
        };
        match (canonical, overlay) {
            (Some(shared), Some(extra)) => Some(format!(
                "{}\n\n## AGENTS.{}.md\n\n{}",
                shared.trim_end(),
                self.id,
                extra
            )),
            (None, Some(extra)) => Some(format!("## AGENTS.{}.md\n\n{}", self.id, extra)),
            _ => canonical.map(str::to_owned),
        }
    }

    /// Render with project scope and a separate instruction overlay when needed.
    /// The ordinary render entry point retains user-scope behavior for callers
    /// that only need to discover native files and ownership.
    ///
    /// `current` holds the agent's files as they are on disk; when the
    /// adapter definitions describe a different native layout for the
    /// installed agent version, they are translated to the logical layout
    /// before render and the result back to the native one.
    pub fn render_scoped(
        &self,
        desired: &Desired,
        current: &Current,
        project: bool,
        overlay: Option<&str>,
    ) -> Result<RenderPlan, MusterError> {
        #[cfg(test)]
        RENDERED_AGAINST
            .set(RENDERED_AGAINST.get() + current.values().map(String::len).sum::<usize>());
        let layout = definitions::layout(self);
        let native = current;
        let logical;
        let current = match &layout {
            Some(layout) => {
                let mut translated = Current::new();
                for (path, text) in current {
                    let text = match self.files.iter().find(|f| f.path == *path) {
                        Some(file) => layout.to_logical(file, project, text)?,
                        None => text.clone(),
                    };
                    translated.insert(*path, text);
                }
                logical = translated;
                &logical
            }
            None => current,
        };
        let mut plan = self.render_logical(desired, current)?;
        if project {
            if let Some(render) = self.render_project {
                render(desired, current, overlay, &mut plan);
            }
        }
        if let Some(layout) = layout {
            for file in &mut plan.files {
                // Ownership in logical terms, then moved with the keys.
                let logical_owned =
                    crate::engine::ownership::owned_keys(file.file.format, &file.contents);
                let owned = layout.native_owned(file.file, project, &file.contents, &logical_owned);
                plan.owned.insert(file.file.path, owned);
                file.contents = layout.to_native(file.file, project, &file.contents)?;
            }
            for file in &mut plan.tree {
                if let Some(path) = layout.tree_path(&file.path) {
                    file.path = path;
                }
                if let Some(path) = file.project.as_deref().and_then(|p| layout.tree_path(p)) {
                    file.project = Some(path);
                }
            }
        }
        // The agent saves these files too: with nothing to change, keep its
        // bytes instead of writing back a copy that may already be out of date.
        for file in &mut plan.files {
            if let Some(text) = native.get(file.file.path).filter(|text| {
                crate::engine::ownership::same_config(file.file.format, text, &file.contents)
            }) {
                file.contents.clone_from(text);
            }
        }
        Ok(plan)
    }

    pub fn file(&self, path: &str) -> &'static ManagedFile {
        self.files
            .iter()
            .find(|f| f.path == path)
            .expect("adapter declares the files it renders")
    }

    /// Pure render: new contents for every managed file this config touches,
    /// plus warnings for canonical features the agent cannot express. An
    /// unparsable current file fails this adapter only (no file is clobbered).
    pub fn render(&self, desired: &Desired, current: &Current) -> Result<RenderPlan, MusterError> {
        self.render_scoped(desired, current, false, None)
    }

    /// Keys Muster owns in each file in the logical layout, for an empty
    /// current state (what it would write before any native translation).
    pub(crate) fn render_scoped_logical(
        &self,
        desired: &Desired,
        project: bool,
    ) -> Result<BTreeMap<&'static str, Vec<Vec<String>>>, MusterError> {
        let mut plan = self.render_logical(desired, &Current::new())?;
        if project {
            if let Some(render) = self.render_project {
                render(desired, &Current::new(), None, &mut plan);
            }
        }
        Ok(plan
            .files
            .iter()
            .map(|f| {
                (
                    f.file.path,
                    crate::engine::ownership::owned_keys(f.file.format, &f.contents),
                )
            })
            .collect())
    }

    fn render_logical(
        &self,
        desired: &Desired,
        current: &Current,
    ) -> Result<RenderPlan, MusterError> {
        let render = self.render.ok_or_else(|| {
            MusterError::Unavailable(format!("the {} adapter is not available yet", self.name))
        })?;
        let mut plan = RenderPlan::default();
        for feature in desired.features() {
            if !self.supports(feature)
                && match feature {
                    // Per-adapter settings only concern the adapter they name.
                    Capability::AiProviders => desired.agents.ai_providers.contains_key(self.id),
                    Capability::Models => desired.agents.models.contains_key(self.id),
                    Capability::Packages => desired.agents.packages.contains_key(self.id),
                    _ => true,
                }
            {
                plan.diagnostics.push(
                    Diagnostic::new(
                        Severity::Warning,
                        "unsupported_feature",
                        format!(
                            "{} does not support {}; skipped for this agent",
                            self.name,
                            feature.label()
                        ),
                    )
                    .with_path(self.id),
                );
            }
        }
        render(desired, current, &mut plan)?;
        Ok(plan)
    }
}

pub(crate) const SHARED_PROJECT_MCP: &str = ".mcp.json";

/// Every adapter Muster knows, stable ones first.
pub static ADAPTERS: &[&Adapter] = &[
    &claude::ADAPTER,
    &codex::ADAPTER,
    &opencode::ADAPTER,
    &antigravity::ADAPTER,
    &pi::ADAPTER,
    &cursor::ADAPTER,
    &copilot::ADAPTER,
    &hermes::ADAPTER,
];

pub fn find(id: &str) -> Option<&'static Adapter> {
    ADAPTERS.iter().copied().find(|a| a.id == id)
}

/// Product names and spellings people use for an adapter id.
const AGENT_ALIASES: &[(&str, &str)] = &[
    ("claude-code", "claude"),
    ("claudecode", "claude"),
    ("claude_code", "claude"),
    ("codex-cli", "codex"),
    ("codexcli", "codex"),
    ("open-code", "opencode"),
    ("agy", "antigravity"),
    ("pi-coding-agent", "pi"),
    ("cursor-ide", "cursor"),
    ("cursor-agent", "cursor"),
    ("github-copilot", "copilot"),
    ("gh-copilot", "copilot"),
    ("hermes-agent", "hermes"),
];

/// The one place an agent name becomes an adapter id: a known id or a
/// product-name alias, case-insensitive and trimmed.
pub fn resolve_agent_id(input: &str) -> Option<&'static str> {
    let lower = input.trim().to_ascii_lowercase();
    if let Some(adapter) = find(&lower) {
        return Some(adapter.id);
    }
    AGENT_ALIASES
        .iter()
        .find(|(alias, _)| *alias == lower)
        .map(|(_, id)| *id)
}

/// Known adapter ids, comma separated, for messages.
pub fn known_agent_ids() -> String {
    ADAPTERS.iter().map(|a| a.id).collect::<Vec<_>>().join(", ")
}

/// The message for an unrecognised `--agent` value.
pub fn unknown_agent_message(input: &str) -> String {
    format!(
        "unknown agent id \"{input}\"; known ids: {}",
        known_agent_ids()
    )
}

pub(crate) fn unknown_agent_error_for(input: &str, message: impl Into<String>) -> MusterError {
    let normalized = input.trim().to_ascii_lowercase();
    let ids: Vec<&'static str> = ADAPTERS.iter().map(|a| a.id).collect();
    let prefix = crate::manifest::closest(&normalized, &ids)
        .map(|best| format!("Did you mean '{best}'? "))
        .unwrap_or_default();
    MusterError::Usage(message.into()).with_diagnostic(
        "unknown_agent_id",
        Some(format!(
            "{prefix}Use one of these agent ids: {}.",
            known_agent_ids()
        )),
    )
}

/// Agents the environment says are running this process, each with the
/// variable that revealed it. Pure over `get` so it can be tested.
pub fn detect_calling_agent_signals(
    get: impl Fn(&str) -> Option<String>,
) -> Vec<(&'static str, String)> {
    let set = |name: &str| get(name).is_some_and(|v| !v.is_empty());
    let mut found: Vec<(&'static str, String)> = Vec::new();
    let mut add = |id: &'static str, signal: &str| {
        if !found.iter().any(|(existing, _)| *existing == id) {
            found.push((id, signal.to_owned()));
        }
    };
    if get("CLAUDECODE").as_deref() == Some("1") {
        add("claude", "CLAUDECODE");
    }
    if set("CLAUDE_CODE_ENTRYPOINT") {
        add("claude", "CLAUDE_CODE_ENTRYPOINT");
    }
    // CODEX_COMPANION_* is set by the Codex plugin inside Claude Code: not a signal.
    if set("CODEX_THREAD_ID") {
        add("codex", "CODEX_THREAD_ID");
    }
    if set("OPENCODE_SESSION_ID") {
        add("opencode", "OPENCODE_SESSION_ID");
    }
    if set("ANTIGRAVITY_AGENT") {
        add("antigravity", "ANTIGRAVITY_AGENT");
    }
    if set("PI_CODING_AGENT") {
        add("pi", "PI_CODING_AGENT");
    }
    if set("CURSOR_AGENT") {
        add("cursor", "CURSOR_AGENT");
    }
    if set("COPILOT_CLI") {
        add("copilot", "COPILOT_CLI");
    }
    if let Some(value) = get("AI_AGENT") {
        let lower = value.trim().to_ascii_lowercase();
        let token = lower.split('_').next().unwrap_or("");
        if let Some(id) = resolve_agent_id(token) {
            add(id, "AI_AGENT");
        }
    }
    found
}

/// Adapter ids of the agents detected in the process environment.
pub fn detect_calling_agents(get: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
    detect_calling_agent_signals(get)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Adapters applied when `[agents] enabled` is not set.
pub fn default_enabled() -> Vec<&'static str> {
    ADAPTERS
        .iter()
        .filter(|a| !a.experimental && a.available())
        .map(|a| a.id)
        .collect()
}

// ---------------------------------------------------------------------------
// Shared render helpers
// ---------------------------------------------------------------------------

/// Secret references are resolved before render (see [`Desired::secrets`]) and
/// never written as-is.
pub fn is_secret_reference(value: &str) -> bool {
    crate::secrets::is_reference(value)
}

/// Secret references that are either the complete value or `${reference}`
/// placeholders inside a value.
pub(crate) fn secret_references(value: &str) -> Vec<String> {
    if is_secret_reference(value) {
        return vec![value.to_owned()];
    }
    let mut references = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            break;
        };
        let candidate = &after_start[..end];
        if is_secret_reference(candidate) && !references.iter().any(|item| item == candidate) {
            references.push(candidate.to_owned());
        }
        rest = &after_start[end + 1..];
    }
    references
}

/// The skills folder Codex reads, in `$HOME` and in a project. Antigravity
/// shares it in a project.
pub(crate) const SHARED_SKILLS_DIR: &str = ".agents/skills";

/// Codex's per-skill metadata file, inside the skill folder.
const OPENAI_METADATA: &str = "agents/openai.yaml";

/// A skill's files as installed into the skills folders `global_dir` and
/// `project_dir`.
///
/// Codex ignores `disable-model-invocation: true`, the `SKILL.md` key that
/// keeps a user-only skill out of the model's skill list. Where Codex reads
/// the skill (either folder is [`SHARED_SKILLS_DIR`]; one tree file serves
/// both scopes) such a skill gets the Codex equivalent,
/// `policy.allow_implicit_invocation: false`, merged into its
/// `agents/openai.yaml`. A value the author set explicitly is kept, as is a
/// file that is not a YAML mapping; every other skill is installed as is.
pub(crate) fn skill_files<'a>(
    global_dir: &str,
    project_dir: &str,
    files: &'a BTreeMap<String, String>,
) -> std::borrow::Cow<'a, BTreeMap<String, String>> {
    use std::borrow::Cow;
    let read_by_codex = global_dir == SHARED_SKILLS_DIR || project_dir == SHARED_SKILLS_DIR;
    let user_only = || {
        files
            .get("SKILL.md")
            .and_then(|md| crate::skills::parse_frontmatter(md))
            .is_some_and(|meta| meta.disable_model_invocation)
    };
    if !read_by_codex || !user_only() {
        return Cow::Borrowed(files);
    }
    match without_implicit_invocation(files.get(OPENAI_METADATA).map_or("", String::as_str)) {
        Some(metadata) => {
            let mut files = files.clone();
            files.insert(OPENAI_METADATA.to_owned(), metadata);
            Cow::Owned(files)
        }
        None => Cow::Borrowed(files),
    }
}

/// `text` (an `agents/openai.yaml`, empty when the skill ships none) with
/// `policy.allow_implicit_invocation: false` merged in. `None` leaves the file
/// as it is: the key is already set, or the file is not a mapping (an empty or
/// comment-only file counts as an empty one).
///
/// The new line goes in as text (see [`policy_inserted`]), so every other
/// line and comment is kept. The edit is kept only if the result parses to
/// the intended mapping (an alias reusing an anchored `policy` would change
/// too); otherwise the mapping is merged with [`yaml::merge`], which may
/// re-emit the `policy` entry.
fn without_implicit_invocation(text: &str) -> Option<String> {
    use yaml_rust2::{yaml::Hash, Yaml, YamlLoader};
    let parse = |text: &str| -> Option<Hash> {
        let mut docs = YamlLoader::load_from_str(text).ok()?;
        match docs.len() {
            0 => Some(Hash::new()),
            1 => match docs.remove(0) {
                Yaml::Hash(map) => Some(map),
                _ => None,
            },
            _ => None,
        }
    };
    let mut metadata = parse(text)?;
    let had_policy = metadata.contains_key(&yaml::key("policy"));
    let policy = metadata.entry(yaml::key("policy")).or_insert(Yaml::Null);
    if policy.is_null() {
        *policy = Yaml::Hash(Hash::new());
    }
    let Yaml::Hash(policy) = policy else {
        return None;
    };
    let key = yaml::key("allow_implicit_invocation");
    if policy.contains_key(&key) {
        return None;
    }
    policy.insert(key, Yaml::Boolean(false));

    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let edited = policy_inserted(text, had_policy, eol);
    if let Some(edited) = edited {
        if parse(&edited).is_some_and(|parsed| yaml::same_mapping(&parsed, &metadata)) {
            return Some(edited);
        }
    }
    Some(yaml::merge(text, metadata))
}

/// `text` with `allow_implicit_invocation: false` added as one new line,
/// placed with the YAML parser's positions so anchors, tags, comments and an
/// indented root mapping are kept as written:
/// - an existing block mapping `policy` gets it as its first child, on the
///   line before that child and with its indentation;
/// - an empty `policy` gets it on the line after its key, two columns deeper;
/// - without `policy`, a new block goes at the end, at the root's indentation.
///
/// `None` when the layout cannot take a child line (a flow mapping on the
/// key's line, a scalar) or the text does not parse.
fn policy_inserted(text: &str, had_policy: bool, eol: &str) -> Option<String> {
    use yaml_rust2::parser::{Event, Parser};
    let mut line_offsets = vec![0];
    line_offsets.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    // Byte offset of 1-based `line`; the parser's end-of-file line is the end.
    let line_start = |line: usize| {
        line.checked_sub(1)
            .and_then(|i| line_offsets.get(i).copied())
            .unwrap_or(text.len())
    };
    // The leading spaces of `line`: its indentation, even when a node
    // property (`&anchor`, `!tag`) sits between them and the key.
    let indent = |line: usize| -> &str {
        let rest = &text[line_start(line)..];
        &rest[..rest.len() - rest.trim_start_matches(' ').len()]
    };
    let child = |indent: &str| format!("{indent}allow_implicit_invocation: false{eol}");
    let insert_at = |offset: usize, line: String| {
        let mut out = String::with_capacity(text.len() + line.len() + 2);
        out.push_str(&text[..offset]);
        if offset == text.len() && !text.is_empty() && !text.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&line);
        out.push_str(&text[offset..]);
        out
    };

    let mut parser = Parser::new_from_str(text);
    let mut depth = 0usize;
    let mut expecting_key = true;
    let mut root_indent: Option<&str> = None;
    loop {
        let (event, mark) = parser.next_token().ok()?;
        match event {
            Event::StreamEnd => break,
            Event::MappingStart(..) | Event::SequenceStart(..) => depth += 1,
            Event::MappingEnd | Event::SequenceEnd => {
                depth = depth.saturating_sub(1);
                if depth == 1 {
                    expecting_key = true;
                }
            }
            Event::Alias(..) if depth == 1 => expecting_key = true,
            Event::Scalar(value, ..) if depth == 1 => {
                if expecting_key {
                    root_indent.get_or_insert(indent(mark.line()));
                    if value == "policy" {
                        let key_line = mark.line();
                        let key_indent = indent(key_line);
                        let (value, _) = parser.next_token().ok()?;
                        return match value {
                            Event::MappingStart(..) => {
                                let (first, first_mark) = parser.next_token().ok()?;
                                if !matches!(first, Event::Scalar(..))
                                    || first_mark.line() <= key_line
                                {
                                    return None;
                                }
                                let line = first_mark.line();
                                let child_indent = indent(line);
                                Some(insert_at(line_start(line), child(child_indent)))
                            }
                            Event::Scalar(..) => Some(insert_at(
                                line_start(key_line + 1),
                                child(&format!("{key_indent}  ")),
                            )),
                            _ => None,
                        };
                    }
                }
                expecting_key = !expecting_key;
            }
            _ => {}
        }
    }
    if had_policy {
        return None;
    }
    let root = root_indent.unwrap_or("");
    Some(insert_at(
        text.len(),
        format!("{root}policy:{eol}{}", child(&format!("{root}  "))),
    ))
}

/// One whole file per skill file: `<global_dir>/<skill>/<rel>` under `base`,
/// and `<project_dir>/<skill>/<rel>` under a project root, as
/// [`skill_files`] renders them.
fn push_skills(
    desired: &Desired,
    base: Base,
    global_dir: &str,
    project_dir: &str,
    plan: &mut RenderPlan,
) {
    for (skill, files) in desired.skills {
        for (rel, contents) in skill_files(global_dir, project_dir, files).iter() {
            plan.tree.push(RenderedTreeFile {
                base,
                path: format!("{global_dir}/{skill}/{rel}"),
                project: Some(format!("{project_dir}/{skill}/{rel}")),
                contents: contents.clone(),
            });
        }
    }
}

/// One whole file per subagent, installed byte-exact (adapters whose native
/// subagent format matches the canonical Markdown one), with its native suffix.
fn push_subagents_raw(
    desired: &Desired,
    base: Base,
    global_dir: &str,
    project_dir: &str,
    suffix: &str,
    plan: &mut RenderPlan,
) {
    for subagent in desired.subagents.values() {
        plan.tree.push(RenderedTreeFile {
            base,
            path: format!("{global_dir}/{}{suffix}", subagent.name),
            project: Some(format!("{project_dir}/{}{suffix}", subagent.name)),
            contents: subagent.source.clone(),
        });
    }
}

/// US 24: warn once per subagent about a canonical field this adapter cannot
/// translate. Diagnostic, never an error; the rest of the file is written.
fn untranslated_field(
    adapter: &Adapter,
    subagent: &str,
    field: &str,
    why: &str,
    plan: &mut RenderPlan,
) {
    plan.diagnostics.push(
        Diagnostic::new(
            Severity::Warning,
            "subagent_field_untranslated",
            format!(
                "{}: subagent `{subagent}` field `{field}`: {why}; not written for this agent",
                adapter.name
            ),
        )
        .with_path(format!("{}.md", subagent)),
    );
}

/// `map` with secret references replaced by their resolved values. A
/// reference this agent is not allowed to receive, or that could not be
/// resolved, drops its key with a warning (never the value or the reference).
fn resolve_mcp_map(
    map: &BTreeMap<String, String>,
    desired: &Desired,
    adapter: &Adapter,
    server: &str,
    plan: &mut RenderPlan,
) -> BTreeMap<String, String> {
    let mut kept = BTreeMap::new();
    for (key, value) in map {
        let references = secret_references(value);
        if references.is_empty() {
            kept.insert(key.clone(), value.clone());
            continue;
        }
        let mut resolved = value.to_owned();
        for reference in references {
            if !mcp_secret_allowed(desired, adapter, server, key, &reference, plan) {
                resolved.clear();
                break;
            }
            let Some(secret) = desired.secrets.get(&reference) else {
                plan.diagnostics.push(
                    Diagnostic::new(
                        Severity::Warning,
                        "secret_reference_unresolved",
                        format!(
                            "{}: MCP server `{server}` key `{key}`: it references a secret that could \
                             not be resolved, so it was not written",
                            adapter.name
                        ),
                    )
                    .with_path(format!("mcp.{server}")),
                );
                resolved.clear();
                break;
            };
            if value == reference.as_str() {
                resolved = secret.expose().to_owned();
            } else {
                let placeholder = format!("${{{reference}}}");
                resolved = resolved.replace(&placeholder, secret.expose());
            }
        }
        if !resolved.is_empty() {
            kept.insert(key.clone(), resolved);
        }
    }
    kept
}

fn mcp_secret_allowed(
    desired: &Desired,
    adapter: &Adapter,
    server: &str,
    key: &str,
    reference: &str,
    plan: &mut RenderPlan,
) -> bool {
    let Some(denied) = desired.access.mcp_denied_agent(adapter.id, reference) else {
        return true;
    };
    plan.diagnostics.push(
        Diagnostic::new(
            Severity::Warning,
            "secret_not_allowed_for_agent",
            format!(
                "{}: MCP server `{server}` key `{key}`: {reference} is not allowed for agent `{}` \
                 (allowed: {}; add it to [secrets.\"{reference}\"] allow in muster.toml), \
                 so it was not written",
                adapter.name,
                denied,
                desired.access.allowed_list(reference)
            ),
        )
        .with_path(format!("mcp.{server}")),
    );
    false
}

struct StdioCommand<'a> {
    command: &'a str,
    args: std::borrow::Cow<'a, [String]>,
    env: BTreeMap<String, String>,
}

fn render_stdio<'a>(
    name: &str,
    server: &'a McpServer,
    command: &'a str,
    desired: &Desired,
    adapter: &Adapter,
    plan: &mut RenderPlan,
) -> StdioCommand<'a> {
    let mut stdio = StdioCommand {
        command,
        args: (&server.args[..]).into(),
        env: BTreeMap::new(),
    };
    if !server.uses_runtime_secrets() {
        stdio.env = resolve_mcp_map(&server.env, desired, adapter, name, plan);
        return stdio;
    }

    let mut bindings = Vec::new();
    for (key, value) in &server.env {
        if !is_secret_reference(value) {
            stdio.env.insert(key.clone(), value.clone());
        } else if mcp_secret_allowed(desired, adapter, name, key, value, plan) {
            match crate::secrets::parse_env_reference(key, value) {
                Ok(_) => bindings.extend(["--env".into(), format!("{key}={value}")]),
                Err(error) => plan.diagnostics.push(
                    Diagnostic::new(
                        Severity::Warning,
                        "mcp_runtime_secret_binding_invalid",
                        format!("{}: MCP server `{name}`: {error}", adapter.name),
                    )
                    .with_path(format!("mcp.{name}")),
                ),
            }
        }
    }
    if !bindings.is_empty() {
        let mut args = vec![
            "secret".into(),
            "exec".into(),
            "--config".into(),
            desired.config_dir.to_string_lossy().into_owned(),
            "--agent".into(),
            adapter.id.into(),
        ];
        if let Some(project) = desired.access.project() {
            args.extend(["--project".into(), project.into()]);
        }
        args.extend(bindings);
        args.extend(["--".into(), command.into()]);
        args.extend(server.args.iter().cloned());
        stdio.command = "muster";
        stdio.args = args.into();
    }
    stdio
}

fn render_json_mcp(
    adapter: &Adapter,
    file: &'static ManagedFile,
    remote_type: Option<&str>,
    desired: &Desired,
    current: &Current,
    plan: &mut RenderPlan,
) -> Result<(), MusterError> {
    let mut object = json_object(current.get(file.path), file.path)?;
    let servers = child_object(&mut object, "mcpServers");

    for (name, server) in desired.mcp {
        let mut entry = Map::new();
        match transport(name, server)? {
            Transport::Stdio { command } => {
                let StdioCommand { command, args, env } =
                    render_stdio(name, server, command, desired, adapter, plan);
                entry.insert("command".into(), Value::String(command.to_string()));
                if !args.is_empty() {
                    let args: Vec<Value> = args.iter().cloned().map(Value::String).collect();
                    entry.insert("args".into(), Value::Array(args));
                }
                if !env.is_empty() {
                    let map: Map<String, Value> = env
                        .into_iter()
                        .map(|(k, v)| (k, Value::String(v)))
                        .collect();
                    entry.insert("env".into(), Value::Object(map));
                }
            }
            Transport::Remote { url } => {
                if let Some(kind) = remote_type {
                    entry.insert("type".into(), kind.into());
                }
                entry.insert("url".into(), Value::String(url.to_string()));
                let headers = resolve_mcp_map(&server.headers, desired, adapter, name, plan);
                if !headers.is_empty() {
                    let map: Map<String, Value> = headers
                        .into_iter()
                        .map(|(k, v)| (k, Value::String(v)))
                        .collect();
                    entry.insert("headers".into(), Value::Object(map));
                }
            }
        }
        servers.insert(name.clone(), Value::Object(entry));
    }

    plan.files.push(RenderedFile {
        file,
        contents: json_text(object),
    });
    Ok(())
}

fn transport<'a>(name: &str, server: &'a McpServer) -> Result<Transport<'a>, MusterError> {
    server
        .transport()
        .map_err(|message| MusterError::InvalidConfig {
            message: format!("MCP server `{name}` {message}"),
            path: Some(format!("mcp.{name}")),
        })
}

/// Parse an existing JSON file that must hold an object; empty/missing = `{}`.
fn json_object(current: Option<&String>, path: &str) -> Result<Map<String, Value>, MusterError> {
    let Some(text) = current.filter(|t| !t.trim().is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(unparsable(path, "expected a JSON object")),
        Err(e) => Err(unparsable(path, &e.to_string())),
    }
}

fn unparsable(path: &str, why: &str) -> MusterError {
    MusterError::InvalidConfig {
        message: format!("cannot merge into existing {path}: {why}; file left untouched"),
        path: Some(path.to_string()),
    }
}

/// `object[key]` as an object, replacing a non-object value.
fn child_object<'m>(object: &'m mut Map<String, Value>, key: &str) -> &'m mut Map<String, Value> {
    let entry = object
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("just ensured an object")
}

fn json_text(object: Map<String, Value>) -> String {
    let mut text = serde_json::to_string_pretty(&Value::Object(object)).expect("JSON serializes");
    text.push('\n');
    text
}

const BLOCK_BEGIN: &str = "<!-- BEGIN MUSTER MANAGED BLOCK: edits inside are overwritten -->";
const BLOCK_END: &str = "<!-- END MUSTER MANAGED BLOCK -->";

/// Replace (or append) Muster's managed block in a Markdown file, keeping the
/// rest of the file as the user wrote it.
pub(crate) fn markdown_block(current: Option<&String>, body: &str) -> String {
    let block = format!("{BLOCK_BEGIN}\n{}\n{BLOCK_END}\n", body.trim_end());
    let Some(text) = current.filter(|t| !t.trim().is_empty()) else {
        return block;
    };
    if let (Some(start), Some(end)) = (text.find(BLOCK_BEGIN), text.find(BLOCK_END)) {
        if start < end {
            let after = &text[end + BLOCK_END.len()..];
            let after = after.strip_prefix('\n').unwrap_or(after);
            return format!("{}{block}{after}", &text[..start]);
        }
    }
    format!("{}\n\n{block}", text.trim_end())
}

/// Whether rendering `text` again with the same body returns it unchanged:
/// it has one managed block, whose body holds no marker of its own.
#[cfg(feature = "native")]
pub(crate) fn has_one_markdown_block(text: &str) -> bool {
    text.matches(BLOCK_BEGIN).count() == 1 && text.matches(BLOCK_END).count() == 1
}

/// `text` without Muster's managed block (the inverse of [`markdown_block`]).
pub(crate) fn strip_markdown_block(text: &str) -> String {
    match (text.find(BLOCK_BEGIN), text.find(BLOCK_END)) {
        (Some(start), Some(end)) if start < end => {
            let after = text[end + BLOCK_END.len()..].trim_start_matches('\n');
            let before = text[..start].trim_end();
            match (before.is_empty(), after.is_empty()) {
                (true, _) => after.to_string(),
                (false, true) => format!("{before}\n"),
                (false, false) => format!("{before}\n\n{after}"),
            }
        }
        _ => text.to_string(),
    }
}

/// `text` with Muster's managed block markers removed and the block's body
/// kept in place, so nothing the file says is lost.
pub(crate) fn unwrap_markdown_block(text: &str) -> String {
    match (text.find(BLOCK_BEGIN), text.find(BLOCK_END)) {
        (Some(start), Some(end)) if start < end => {
            let body = text[start + BLOCK_BEGIN.len()..end].trim_matches('\n');
            let after = text[end + BLOCK_END.len()..].trim_start_matches('\n');
            let before = text[..start].trim_end();
            [before, body, after]
                .into_iter()
                .filter(|part| !part.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        }
        _ => text.to_string(),
    }
}

/// `pre_tool_use` -> `PreToolUse`.
/// Write `[agents.hooks]` into `object["hooks"]` in the shape Claude Code and
/// Codex share: `{"PreToolUse": [{"matcher": "...", "hooks": [{"type":
/// "command", "command": "..."}]}]}`. The managed unit is the whole event
/// entry. With `events`, an event outside that list is skipped with a warning.
fn render_native_hooks(
    object: &mut Map<String, Value>,
    desired: &Desired,
    adapter: &Adapter,
    events: Option<&[&str]>,
    plan: &mut RenderPlan,
) {
    if desired.agents.hooks.is_empty() {
        return;
    }
    let mut entries = Vec::new();
    for (event, hook) in &desired.agents.hooks {
        let native = pascal_case(event);
        if events.is_some_and(|events| !events.contains(&native.as_str())) {
            plan.diagnostics.push(
                Diagnostic::new(
                    Severity::Warning,
                    "unsupported_feature",
                    format!(
                        "{} has no `{native}` hook event; hook `{event}` skipped for this agent",
                        adapter.name
                    ),
                )
                .with_path(format!("agents.hooks.{event}")),
            );
            continue;
        }
        let mut command = Map::new();
        command.insert("type".into(), "command".into());
        command.insert("command".into(), hook.command.clone().into());
        let mut entry = Map::new();
        if let Some(matcher) = &hook.matcher {
            entry.insert("matcher".into(), matcher.clone().into());
        }
        entry.insert("hooks".into(), Value::Array(vec![Value::Object(command)]));
        entries.push((native, Value::Array(vec![Value::Object(entry)])));
    }
    if entries.is_empty() {
        return;
    }
    let hooks = child_object(object, "hooks");
    for (native, entry) in entries {
        hooks.insert(native, entry);
    }
}

pub(crate) fn pascal_case(snake: &str) -> String {
    snake
        .split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        })
        .collect()
}

/// Authorized AI endpoint shared by the native renderers. Never log this view.
struct ResolvedAiProvider<'a> {
    id: &'a str,
    kind: config::AiProviderKind,
    base_url: Option<&'a str>,
    key: Option<&'a SecretValue>,
    env_key: Option<&'a str>,
    helper_reference: Option<&'a str>,
    default_model: Option<&'a str>,
}

/// The selected endpoint, after enforcing per-agent secret access. A missing
/// credential skips the entire endpoint rather than accidentally using old auth.
fn selected_ai_provider<'a>(
    desired: &'a Desired<'_>,
    adapter: &Adapter,
    plan: &mut RenderPlan,
) -> Option<ResolvedAiProvider<'a>> {
    let id = desired.agents.ai_providers.get(adapter.id)?;
    let provider = desired.ai_providers.get(id)?;
    if !adapter.supports_ai_provider(provider.kind) {
        plan.diagnostics.push(
            Diagnostic::new(
                Severity::Warning,
                "provider_kind_unsupported",
                format!(
                    "{} cannot render provider `{id}` with this kind",
                    adapter.name
                ),
            )
            .with_path(format!("providers.{id}")),
        );
        return None;
    }
    let runtime_helper = adapter.uses_runtime_key_helper(provider);
    if let Some(reference) = &provider.key {
        let code = if !desired.access.allows(adapter.id, reference) {
            Some("secret_not_allowed_for_agent")
        } else if !runtime_helper && !desired.secrets.contains_key(reference) {
            Some("secret_reference_unresolved")
        } else {
            None
        };
        if let Some(code) = code {
            plan.diagnostics.push(
                Diagnostic::new(
                    Severity::Warning,
                    code,
                    format!(
                        "{}: provider `{id}` skipped: key unavailable or not allowed",
                        adapter.name
                    ),
                )
                .with_path(format!("providers.{id}")),
            );
            return None;
        }
    }
    Some(ResolvedAiProvider {
        id,
        kind: provider.kind,
        base_url: provider.base_url.as_deref(),
        key: provider
            .key
            .as_ref()
            .and_then(|key| desired.secrets.get(key)),
        env_key: provider
            .key
            .as_deref()
            .and_then(|key| key.strip_prefix("env://")),
        helper_reference: runtime_helper.then_some(provider.key.as_deref()).flatten(),
        default_model: provider.default_model.as_deref(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_rules_belong_to_adapters() {
        use config::{AiProvider, AiProviderKind};
        let provider = AiProvider {
            kind: AiProviderKind::Anthropic,
            base_url: None,
            default_model: None,
            key: Some("native://test/key".into()),
            api_key_helper: Some(true),
        };
        assert!(claude::ADAPTER.uses_runtime_key_helper(&provider));
        assert!(!codex::ADAPTER.uses_runtime_key_helper(&provider));
        assert!(!codex::ADAPTER.supports_ai_provider(AiProviderKind::Anthropic));
        assert!(claude::ADAPTER.supports_ai_provider(AiProviderKind::Anthropic));
        assert!(claude::ADAPTER
            .provider_diagnostics("test", &provider)
            .is_empty());
        assert_eq!(
            opencode::ADAPTER.provider_diagnostics("test", &provider)[0].code,
            "provider_plaintext_key"
        );
        assert!(claude::ADAPTER.subscription_login(AiProviderKind::Anthropic));
        assert!(!claude::ADAPTER.subscription_login(AiProviderKind::Openai));
    }

    #[test]
    fn native_credentials_are_declared_by_the_adapter() {
        let values = claude::ADAPTER.sensitive_values(std::path::Path::new("/home/.claude/settings.json"),
            r#"{"env":{"ANTHROPIC_API_KEY":"old-key","ANTHROPIC_AUTH_TOKEN":"old-token","OTHER":"public"}}"#);
        assert_eq!(values.len(), 2);
        assert_eq!(
            values["claude-settings://ANTHROPIC_API_KEY"].expose(),
            "old-key"
        );
        assert!(claude::ADAPTER
            .sensitive_values(std::path::Path::new("/home/other.json"), "{}")
            .is_empty());
        assert!(codex::ADAPTER
            .sensitive_values(std::path::Path::new("/home/.claude/settings.json"), "{}")
            .is_empty());
    }

    #[test]
    fn native_context_roots_belong_to_adapters() {
        assert_eq!(opencode::ADAPTER.context_roots().base, Base::XdgConfig);
        assert_eq!(opencode::ADAPTER.context_roots().skills, "opencode/skills");
        assert_eq!(
            opencode::ADAPTER.context_roots().project_skills,
            ".opencode/skills"
        );
        assert_eq!(
            antigravity::ADAPTER.context_roots().project_subagents,
            Some(".agents/agents")
        );
        assert_eq!(hermes::ADAPTER.context_roots().subagents, None);
    }

    #[test]
    fn project_instruction_destinations_belong_to_adapters() {
        assert!(!claude::ADAPTER.shared_project_instructions);
        assert!(codex::ADAPTER.shared_project_instructions);
        assert!(hermes::ADAPTER.shared_project_instructions);
        let desired = Desired {
            config_dir: std::path::Path::new("/config"),
            agents: &Default::default(),
            ai_providers: &Default::default(),
            mcp: &Default::default(),
            instructions: Some("shared"),
            secrets: &Default::default(),
            access: &Default::default(),
            skills: &Default::default(),
            subagents: &Default::default(),
        };
        let plan = claude::ADAPTER
            .render_scoped(&desired, &Current::new(), true, Some("overlay"))
            .unwrap();
        assert!(plan
            .files
            .iter()
            .any(|f| f.file.project == Some("CLAUDE.md")
                && f.contents
                    .contains("@AGENTS.md\n\n## AGENTS.claude.md\n\noverlay")));
    }

    #[test]
    fn project_scope_diagnostics_belong_to_adapters() {
        let mut agents = config::AgentsConfig::default();
        agents.models.insert("hermes".into(), "test-model".into());
        let desired = Desired {
            config_dir: std::path::Path::new("/config"),
            agents: &agents,
            ai_providers: &Default::default(),
            mcp: &Default::default(),
            instructions: None,
            secrets: &Default::default(),
            access: &Default::default(),
            skills: &Default::default(),
            subagents: &Default::default(),
        };
        assert!(hermes::ADAPTER
            .render(&desired, &Current::new())
            .unwrap()
            .diagnostics
            .is_empty());
        let plan = hermes::ADAPTER
            .render_scoped(&desired, &Current::new(), true, None)
            .unwrap();
        assert_eq!(plan.diagnostics.len(), 1);
        assert_eq!(plan.diagnostics[0].code, "unsupported_feature");
        assert_eq!(plan.diagnostics[0].message, "Hermes Agent MCP servers and model settings are user-scoped only; skipped for this project");
    }

    #[test]
    fn markdown_block_replaces_only_its_own_block() {
        let first = markdown_block(Some(&"# Mine\n".to_string()), "v1");
        assert!(first.starts_with("# Mine\n\n<!-- BEGIN"));
        let edited = format!("{first}\ntrailing notes\n");
        let second = markdown_block(Some(&edited), "v2");
        assert!(second.starts_with("# Mine\n"));
        assert!(second.contains("\nv2\n") && !second.contains("v1"));
        assert!(second.ends_with("trailing notes\n"));
        assert_eq!(markdown_block(Some(&second), "v2"), second, "idempotent");
        assert_eq!(strip_markdown_block(&second), "# Mine\n\ntrailing notes\n");
        assert_eq!(strip_markdown_block(&markdown_block(None, "v1")), "");
    }

    #[test]
    fn pascal_case_maps_hook_events() {
        assert_eq!(pascal_case("pre_tool_use"), "PreToolUse");
        assert_eq!(pascal_case("stop"), "Stop");
    }

    /// `agents/openai.yaml` of a user-only skill that ships none.
    const NO_IMPLICIT_INVOCATION: &str = "policy:\n  allow_implicit_invocation: false\n";

    const USER_ONLY: &str =
        "---\nname: s\ndescription: d\ndisable-model-invocation: true\n---\nBody\n";

    fn skill(md: &str, metadata: Option<&str>) -> BTreeMap<String, String> {
        let mut files = BTreeMap::from([("SKILL.md".to_owned(), md.to_owned())]);
        if let Some(text) = metadata {
            files.insert(OPENAI_METADATA.to_owned(), text.to_owned());
        }
        files
    }

    fn codex_metadata(files: &BTreeMap<String, String>) -> Option<String> {
        codex::ADAPTER
            .skill_files(files)
            .get(OPENAI_METADATA)
            .cloned()
    }

    #[test]
    fn user_only_skill_gets_a_codex_policy_file() {
        let files = skill(USER_ONLY, None);
        let rendered = codex::ADAPTER.skill_files(&files);
        assert_eq!(rendered[OPENAI_METADATA], NO_IMPLICIT_INVOCATION);
        assert_eq!(rendered["SKILL.md"], USER_ONLY);
        // Antigravity shares the project folder with Codex: same files there.
        assert_eq!(*antigravity::ADAPTER.skill_files(&files), *rendered);
        // Agents that never read `agents/openai.yaml` install it as is.
        for adapter in [&claude::ADAPTER, &cursor::ADAPTER, &opencode::ADAPTER] {
            assert!(matches!(
                adapter.skill_files(&files),
                std::borrow::Cow::Borrowed(_)
            ));
        }
        // An empty file counts as an empty mapping.
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some(""))).as_deref(),
            Some(NO_IMPLICIT_INVOCATION)
        );
        // So does a comment-only one; its comments stay.
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some("# keep me\n"))).unwrap(),
            format!("# keep me\n{NO_IMPLICIT_INVOCATION}")
        );
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some("# keep me"))).unwrap(),
            format!("# keep me\n{NO_IMPLICIT_INVOCATION}")
        );
    }

    #[test]
    fn user_only_policy_merges_into_files_without_a_final_newline() {
        let merged =
            codex_metadata(&skill(USER_ONLY, Some("interface:\n  display_name: Solo"))).unwrap();
        assert_eq!(
            merged,
            format!("interface:\n  display_name: Solo\n{NO_IMPLICIT_INVOCATION}")
        );
        let merged =
            codex_metadata(&skill(USER_ONLY, Some("policy:\n  products: [codex]"))).unwrap();
        assert_eq!(
            merged,
            "policy:\n  allow_implicit_invocation: false\n  products: [codex]"
        );
        // The shared merge itself no longer panics on the parser's EOF line.
        let mut updated = yaml::mapping("a: 1", "x").unwrap();
        updated.insert(yaml::key("b"), yaml_rust2::Yaml::Integer(2));
        assert_eq!(yaml::merge("a: 1", updated), "a: 1\nb: 2\n");
    }

    #[test]
    fn user_only_policy_keeps_comments_in_an_existing_policy() {
        let metadata = "interface:\n  display_name: Solo\npolicy: # preserve me\n    # about products\n    products: [codex] # keep too\n";
        let merged = codex_metadata(&skill(USER_ONLY, Some(metadata))).unwrap();
        assert_eq!(
            merged,
            "interface:\n  display_name: Solo\npolicy: # preserve me\n    # about products\n    allow_implicit_invocation: false\n    products: [codex] # keep too\n"
        );
        // An empty `policy:` gets the key as its only child; CRLF is kept.
        let merged = codex_metadata(&skill(USER_ONLY, Some("policy:\r\nother: 1\r\n"))).unwrap();
        assert_eq!(
            merged,
            "policy:\r\n  allow_implicit_invocation: false\r\nother: 1\r\n"
        );
        // A flow mapping cannot take a child line: merged as YAML instead.
        let merged =
            codex_metadata(&skill(USER_ONLY, Some("policy: {products: [codex]}\n"))).unwrap();
        let parsed = yaml::mapping(&merged, OPENAI_METADATA).unwrap();
        let policy = &parsed[&yaml::key("policy")];
        assert_eq!(policy["products"][0].as_str(), Some("codex"));
        assert_eq!(
            policy["allow_implicit_invocation"],
            yaml_rust2::Yaml::Boolean(false)
        );
    }

    #[test]
    fn user_only_policy_keeps_anchors_and_an_indented_root() {
        let anchored =
            "policy: &defaults # preserve me\n  # about products\n  products: [codex] # keep too\n";
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some(anchored))).unwrap(),
            "policy: &defaults # preserve me\n  # about products\n  allow_implicit_invocation: false\n  products: [codex] # keep too\n"
        );
        // An anchored, empty policy gets the key on the next line.
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some("policy: &p # empty\nother: 1"))).unwrap(),
            "policy: &p # empty\n  allow_implicit_invocation: false\nother: 1"
        );
        let indented = "  # metadata\n  interface:\n    display_name: Solo # name\n  policy: # preserve me\n    products: [codex] # keep too\n";
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some(indented))).unwrap(),
            "  # metadata\n  interface:\n    display_name: Solo # name\n  policy: # preserve me\n    allow_implicit_invocation: false\n    products: [codex] # keep too\n"
        );
        // Without `policy`, the new block takes the root's indentation.
        let indented = "  interface: # app\n    display_name: Solo\n";
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some(indented))).unwrap(),
            "  interface: # app\n    display_name: Solo\n  policy:\n    allow_implicit_invocation: false\n"
        );
        // A property before the first child or the root key does not count
        // as indentation: the line's leading spaces do.
        let child_anchored = "policy: # preserve me\n  &k products: [codex] # keep too\n";
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some(child_anchored))).unwrap(),
            "policy: # preserve me\n  allow_implicit_invocation: false\n  &k products: [codex] # keep too\n"
        );
        let root_tagged = "  !!str interface: # app\n    display_name: Solo\n";
        assert_eq!(
            codex_metadata(&skill(USER_ONLY, Some(root_tagged))).unwrap(),
            "  !!str interface: # app\n    display_name: Solo\n  policy:\n    allow_implicit_invocation: false\n"
        );
        // An anchor an alias reuses would change both: merged as YAML instead,
        // leaving the alias as it was.
        let aliased = "policy: &p\n  products: [codex]\nother: *p\n";
        let merged = codex_metadata(&skill(USER_ONLY, Some(aliased))).unwrap();
        let parsed = yaml::mapping(&merged, OPENAI_METADATA).unwrap();
        assert_eq!(
            parsed[&yaml::key("policy")]["allow_implicit_invocation"],
            yaml_rust2::Yaml::Boolean(false)
        );
        assert!(parsed[&yaml::key("other")]["allow_implicit_invocation"].is_badvalue());
    }

    #[test]
    fn user_only_skill_is_detected_from_any_valid_frontmatter() {
        for md in [
            "---\nname: s\ndescription: d\n\"disable-model-invocation\": true\n---\nBody\n",
            "---\nname: s\ndescription: d\ndisable-model-invocation: true # manual\n---\nBody\n",
        ] {
            assert_eq!(
                codex_metadata(&skill(md, None)).as_deref(),
                Some(NO_IMPLICIT_INVOCATION),
                "{md}"
            );
        }
    }

    #[test]
    fn user_only_policy_merges_into_existing_metadata() {
        let interface = "# Shown in the Codex app\ninterface:\n  display_name: \"PR\"\n  short_description: Write a PR body\n";
        let merged = codex_metadata(&skill(USER_ONLY, Some(interface))).unwrap();
        assert!(merged.starts_with(interface), "{merged}");
        let parsed = yaml::mapping(&merged, OPENAI_METADATA).unwrap();
        let policy = &parsed[&yaml::key("policy")];
        assert_eq!(
            policy["allow_implicit_invocation"],
            yaml_rust2::Yaml::Boolean(false)
        );
        assert_eq!(
            parsed[&yaml::key("interface")]["short_description"].as_str(),
            Some("Write a PR body")
        );
        // Other policy keys stay next to the new one.
        let with_policy = "interface:\n  display_name: PR\npolicy:\n  products: [codex]\n";
        let merged = codex_metadata(&skill(USER_ONLY, Some(with_policy))).unwrap();
        let parsed = yaml::mapping(&merged, OPENAI_METADATA).unwrap();
        let policy = &parsed[&yaml::key("policy")];
        assert_eq!(policy["products"][0].as_str(), Some("codex"));
        assert_eq!(
            policy["allow_implicit_invocation"],
            yaml_rust2::Yaml::Boolean(false)
        );
        assert!(
            merged.starts_with("interface:\n  display_name: PR\n"),
            "{merged}"
        );
    }

    #[test]
    fn author_policy_and_unmergeable_metadata_are_kept() {
        for metadata in [
            "policy:\n  allow_implicit_invocation: true\n",
            "policy:\n  allow_implicit_invocation: false # already\n",
            "policy: strict\n",
            "- not\n- a mapping\n",
            "interface: [unclosed\n",
        ] {
            let files = skill(USER_ONLY, Some(metadata));
            assert!(
                matches!(
                    codex::ADAPTER.skill_files(&files),
                    std::borrow::Cow::Borrowed(_)
                ),
                "{metadata}"
            );
        }
    }

    #[test]
    fn skills_without_the_key_render_unchanged() {
        for md in [
            "---\nname: s\ndescription: d\n---\nBody\n",
            "---\nname: s\ndescription: d\ndisable-model-invocation: false\n---\nBody\n",
            "Body without frontmatter\n",
        ] {
            for metadata in [None, Some("interface:\n  display_name: S\n")] {
                let files = skill(md, metadata);
                assert!(matches!(
                    codex::ADAPTER.skill_files(&files),
                    std::borrow::Cow::Borrowed(_)
                ));
            }
        }
    }

    #[test]
    fn codex_render_installs_the_policy_file_beside_the_skill() {
        let skills: Skills = BTreeMap::from([("s".to_owned(), skill(USER_ONLY, None))]);
        let desired = Desired {
            config_dir: std::path::Path::new("/config"),
            agents: &Default::default(),
            ai_providers: &Default::default(),
            mcp: &Default::default(),
            instructions: None,
            secrets: &Default::default(),
            access: &Default::default(),
            skills: &skills,
            subagents: &Default::default(),
        };
        let plan = codex::ADAPTER.render(&desired, &Current::new()).unwrap();
        let policy = plan
            .tree
            .iter()
            .find(|f| f.path == ".agents/skills/s/agents/openai.yaml")
            .expect("policy file rendered");
        assert_eq!(
            policy.project.as_deref(),
            Some(".agents/skills/s/agents/openai.yaml")
        );
        assert_eq!(policy.contents, NO_IMPLICIT_INVOCATION);
        let plan = claude::ADAPTER.render(&desired, &Current::new()).unwrap();
        assert!(plan.tree.iter().all(|f| !f.path.ends_with("openai.yaml")));
    }
}

#[cfg(test)]
mod agent_id_tests {
    use super::*;
    use std::collections::HashMap;

    fn detect(vars: &[(&str, &str)]) -> Vec<&'static str> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        detect_calling_agents(|k| map.get(k).cloned())
    }

    #[test]
    fn resolves_ids_and_aliases_case_insensitively() {
        assert_eq!(resolve_agent_id("claude"), Some("claude"));
        assert_eq!(resolve_agent_id("Claude-Code"), Some("claude"));
        assert_eq!(resolve_agent_id("claudecode"), Some("claude"));
        assert_eq!(resolve_agent_id("agy"), Some("antigravity"));
        assert_eq!(resolve_agent_id("codex-cli"), Some("codex"));
        assert_eq!(resolve_agent_id("pi-coding-agent"), Some("pi"));
        assert_eq!(resolve_agent_id("Cursor-IDE"), Some("cursor"));
        assert_eq!(resolve_agent_id("cursor-agent"), Some("cursor"));
        assert_eq!(resolve_agent_id("GitHub-Copilot"), Some("copilot"));
        assert_eq!(resolve_agent_id("gh-copilot"), Some("copilot"));
        assert_eq!(resolve_agent_id("nope"), None);
        assert_eq!(resolve_agent_id("claude-code-x"), None);
    }

    #[test]
    fn unknown_message_lists_known_ids() {
        assert_eq!(
            unknown_agent_message("claude-code-x"),
            "unknown agent id \"claude-code-x\"; known ids: claude, codex, opencode, antigravity, pi, cursor, copilot, hermes"
        );
    }

    #[test]
    fn detects_single_agents() {
        assert_eq!(detect(&[("CLAUDECODE", "1")]), ["claude"]);
        assert_eq!(detect(&[("CLAUDE_CODE_ENTRYPOINT", "cli")]), ["claude"]);
        assert_eq!(detect(&[("CODEX_THREAD_ID", "t")]), ["codex"]);
        assert_eq!(detect(&[("OPENCODE_SESSION_ID", "s")]), ["opencode"]);
        assert_eq!(detect(&[("AI_AGENT", "opencode")]), ["opencode"]);
        assert_eq!(detect(&[("ANTIGRAVITY_AGENT", "1")]), ["antigravity"]);
        assert_eq!(detect(&[("PI_CODING_AGENT", "true")]), ["pi"]);
        assert_eq!(detect(&[("CURSOR_AGENT", "1")]), ["cursor"]);
        assert_eq!(detect(&[("COPILOT_CLI", "true")]), ["copilot"]);
        assert!(detect(&[("CURSOR_AGENT", ""), ("COPILOT_CLI", "")]).is_empty());
        assert_eq!(
            detect(&[("AI_AGENT", "claude-code_2-1-332_agent")]),
            ["claude"]
        );
    }

    #[test]
    fn deduplicates_and_ignores_noise() {
        assert_eq!(
            detect(&[
                ("CLAUDECODE", "1"),
                ("CLAUDE_CODE_ENTRYPOINT", "cli"),
                ("AI_AGENT", "claude-code_1_agent"),
            ]),
            ["claude"]
        );
        assert!(detect(&[("CODEX_COMPANION_FOO", "x")]).is_empty());
        assert!(detect(&[("CLAUDECODE", "0")]).is_empty());
        assert!(detect(&[("AI_AGENT", "mystery_1")]).is_empty());
        assert!(detect(&[("AI_AGENT", "opencode-helper")]).is_empty());
        assert!(detect(&[]).is_empty());
    }

    #[test]
    fn nested_agents_are_all_reported() {
        assert_eq!(
            detect(&[("CLAUDECODE", "1"), ("CODEX_THREAD_ID", "t")]),
            ["claude", "codex"]
        );
    }
}
