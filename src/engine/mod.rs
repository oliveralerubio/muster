//! The apply engine: desired state -> plan -> apply, with ownership records,
//! backups, numbered generations, rollback and drift detection.
//!
//! Interface (everything else is private):
//! - [`plan`]: merge the configuration layers, resolve secrets, render every
//!   adapter (pure) against the current files, and classify each managed file
//!   as add / modify / remove / unchanged. Never writes.
//! - [`apply`]: gate new hooks/MCP servers behind approval, back up and write
//!   the files atomically, and record a generation. Honours `--dry-run`.
//! - [`rollback`]: restore the exact bytes of generation N (recorded as a new
//!   generation).
//!
//! Plans hold resolved secrets in memory only; their JSON ([`Plan::to_json`])
//! redacts every value as `<redacted:REF>` and hides removed lines of files
//! that hold secrets.

mod batch;
pub(crate) mod diff;
pub mod dotfiles;
pub mod effective;
pub mod layer;
pub(crate) mod ownership;
mod pinned;
#[cfg(feature = "native")]
pub(crate) mod repeat;
mod shared_files;
pub(crate) mod stat_cache;
pub(crate) mod store;

mod agent_files;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlLoader};

use crate::adapters::config::{AgentsConfig, McpServer, Transport};
use crate::adapters::{self, Adapter, Base, Capability, Current, Desired, FileFormat, ManagedFile};
use crate::context::Context;
use crate::errors::MusterError;
use crate::installer;
use crate::manifest::{self, Manifest};
use crate::output::{Diagnostic, Severity};
use crate::providers::Providers;
use crate::secrets::SecretValue;
use store::recovery::{Applying, Effect, Staged};
use store::{Approved, Record, State};

/// Where the rendered files go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// User-scope files under `$HOME` / `$XDG_CONFIG_HOME`.
    Global,
    /// Project-scope files inside this directory (layer in `<dir>/.muster/`).
    Project(PathBuf),
}

impl Target {
    /// Key used in ownership records and approvals.
    fn key(&self) -> String {
        match self {
            Self::Global => "global".into(),
            Self::Project(dir) => dir.display().to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Add,
    Modify,
    Remove,
    Unchanged,
}

/// One managed file in a plan. `before`/`after` may hold resolved secrets.
struct Entry {
    path: PathBuf,
    agents: Vec<&'static str>,
    format: FileFormat,
    before: Option<String>,
    after: Option<String>,
    /// Still rendered by an adapter (false: only pruned, no longer managed).
    managed: bool,
    owned: Vec<Vec<String>>,
    private: bool,
    /// Written executable (managed dotfiles only).
    executable: bool,
    dotfile_mode: Option<dotfiles::Mode>,
    created: bool,
    drift: bool,
}

impl Entry {
    fn action(&self) -> Action {
        match (&self.before, &self.after) {
            (None, Some(_)) => Action::Add,
            (Some(_), None) => Action::Remove,
            (Some(b), Some(a))
                if b != a || self.dotfile_mode.as_ref().is_some_and(|mode| mode.changed) =>
            {
                Action::Modify
            }
            _ => Action::Unchanged,
        }
    }
}

/// Executable code that is new (or changed) since the last approval.
struct Approval {
    kind: &'static str,
    name: String,
    detail: String,
}

/// What came of asking a provider for each reference, without the values.
pub(crate) type Asked = BTreeMap<String, Result<(), MusterError>>;

/// The planned change set. Not `Debug`: entries hold resolved secrets.
pub struct Plan {
    target: Target,
    entries: Vec<Entry>,
    /// Adapter id -> failure message (None = rendered fine).
    agents: BTreeMap<&'static str, Option<String>>,
    approvals: Vec<Approval>,
    /// Resolved pins needing installation, including previously approved versions.
    installs: Vec<(String, installer::Pin)>,
    bin_dir: PathBuf,
    skipped_skills: Vec<String>,
    disabled: Vec<Value>,
    /// Approvals for this target once the plan is applied.
    approved: Approved,
    base: Option<(u64, State)>,
    secrets: BTreeMap<String, SecretValue>,
    /// Every reference this plan asked its provider for, without the value.
    asked: Asked,
    layers: Vec<layer::Layer>,
    /// Codex hooks to mark trusted once applied.
    codex_hooks: Option<adapters::codex_trust::HookTrust>,
    /// Whether this plan only uses local/vault inputs (no dynamic `env://` or
    /// external CLI providers) and every pinned agent is the pinned artifact.
    cacheable_inputs: bool,
    /// Files and folders this plan read where the manifest places them.
    declared_sources: Vec<PathBuf>,
    /// When a global plan of every agent started.
    started: Option<stat_cache::Started>,
    #[cfg(feature = "native")]
    manifest: Manifest,
    /// Diagnostic index on `ctx` when `plan()` started.
    diag_start: usize,
    /// Diagnostic index on `ctx` when `plan()` finished.
    diag_end: usize,
}

impl Plan {
    pub(crate) fn asked(&self) -> &Asked {
        &self.asked
    }

    /// Whether applying this plan needs the user's approval (new or changed
    /// hooks, MCP servers, permissions, providers or managed files).
    pub fn needs_approval(&self) -> bool {
        !self.approvals.is_empty()
    }

    /// Whether every approval this plan needs is for exactly the code that
    /// `approved` (another machine's own approvals, as digests) already
    /// holds: the same hook, MCP server, provider, managed file content or
    /// agent artifact.
    pub fn covered_by(&self, approved: &ApprovalDigests) -> bool {
        let mine = ApprovalDigests::of(&self.approved);
        let same = |m: &BTreeMap<String, String>, t: &BTreeMap<String, String>, name: &str| {
            m.get(name).is_some_and(|v| t.get(name) == Some(v))
        };
        self.approvals.iter().all(|a| match a.kind {
            "hook" => same(&mine.hooks, &approved.hooks, &a.name),
            "mcp_server" => same(&mine.mcp, &approved.mcp, &a.name),
            "ai_provider" => same(&mine.providers, &approved.providers, &a.name),
            // Execute permissions are not part of the approved content hash.
            "dotfile" => {
                !a.detail.starts_with("adds execute")
                    && same(&mine.files, &approved.files, &portable_path(&a.name))
            }
            "agent" => self
                .installs
                .iter()
                .find(|(name, _)| *name == a.name)
                .and_then(|(name, pin)| installer::approval_identity(name, pin))
                .is_some_and(|id| approved.agents.get(&a.name) == Some(&digest(&id))),
            _ => false,
        })
    }
}

/// SHA-256 digests of approvals (name -> digest per kind): enough for
/// another machine to tell whether it would run exactly the same code,
/// without ever seeing a definition (which may hold a literal credential).
#[derive(Debug, Clone, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct ApprovalDigests {
    #[serde(default)]
    pub hooks: BTreeMap<String, String>,
    #[serde(default)]
    pub mcp: BTreeMap<String, String>,
    #[serde(default)]
    pub providers: BTreeMap<String, String>,
    /// Keyed by path relative to the home directory (`~/...`) when inside it.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub agents: BTreeMap<String, String>,
}

impl ApprovalDigests {
    fn of(approved: &Approved) -> Self {
        let map =
            |m: &BTreeMap<String, Value>| m.iter().map(|(k, v)| (k.clone(), digest(v))).collect();
        Self {
            hooks: map(&approved.hooks),
            mcp: map(&approved.mcp),
            providers: map(&approved.providers),
            files: approved
                .files
                .iter()
                .map(|(k, v)| (portable_path(k), digest(v)))
                .collect(),
            agents: approved
                .agents
                .iter()
                .map(|(k, v)| (k.clone(), digest(v)))
                .collect(),
        }
    }
}

fn digest<T: Serialize>(value: &T) -> String {
    crate::hash::sha256_hex(serde_json::to_string(value).unwrap_or_default().as_bytes())
}

/// `~/rest` for a path inside the home directory, so machines with
/// different home directories compare the same dotfile.
fn portable_path(path: &str) -> String {
    match crate::platform::env::var("HOME") {
        Ok(home) if !home.is_empty() => path
            .strip_prefix(home.trim_end_matches('/'))
            .filter(|rest| rest.starts_with('/'))
            .map_or_else(|| path.to_string(), |rest| format!("~{rest}")),
        _ => path.to_string(),
    }
}

/// Digests of what this machine approved for its global configuration
/// (hooks, MCP servers, providers, managed files, agent artifacts) as of its
/// last apply.
pub fn global_approved(state_dir: &Path) -> Result<ApprovalDigests, MusterError> {
    let approved = store::latest_lazy(state_dir)?
        .and_then(|(_, state)| state.approved.get(&Target::Global.key()).cloned())
        .unwrap_or_default();
    Ok(ApprovalDigests::of(&approved))
}

/// `muster plan` / `sync` / `agents apply` options.
pub struct Options<'a> {
    pub target: Target,
    /// Restrict to one adapter (`agents apply --agent`); stale entries of
    /// other adapters are left alone.
    pub agent: Option<&'a str>,
}

/// Fast path for Global `sync` / `plan` / `status` when every watched source
/// and target path's metadata matches the last converged run.
pub fn try_converged_fast_path(
    ctx: &mut Context,
    options: &Options,
    dry_run: bool,
) -> Option<Value> {
    if options.target != Target::Global || options.agent.is_some() {
        return None;
    }
    let hit = stat_cache::try_load(ctx, dry_run).filter(|_| agent_files::unchanged(ctx))?;
    if !pinned::still_installed(ctx) {
        return None;
    }
    if !dry_run
        && hit
            .apply_diagnostics
            .iter()
            .any(|d| d.code == "codex_hooks_untrusted")
    {
        // Re-run apply as soon as `codex` becomes available so hooks get trusted.
        let codex_now_present = crate::providers::cli::find_on_path("codex").is_some()
            || installer::bin_dir().is_ok_and(|dir| crate::platform::exists(&dir.join("codex")));
        if codex_now_present {
            return None;
        }
    }
    for d in hit.plan_diagnostics {
        ctx.diag(d);
    }
    if !dry_run {
        for d in hit.apply_diagnostics {
            ctx.diag(d);
        }
    }
    Some(hit.plan_json)
}

/// Compute the plan. Never writes. Per-adapter failures become error
/// diagnostics; the other adapters are still planned.
pub fn plan(ctx: &mut Context, options: &Options) -> Result<Plan, MusterError> {
    let diag_start = ctx.diagnostics().len();
    let started = (options.target == Target::Global && options.agent.is_none())
        .then(|| stat_cache::Started::now(ctx));
    let manifest = Manifest::load(&ctx.config_dir)?;
    let layers = match &options.target {
        Target::Global => layer::global_layers(
            &ctx.config_dir,
            &manifest,
            crate::machine::load_name(&ctx.state_dir).as_deref(),
        ),
        Target::Project(dir) => layer::project_layers(dir)?,
    };
    // The single place layers become desired state.
    let mut merged = layer::merge(&layers);
    let register_builtin_mcp = manifest.registers_builtin_mcp();
    let mut inherited_known: BTreeSet<(&'static str, String)> = BTreeSet::new();
    if matches!(options.target, Target::Project(_)) {
        let global = layer::global_merge(&ctx.config_dir, &ctx.state_dir, &manifest);
        inherited_known = user_scope_names(&global);
        let mut toggles = global.toggles;
        toggles.extend(merged.toggles);
        merged.toggles = toggles;
    }
    if merged.agents.enabled.is_none() {
        merged.agents.enabled = manifest.agents.as_ref().and_then(|a| a.enabled.clone());
    }
    for (name, server) in &merged.mcp {
        server
            .transport()
            .map_err(|message| MusterError::InvalidConfig {
                message: format!("MCP server `{name}` {message}"),
                path: Some(format!("{}: mcp.{name}", manifest::FILE_NAME)),
            })?;
    }
    for (agent, id) in &merged.agents.ai_providers {
        if crate::adapters::find(agent).is_none() || !merged.ai_providers.contains_key(id) {
            return Err(MusterError::InvalidConfig {
                message: format!("unknown agent or provider in agents.providers.{agent}"),
                path: Some(manifest::FILE_NAME.into()),
            });
        }
    }
    let enabled = enabled_adapters(Some(&merged.agents))?;
    let enabled_project_agents = enabled.len();
    let selected = match options.agent {
        Some(id) => vec![single_adapter(id)?],
        None => enabled.clone(),
    };
    let shared_readers = if matches!(options.target, Target::Project(_)) {
        shared_project_mcp_readers(&enabled, &selected)
    } else {
        Vec::new()
    };
    let roots = Roots::from_env()?;
    let base = store::latest_lazy(&ctx.state_dir)?;
    let key = options.target.key();
    let empty = BTreeMap::new();
    let records = base.as_ref().map_or(&empty, |(_, s)| &s.files);
    let ours = |path: &Path| {
        records
            .get(&path.display().to_string())
            .filter(|r| r.target == key)
    };
    for (name, server) in &merged.mcp {
        if server.runtime_secrets == Some(true)
            && server.url.is_some()
            && selected.iter().any(|adapter| {
                adapter.capabilities.contains(&Capability::McpRemote)
                    && merged.disabled("mcp", name, adapter.id).is_none()
            })
        {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "mcp_runtime_secrets_unsupported",
                    "runtime_secrets injects environment secrets only into stdio MCP servers",
                )
                .with_path(format!("mcp.{name}")),
            );
        }
    }
    let instructions = read_instructions(ctx, &merged)?;
    // A declared source that is missing keeps what it installed last time.
    let keep_instructions = instructions.is_none() && merged.instructions_path()?.1;
    let source = merged.instructions_path()?.0;
    if let Some(dir) = source.parent() {
        if let Ok(entries) = crate::platform::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if let Some(id) = name
                    .strip_prefix("AGENTS.")
                    .and_then(|s| s.strip_suffix(".md"))
                {
                    if adapters::find(id).is_none() {
                        ctx.diag(
                            Diagnostic::new(
                                Severity::Warning,
                                "instructions_overlay_unknown_agent",
                                format!("unknown adapter `{id}` in instruction overlay"),
                            )
                            .with_path(entry.path().display().to_string()),
                        );
                    }
                }
            }
        }
    }
    let installed = installed_items(records, &key, &options.target, &roots, Kind::Skill);
    let (skills, skipped_skills) = read_skills(ctx, &merged, &options.target, &installed)?;
    let (subagents, mut skipped_subagents, subagents_missing) = read_subagents(ctx, &merged)?;
    if subagents_missing {
        skipped_subagents.extend(installed_items(
            records,
            &key,
            &options.target,
            &roots,
            Kind::Subagent,
        ));
        skipped_subagents.sort();
        skipped_subagents.dedup();
    }
    let global_builtin_mcp = matches!(options.target, Target::Global) && register_builtin_mcp;
    let builtin_command = (global_builtin_mcp
        && !merged.mcp.contains_key(BUILTIN_MCP_NAME)
        && selected.iter().any(|adapter| {
            adapter.supports(Capability::McpStdio)
                && merged
                    .disabled("mcp", BUILTIN_MCP_NAME, adapter.id)
                    .is_none()
        }))
    .then(builtin_mcp_command)
    .transpose()?;
    let mut disabled = Vec::new();
    let known: BTreeSet<(&str, &str)> = skills
        .keys()
        .chain(skipped_skills.iter())
        .map(|n| ("skill", n.as_str()))
        .chain(
            subagents
                .keys()
                .chain(skipped_subagents.iter())
                .map(|n| ("subagent", n.as_str())),
        )
        .chain(merged.mcp.keys().map(|n| ("mcp", n.as_str())))
        .chain(matches!(options.target, Target::Global).then_some(("mcp", BUILTIN_MCP_NAME)))
        .collect();
    for (_, toggles) in &merged.toggles {
        for item in toggles.disable.iter().chain(&toggles.enable) {
            let (kind, name, _) =
                crate::adapters::config::parse_toggle(item).expect("validated toggle");
            // A project run also inherits global and machine toggles, whose
            // items live in user scope: known either here or there is no typo.
            if !known.contains(&(kind, name))
                && !inherited_known.contains(&(kind, name.to_string()))
            {
                ctx.diag(Diagnostic::new(
                    Severity::Warning,
                    "toggle_unknown_item",
                    format!("unknown toggle item `{item}`"),
                ));
            }
        }
    }
    for adapter in &selected {
        for (kind, name) in &known {
            let disabled_by = if *kind == "mcp" {
                merged.mcp_disabled(name, adapter, &shared_readers)
            } else {
                merged.disabled(kind, name, adapter.id)
            };
            if let Some(layer) = disabled_by {
                disabled.push(json!({"kind":kind, "name":name, "agent":adapter.id, "layer":layer}));
            }
        }
    }
    let mut ai_keys = Vec::new();
    for (id, ai_provider) in &merged.ai_providers {
        let needs_key = merged.agents.ai_providers.iter().any(|(agent, selected)| {
            selected == id
                && !adapters::find(agent)
                    .is_some_and(|adapter| adapter.uses_runtime_key_helper(ai_provider))
        });
        if needs_key {
            ai_keys.extend(ai_provider.key.as_deref());
        }
    }
    let (mut secrets, asked) = resolve_secrets(ctx, &merged.mcp, &ai_keys);
    // Grants come only from the config repo's manifest: a project's own
    // `.muster/muster.toml` cannot grant itself secrets.
    let project = match &options.target {
        Target::Global => None,
        Target::Project(dir) => dir.file_name().map(|n| n.to_string_lossy().into_owned()),
    };
    let access = crate::secrets::SecretAccess::new(manifest.secrets.clone(), project);
    let config_dir = crate::platform::absolute(&ctx.config_dir)
        .map_err(|e| MusterError::Operational(format!("resolve config path: {e}")))?;
    let desired = Desired {
        config_dir: &config_dir,
        agents: &merged.agents,
        ai_providers: &merged.ai_providers,
        mcp: &merged.mcp,
        instructions: instructions.as_deref(),
        secrets: &secrets,
        access: &access,
        skills: &skills,
        subagents: &subagents,
    };

    // Render only a sentinel file for skipped skills to discover their adapter-
    // specific directories. Keep all previous files there, including files no
    // longer present in the unverified source, and retain their ownership.
    let skipped: adapters::Skills = skipped_skills
        .iter()
        .map(|name| {
            (
                name.clone(),
                BTreeMap::from([("SKILL.md".into(), String::new())]),
            )
        })
        .collect();
    let no_subagents = adapters::Subagents::new();
    let skipped_desired = Desired {
        skills: &skipped,
        subagents: &no_subagents,
        ..desired
    };
    let mut protected = BTreeSet::new();
    let mut visited = BTreeSet::new();
    if !skipped.is_empty() {
        for adapter in selected.iter().copied().chain(
            records
                .values()
                .filter(|r| r.target == key)
                .filter_map(|r| adapters::find(&r.agent)),
        ) {
            if !visited.insert(adapter.id) {
                continue;
            }
            let allowed_skills = skipped
                .iter()
                .filter(|(name, _)| merged.disabled("skill", name, adapter.id).is_none())
                .map(|(name, files)| (name.clone(), files.clone()))
                .collect();
            let adapter_skipped = Desired {
                skills: &allowed_skills,
                ..skipped_desired
            };
            let rendered = match adapter.render(&adapter_skipped, &Current::new()) {
                Ok(rendered) => rendered,
                Err(_) => {
                    // Keep adapter failures isolated and never prune a skipped
                    // skill when its adapter cannot determine output paths.
                    protected.extend(
                        records
                            .iter()
                            .filter(|(_, record)| {
                                record.agent == adapter.id && record.target == key
                            })
                            .map(|(path, _)| PathBuf::from(path)),
                    );
                    continue;
                }
            };
            for file in rendered.tree {
                let path = match &options.target {
                    Target::Global => roots.base(file.base).join(file.path),
                    Target::Project(dir) => match file.project {
                        Some(path) => dir.join(path),
                        None => continue,
                    },
                };
                if let Some(parent) = path.parent() {
                    protected.insert(parent.to_path_buf());
                }
            }
        }
    }
    // Render unreadable subagents separately: protect their exact output files,
    // not the entire agents directory, so unrelated stale files still prune.
    let skipped_agents: adapters::Subagents = skipped_subagents
        .iter()
        .map(|name| {
            (
                name.clone(),
                adapters::Subagent {
                    name: name.clone(),
                    description: String::new(),
                    tools: Vec::new(),
                    model: None,
                    extra_fields: Vec::new(),
                    body: String::new(),
                    source: String::new(),
                },
            )
        })
        .collect();
    if !skipped_agents.is_empty() {
        let empty_skills = adapters::Skills::new();
        let skipped_desired = Desired {
            skills: &empty_skills,
            subagents: &skipped_agents,
            ..desired
        };
        let mut visited = BTreeSet::new();
        for adapter in selected.iter().copied().chain(
            records
                .values()
                .filter(|r| r.target == key)
                .filter_map(|r| adapters::find(&r.agent)),
        ) {
            if !visited.insert(adapter.id) {
                continue;
            }
            let allowed_subagents = skipped_agents
                .iter()
                .filter(|(name, _)| merged.disabled("subagent", name, adapter.id).is_none())
                .map(|(name, subagent)| (name.clone(), subagent.clone()))
                .collect();
            let adapter_skipped = Desired {
                subagents: &allowed_subagents,
                ..skipped_desired
            };
            let rendered = match adapter.render(&adapter_skipped, &Current::new()) {
                Ok(rendered) => rendered,
                Err(_) => {
                    protected.extend(
                        records
                            .iter()
                            .filter(|(_, record)| {
                                record.agent == adapter.id && record.target == key
                            })
                            .map(|(path, _)| PathBuf::from(path)),
                    );
                    continue;
                }
            };
            for file in rendered.tree {
                let path = match &options.target {
                    Target::Global => roots.base(file.base).join(file.path),
                    Target::Project(dir) => match file.project {
                        Some(path) => dir.join(path),
                        None => continue,
                    },
                };
                protected.insert(path);
            }
        }
    }
    // Instruction files of a declared but missing source: the files (and the
    // managed blocks in them) that Muster installed stay exactly as they are.
    // An agent with `skip_instructions` still drops them as before.
    let mut frozen = BTreeSet::new();
    if keep_instructions {
        let no_skills = adapters::Skills::new();
        let no_subagents = adapters::Subagents::new();
        let bare = Desired {
            instructions: None,
            skills: &no_skills,
            subagents: &no_subagents,
            ..desired
        };
        let probe = Desired {
            instructions: Some(""),
            ..bare
        };
        for adapter in &selected {
            if skips_instructions(&merged, &options.target, adapter.id) {
                continue;
            }
            let (Ok(with), Ok(without)) = (
                adapter.render(&probe, &Current::new()),
                adapter.render(&bare, &Current::new()),
            ) else {
                continue;
            };
            for file in with.files {
                if without.files.iter().any(|f| f.file.path == file.file.path) {
                    continue;
                }
                if let Some(path) = roots.locate(file.file, &options.target) {
                    if ours(&path).is_some() {
                        frozen.insert(path);
                    }
                }
            }
        }
        protected.extend(frozen.iter().cloned());
    }
    let agent_stamps = agent_files::Stamps::take(&roots);
    let preserve = |path: &Path| protected.iter().any(|dir| path.starts_with(dir));
    let shared_mcp_access = (shared_readers.len() > 1).then(|| {
        access
            .clone()
            .with_shared_mcp_readers(shared_readers.clone())
    });
    let mut entries: BTreeMap<PathBuf, Entry> = BTreeMap::new();
    let mut agents = BTreeMap::new();
    let mut codex_hooks = None;
    let mut records_by_agent: std::collections::HashMap<&str, Vec<(&str, &Record)>> =
        std::collections::HashMap::new();
    for (path, record) in records {
        if record.target == key {
            records_by_agent
                .entry(record.agent.as_str())
                .or_default()
                .push((path.as_str(), record));
        }
    }
    for adapter in &selected {
        let ctx_target = &options.target;
        let skip_instructions = skips_instructions(&merged, ctx_target, adapter.id);
        let overlay_path = merged
            .instructions_path()?
            .0
            .with_file_name(format!("AGENTS.{}.md", adapter.id));
        let overlay = read_optional(&overlay_path)?;
        let project_overlay = matches!(ctx_target, Target::Project(_));
        let shared_project_overlay = project_overlay && adapter.shared_project_instructions;
        let project_file_shared = shared_project_overlay && enabled_project_agents > 1;
        if project_file_shared && overlay.is_some() {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "instructions_overlay_shared_project_file",
                    format!(
                        "instruction overlay for {} cannot be written to shared project AGENTS.md",
                        adapter.id
                    ),
                )
                .with_path(overlay_path.display().to_string()),
            );
        }
        if skip_instructions && overlay.is_some() {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "instructions_overlay_skipped",
                    format!("instruction overlay for {} was skipped", adapter.id),
                )
                .with_path(overlay_path.display().to_string()),
            );
        }
        let combined = adapter.instruction_text(
            instructions.as_deref(),
            overlay.as_deref(),
            project_overlay,
            enabled_project_agents,
        );
        let has_disabled_skill = skills
            .keys()
            .any(|name| merged.disabled("skill", name, adapter.id).is_some());
        let filtered_skills;
        let agent_skills: &adapters::Skills = if has_disabled_skill {
            filtered_skills = skills
                .iter()
                .filter(|(name, _)| merged.disabled("skill", name, adapter.id).is_none())
                .map(|(name, skill)| (name.clone(), skill.clone()))
                .collect();
            &filtered_skills
        } else {
            &skills
        };
        let mut agent_mcp: BTreeMap<_, _> = merged
            .mcp
            .iter()
            .filter(|(name, _)| {
                merged
                    .mcp_disabled(name, adapter, &shared_readers)
                    .is_none()
            })
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        if let Some(command) = &builtin_command {
            if adapter.supports(Capability::McpStdio)
                && merged
                    .disabled("mcp", BUILTIN_MCP_NAME, adapter.id)
                    .is_none()
            {
                // Unreadable files are reported when the adapter is planned.
                let current: Current = adapter
                    .files
                    .iter()
                    .filter_map(|file| {
                        let path = roots.locate(file, &options.target)?;
                        Some((file.path, read_optional(&path).ok()??))
                    })
                    .collect();
                let command = kept_builtin_mcp_command(adapter, &current, command, false);
                agent_mcp.insert(
                    BUILTIN_MCP_NAME.to_owned(),
                    builtin_mcp_server(&command, adapter.id),
                );
            }
        }
        let agent_subagents = subagents
            .iter()
            .filter(|(name, _)| merged.disabled("subagent", name, adapter.id).is_none())
            .map(|(name, subagent)| (name.clone(), subagent.clone()))
            .collect();
        let agent_desired = Desired {
            mcp: &agent_mcp,
            access: if adapter.reads_shared_project_mcp() {
                shared_mcp_access.as_ref().unwrap_or(&access)
            } else {
                &access
            },
            subagents: &agent_subagents,
            skills: agent_skills,
            // An overlay alone must not replace kept instructions.
            instructions: if skip_instructions
                || adapter
                    .files
                    .iter()
                    .filter_map(|f| roots.locate(f, ctx_target))
                    .any(|path| frozen.contains(&path))
            {
                None
            } else {
                combined.as_deref()
            },
            ..desired
        };
        // Kept instruction files look unowned here, so they get no entry:
        // their bytes and records stay untouched.
        let adapter_ours = |path: &Path| ours(path).filter(|_| !frozen.contains(path));
        let previous: Vec<(PathBuf, FileFormat, Vec<Vec<String>>)> = records_by_agent
            .get(adapter.id)
            .map(|list| {
                list.iter()
                    .map(|&(path, r)| (PathBuf::from(path), r.format, r.owned.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let planned = plan_adapter(
            adapter,
            &agent_desired,
            &roots,
            ctx_target,
            &adapter_ours,
            &entries,
            if project_overlay && !adapter.shared_project_instructions {
                overlay.as_deref()
            } else {
                None
            },
        )
        .and_then(|(planned, mut diagnostics)| {
            diagnostics.extend(left_behind(
                adapter,
                &agent_desired,
                &roots,
                ctx_target,
                &adapter_ours,
                &previous,
            )?);
            Ok((planned, diagnostics))
        });
        match planned {
            Ok((planned, diagnostics)) => {
                for d in diagnostics {
                    ctx.diag(d);
                }
                for entry in planned {
                    merge_entry(&mut entries, entry);
                }
                // Render-time files (skills) this adapter no longer renders.
                if let Some(agent_records) = records_by_agent.get(adapter.id) {
                    for &(path_str, record) in agent_records {
                        let path_ref = Path::new(path_str);
                        if entries.contains_key(path_ref) || preserve(path_ref) {
                            continue;
                        }
                        let path = PathBuf::from(path_str);
                        match read_optional(&path) {
                            Ok(before) => {
                                let (entry, diag) =
                                    unmanaged_entry(adapter.id, &path, before, record);
                                if let Some(d) = diag {
                                    ctx.diag(d);
                                }
                                if let Some(entry) = entry {
                                    merge_entry(&mut entries, entry);
                                }
                            }
                            Err(err) => ctx.diag(adapter_failure(
                                adapter.id,
                                adapter.name,
                                &err.to_string(),
                            )),
                        }
                    }
                }
                if adapter.id == adapters::codex::ADAPTER.id {
                    codex_hooks = codex_hook_trust(&merged, &roots, ctx_target);
                }
                agents.insert(adapter.id, None);
            }
            Err(err) => {
                ctx.diag(adapter_failure(adapter.id, adapter.name, &err.to_string()));
                agents.insert(adapter.id, Some(err.to_string()));
            }
        }
    }

    // Managed dotfiles: user scope only, and not when one adapter is selected.
    let declared_dotfiles = if options.target == Target::Global && options.agent.is_none() {
        Some(dotfiles::plan(
            ctx,
            &manifest,
            &roots,
            &ours,
            records,
            &key,
            &mut entries,
        )?)
    } else {
        None
    };

    // Adapters no longer enabled: prune what they own in this target.
    if options.agent.is_none() {
        for (agent_id, agent_records) in &records_by_agent {
            if selected.iter().any(|a| a.id == *agent_id) {
                continue;
            }
            let Some(agent) = adapters::find(agent_id).map(|a| a.id) else {
                continue;
            };
            for &(path_str, record) in agent_records {
                let path_ref = Path::new(path_str);
                if entries.contains_key(path_ref) || preserve(path_ref) {
                    continue;
                }
                let path = PathBuf::from(path_str);
                match read_optional(&path) {
                    Ok(before) => {
                        let (entry, diag) = unmanaged_entry(agent, &path, before, record);
                        if let Some(d) = diag {
                            ctx.diag(d);
                        }
                        if let Some(entry) = entry {
                            merge_entry(&mut entries, entry);
                        }
                        agents.entry(agent).or_insert(None);
                    }
                    Err(err) => {
                        ctx.diag(adapter_failure(agent, agent, &err.to_string()));
                        agents.insert(agent, Some(err.to_string()));
                    }
                }
            }
        }
    }

    // Native credentials can predate Muster ownership. Keep them out of diffs
    // even when runtime helpers deliberately skip provider resolution.
    for entry in entries.values() {
        if let Some(before) = entry.before.as_deref() {
            for adapter in entry.agents.iter().filter_map(|id| adapters::find(id)) {
                secrets.extend(adapter.sensitive_values(&entry.path, before));
            }
        }
    }

    let secret_matcher = SecretMatcher::new(&secrets);
    for entry in entries.values_mut() {
        if !entry.private {
            if is_agent_config(entry.format) {
                entry.private = true;
            } else if !secret_matcher.is_empty() {
                let before_has = entry
                    .before
                    .as_deref()
                    .is_some_and(|t| secret_matcher.is_match(t));
                let after_has = if before_has {
                    true
                } else if entry.before == entry.after {
                    false
                } else {
                    entry
                        .after
                        .as_deref()
                        .is_some_and(|t| secret_matcher.is_match(t))
                };
                entry.private = before_has || after_has;
            }
        }
        if entry.managed && entry.agents == [dotfiles::OWNER] && entry.before.is_some() {
            entry.dotfile_mode =
                dotfiles::Mode::read(&entry.path, entry.private, entry.executable)?;
        }
        if entry.drift {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "drift",
                    format!(
                        "{} changed outside Muster since the last apply; managed keys are \
                         restored, other edits are kept",
                        entry.path.display()
                    ),
                )
                .with_path(entry.path.display().to_string()),
            );
        }
    }

    let previous = base
        .as_ref()
        .and_then(|(_, s)| s.approved.get(&key))
        .cloned()
        .unwrap_or_default();
    // Only user-scope definitions are pre-approved (`store::preapproved`).
    let preapproved = match options.target {
        Target::Global => store::preapproved(&ctx.state_dir),
        Target::Project(_) => store::Preapproved::default(),
    };
    let (mut approvals, mut approved) = approvals(
        &selected,
        &merged,
        previous,
        &preapproved,
        &options.target,
        &shared_readers,
    );
    if let Some(declared) = declared_dotfiles {
        dotfiles::approvals(&entries, &declared, &ours, &mut approved, &mut approvals);
    }
    let declared_sources = declared_sources(&ctx.config_dir, &manifest, &merged)?;
    let bin_dir = installer::bin_dir()?;
    let installs = agent_installs(ctx, options.agent, &bin_dir)?;
    for (agent, pin) in &installs {
        let expected_identity = installer::approval_identity(agent, pin);
        let is_approved = match &expected_identity {
            Some(id) => approved.agents.get(agent) == Some(id),
            None => approved.agents.get(agent) == Some(&pin.version),
        };
        if !is_approved || (!ctx.is_tty && !ctx.yes) {
            approvals.push(Approval {
                kind: "agent",
                name: agent.clone(),
                detail: {
                    let old = installer::installed_version(agent, pin, &bin_dir)?;
                    let artifact = pin
                        .resolve_artifact(&crate::machine::platform())
                        .expect("planned installs have a platform artifact");
                    format!(
                        "install {agent}: {} -> {}; source {}; sha256 {}",
                        old.as_deref().unwrap_or("not installed"),
                        pin.version,
                        artifact.url,
                        artifact.sha256
                    )
                },
            });
        }
    }

    let cacheable_inputs = options.target == Target::Global
        && options.agent.is_none()
        && installs.is_empty()
        // A skills folder that is the whole repo would include its `.git`.
        && [merged.skills_path()?, merged.subagents_path()?]
            .iter()
            .flatten()
            .all(|dir| *dir != ctx.config_dir)
        && secrets
            .keys()
            .all(|k| k.starts_with("native://") || k.starts_with("existing:"))
        && merged.mcp.values().all(|m| {
            m.env.values().chain(m.headers.values()).all(|v| {
                adapters::secret_references(v)
                    .iter()
                    .all(|r| r.starts_with("native://"))
            })
        })
        && merged
            .ai_providers
            .values()
            .all(|p| p.key.as_deref().is_none_or(|k| k.starts_with("native://")))
        // Last: it may read whole executables.
        && pinned::verify(ctx);
    let diag_end = ctx.diagnostics().len();
    if cfg!(feature = "native")
        && options.target == Target::Global
        && options.agent.is_none()
        && !ctx.read_only
    {
        agent_files::remember(
            ctx,
            base.as_ref().map(|(n, _)| *n),
            &entries,
            &agents,
            codex_hooks.is_some(),
            agent_stamps,
        );
    }
    interrupt_sync("after-plan");

    Ok(Plan {
        target: options.target.clone(),
        entries: entries.into_values().collect(),
        agents,
        approvals,
        installs,
        bin_dir,
        skipped_skills,
        disabled,
        approved,
        base,
        secrets,
        asked,
        layers,
        codex_hooks,
        cacheable_inputs,
        declared_sources,
        started,
        #[cfg(feature = "native")]
        manifest,
        diag_start,
        diag_end,
    })
}

/// What a global plan reads at the paths the manifest declares, which may be
/// outside the folders the stat cache always watches.
fn declared_sources(
    config_dir: &Path,
    manifest: &Manifest,
    merged: &layer::Merged,
) -> Result<Vec<PathBuf>, MusterError> {
    let instructions = merged.instructions_path()?.0;
    let mut sources: Vec<PathBuf> = adapters::ADAPTERS
        .iter()
        .map(|adapter| instructions.with_file_name(format!("AGENTS.{}.md", adapter.id)))
        .collect();
    // Listed to warn about overlays of unknown agents.
    sources.extend(instructions.parent().map(Path::to_path_buf));
    sources.push(instructions);
    sources.extend(merged.skills_path()?);
    sources.extend(merged.subagents_path()?);
    sources.extend(manifest.files.values().map(|f| config_dir.join(&f.source)));
    Ok(sources)
}

/// The hooks the Codex adapter writes for `target`, if any.
fn codex_hook_trust(
    merged: &layer::Merged,
    roots: &Roots,
    target: &Target,
) -> Option<adapters::codex_trust::HookTrust> {
    let hooks: BTreeMap<String, adapters::config::Hook> = merged
        .agents
        .hooks
        .iter()
        .map(|(event, hook)| (adapters::pascal_case(event), hook.clone()))
        .filter(|(event, _)| adapters::codex::HOOK_EVENTS.contains(&event.as_str()))
        .collect();
    if hooks.is_empty() {
        return None;
    }
    Some(adapters::codex_trust::HookTrust {
        hooks_file: roots.locate(&adapters::codex::HOOKS, target)?,
        cwd: match target {
            Target::Global => roots.home.clone(),
            Target::Project(dir) => dir.clone(),
        },
        hooks,
    })
}

/// Resolve platform artifacts and detect version drift without downloading.
fn agent_installs(
    ctx: &mut Context,
    selected: Option<&str>,
    bin_dir: &Path,
) -> Result<Vec<(String, installer::Pin)>, MusterError> {
    let lock = installer::Lock::load_or_default(&ctx.config_dir)?;
    let platform = crate::machine::platform();
    let mut installs = Vec::new();
    for (agent, pin) in lock.agents {
        if selected.is_some_and(|id| id != agent) {
            continue;
        }
        let installed = installer::installed_version(&agent, &pin, bin_dir)?;
        if let Some(version) = installed
            .as_deref()
            .filter(|v| installer::is_newer(v, &pin.version))
        {
            ctx.diag(installer::newer_diagnostic(&agent, version, &pin.version));
            continue;
        }
        if pin.resolve_artifact(&platform).is_none() {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "agent_platform_unsupported",
                format!(
                    "agent {agent} {} has no artifact for platform {platform}; not installed",
                    pin.version
                ),
            ));
            continue;
        }
        if installed.as_deref() != Some(pin.version.as_str()) {
            installs.push((agent, pin));
        }
    }
    Ok(installs)
}

type Ours<'r> = dyn Fn(&Path) -> Option<&'r Record> + Sync + 'r;

/// Where to look in an earlier file: its format, the parents of Muster's
/// entries there, and the file the agent reads now (when known).
type LeftBehind = (FileFormat, BTreeSet<Vec<String>>, Option<PathBuf>);

/// Entries the user keeps in a file the installed agent version no longer
/// reads: an earlier location of a moved file (from the definitions in use)
/// or a file Muster wrote for this agent before and no longer manages.
/// Muster cleans up its own entries there; the user's are reported, never
/// moved without them.
fn left_behind(
    adapter: &'static Adapter,
    desired: &Desired,
    roots: &Roots,
    target: &Target,
    ours: &Ours<'_>,
    previous: &[(PathBuf, FileFormat, Vec<Vec<String>>)],
) -> Result<Vec<Diagnostic>, MusterError> {
    let layout = adapters::definitions::layout(adapter);
    if layout.is_none() && previous.is_empty() {
        return Ok(Vec::new());
    }
    let project = matches!(target, Target::Project(_));
    let logical = adapter.render_scoped_logical(desired, project)?;
    let current: BTreeSet<PathBuf> = adapter
        .files
        .iter()
        .filter_map(|f| roots.locate(f, target))
        .collect();
    // Earlier location -> (format, parents to look under, where it moved).
    let mut candidates: BTreeMap<PathBuf, LeftBehind> = BTreeMap::new();
    for file in adapter.files {
        if !matches!(file.format, FileFormat::Json | FileFormat::Toml) {
            continue;
        }
        let Some(new) = roots.locate(file, target) else {
            continue;
        };
        let mut parents: BTreeSet<Vec<String>> = logical
            .get(file.path)
            .into_iter()
            .flatten()
            .filter(|key| key.len() >= 2)
            .map(|key| key[..key.len() - 1].to_vec())
            .collect();
        if let Some(layout) = &layout {
            parents.extend(layout.moved_parents(file, project));
        }
        for rel in adapters::definitions::known_locations(adapter, file, project) {
            let path = match target {
                Target::Global => roots.base(file.base).join(rel),
                Target::Project(dir) => dir.join(rel),
            };
            if current.contains(&path) {
                continue;
            }
            candidates
                .entry(path)
                .or_insert_with(|| (file.format, BTreeSet::new(), Some(new.clone())))
                .1
                .extend(parents.iter().cloned());
        }
    }
    for (path, format, owned) in previous {
        if current.contains(path) || !matches!(format, FileFormat::Json | FileFormat::Toml) {
            continue;
        }
        candidates
            .entry(path.clone())
            .or_insert_with(|| (*format, BTreeSet::new(), None))
            .1
            .extend(
                owned
                    .iter()
                    .filter(|key| key.len() >= 2)
                    .map(|key| key[..key.len() - 1].to_vec()),
            );
    }
    // Asked for on the first key to report: reading it launches the agent.
    let mut installed: Option<String> = None;
    let mut diagnostics = Vec::new();
    for (old, (format, parents, new)) in candidates {
        let Some(text) = read_optional(&old)? else {
            continue;
        };
        let owned = ours(&old).map(|r| r.owned.clone()).unwrap_or_default();
        for parent in parents {
            let keys = adapters::definitions::left_behind(format, &text, &parent, &owned);
            if keys.is_empty() {
                continue;
            }
            let version = installed.get_or_insert_with(|| {
                adapters::definitions::installed_version(adapter)
                    .map(adapters::definitions::format_version)
                    .unwrap_or_else(|| "as installed".into())
            });
            let instead = new
                .as_ref()
                .map(|new| format!(" (it reads {})", new.display()))
                .unwrap_or_default();
            diagnostics.push(
                Diagnostic::new(
                    Severity::Warning,
                    "agent_config_left_behind",
                    format!(
                        "{} still has {} under `{}`, which {} {version} no longer reads{instead}",
                        old.display(),
                        keys.join(", "),
                        parent.join("."),
                        adapter.name,
                    ),
                )
                .with_path(old.display().to_string())
                .with_suggestion(match &new {
                    Some(new) => format!(
                        "move them to {} or declare them in muster.toml",
                        new.display()
                    ),
                    None => "move them to the file the agent reads now (see `muster agents`) or \
                             declare them in muster.toml"
                        .into(),
                }),
            );
        }
    }
    Ok(diagnostics)
}

/// Plan one adapter: prune its stale keys, render, and build its entries.
/// All-or-nothing: any error fails only this adapter.
fn plan_adapter(
    adapter: &'static Adapter,
    desired: &Desired,
    roots: &Roots,
    target: &Target,
    ours: &Ours<'_>,
    pending: &BTreeMap<PathBuf, Entry>,
    project_overlay: Option<&str>,
) -> Result<(Vec<Entry>, Vec<Diagnostic>), MusterError> {
    // What the adapter owns today = what it writes into an empty file.
    // Skills only populate `rendered.tree`, not `rendered.files`, so skip
    // cloning/formatting every skill on this ownership-only probe.
    let no_skills = adapters::Skills::new();
    let probe_desired = Desired {
        skills: &no_skills,
        ..*desired
    };
    let empty = adapter.render_scoped(
        &probe_desired,
        &Current::new(),
        matches!(target, Target::Project(_)),
        project_overlay,
    )?;
    let owned_now: BTreeMap<&str, Vec<Vec<String>>> = empty
        .files
        .iter()
        .map(|f| {
            let owned = empty
                .owned
                .get(f.file.path)
                .cloned()
                .unwrap_or_else(|| ownership::owned_keys(f.file.format, &f.contents));
            (f.file.path, owned)
        })
        .collect();
    let mut diagnostics = Vec::new();

    let mut files: Vec<(
        &'static ManagedFile,
        PathBuf,
        Option<String>,
        Option<String>,
    )> = Vec::new();
    let mut current = Current::new();
    for file in adapter.files {
        let Some(path) = roots.locate(file, target) else {
            continue;
        };
        // A file another adapter already planned (shared project AGENTS.md)
        // continues from that adapter's output.
        let (before, text) = match pending.get(&path) {
            Some(entry) => (entry.before.clone(), entry.after.clone()),
            None => {
                let text = read_optional(&path)?;
                (text.clone(), text)
            }
        };
        let text = match (text, ours(&path)) {
            (Some(text), Some(record)) => {
                let now = owned_now.get(file.path).cloned().unwrap_or_default();
                let stale: Vec<Vec<String>> = record
                    .owned
                    .iter()
                    .filter(|k| !now.contains(k))
                    .cloned()
                    .collect();
                // Unparsable: keep the record (fail this agent) rather than
                // forget keys Muster must still remove once the file is fixed.
                if !stale.is_empty() && !ownership::parses(file.format, &text) {
                    return Err(MusterError::InvalidConfig {
                        message: format!(
                            "cannot remove settings Muster no longer manages from {}: the file \
                             cannot be parsed; file left untouched",
                            path.display()
                        ),
                        path: Some(path.display().to_string()),
                    });
                }
                Some(ownership::prune(file.format, &text, &stale))
            }
            (text, _) => text,
        };
        if let Some(text) = &text {
            current.insert(file.path, text.clone());
        }
        files.push((file, path, before, text));
    }

    let rendered = adapter.render_scoped(
        desired,
        &current,
        matches!(target, Target::Project(_)),
        project_overlay,
    )?;
    let mut entries = Vec::new();
    for (file, path, before, pruned) in files {
        let record = ours(&path);
        let created = record.map_or(before.is_none(), |r| r.created);
        let drift = record.is_some_and(|r| before.as_deref().is_none_or(|b| !r.matches_str(b)));
        let output = rendered.files.iter().find(|r| r.file.path == file.path);
        let (after, managed) = match output {
            Some(out) => (Some(out.contents.clone()), true),
            None if record.is_none() => continue,
            None => match pruned {
                Some(text) if created && is_empty_created_file(file.format, &path, &text) => {
                    (None, false)
                }
                other => (other, false),
            },
        };
        // The agent saves this file too: with nothing to change, keep its bytes
        // instead of writing back a copy that may already be out of date. Only
        // a file that already is as Muster leaves it: anything else is written
        // again, which closes it to other users and replaces a symlink.
        let after = match (&before, after) {
            (Some(before), Some(after))
                if ownership::same_config(file.format, before, &after)
                    && is_private_file(&path) =>
            {
                Some(before.clone())
            }
            (_, after) => after,
        };
        entries.push(Entry {
            path,
            agents: vec![adapter.id],
            format: file.format,
            before,
            after,
            managed,
            owned: if managed {
                owned_now.get(file.path).cloned().unwrap_or_default()
            } else {
                Vec::new()
            },
            private: record.is_some_and(|r| r.private),
            executable: false,
            dotfile_mode: None,
            created,
            drift,
        });
    }
    // Whole files at render-time paths (skills): Muster owns the file.
    let tree_targets: Vec<_> = rendered
        .tree
        .iter()
        .filter_map(|file| {
            let path = match target {
                Target::Global => roots.base(file.base).join(&file.path),
                Target::Project(dir) => dir.join(file.project.as_ref()?),
            };
            Some((path, file))
        })
        .collect();

    let build_tree_entry =
        |(path, file): &(PathBuf, &adapters::RenderedTreeFile)| -> Result<Entry, MusterError> {
            let before = match pending.get(path) {
                Some(entry) => entry.before.clone(),
                None => read_optional(path)?,
            };
            let record = ours(path);
            Ok(Entry {
                created: record.map_or(before.is_none(), |r| r.created),
                drift: record.is_some_and(|r| before.as_deref().is_none_or(|b| !r.matches_str(b))),
                path: path.clone(),
                agents: vec![adapter.id],
                format: FileFormat::Text,
                before,
                after: Some(file.contents.clone()),
                managed: true,
                owned: ownership::owned_keys(FileFormat::Text, &file.contents),
                private: record.is_some_and(|r| r.private),
                executable: false,
                dotfile_mode: None,
            })
        };

    #[cfg(feature = "native")]
    let tree_entries: Vec<Entry> = {
        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(tree_targets.len().max(1));
        if n_threads <= 1 || tree_targets.len() < 32 {
            tree_targets
                .iter()
                .map(build_tree_entry)
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let chunk_size = tree_targets.len().div_ceil(n_threads);
            let mut results: Vec<Result<Vec<Entry>, MusterError>> = std::thread::scope(|scope| {
                let handles: Vec<_> = tree_targets
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let build_tree_entry = &build_tree_entry;
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(build_tree_entry)
                                .collect::<Result<Vec<_>, _>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("tree worker panicked"))
                    .collect()
            });
            let mut out = Vec::with_capacity(tree_targets.len());
            for chunk in results.drain(..) {
                out.extend(chunk?);
            }
            out
        }
    };
    #[cfg(not(feature = "native"))]
    let tree_entries: Vec<Entry> = tree_targets
        .iter()
        .map(build_tree_entry)
        .collect::<Result<Vec<_>, _>>()?;

    entries.extend(tree_entries);
    diagnostics.extend(rendered.diagnostics);
    Ok((entries, diagnostics))
}

fn is_empty_created_file(format: FileFormat, path: &Path, contents: &str) -> bool {
    ownership::is_empty(format, contents)
        || (format == FileFormat::Markdown
            && adapters::cursor::is_generated_rule_header(path, contents))
}

/// Entry for a file whose adapter is no longer enabled: drop its owned keys.
/// If a text file (like a skill) was created by Muster but modified by the user
/// outside Muster, keep it as unmanaged rather than deleting it.
fn unmanaged_entry(
    agent: &'static str,
    path: &Path,
    before: Option<String>,
    record: &Record,
) -> (Option<Entry>, Option<Diagnostic>) {
    let Some(text) = before.as_ref() else {
        return (None, None);
    };
    let drift = before.as_deref().is_none_or(|b| !record.matches_str(b));
    let pruned = ownership::prune(record.format, text, &record.owned);
    let mut diag = None;
    let after = if record.created && is_empty_created_file(record.format, path, &pruned) {
        if record.format == FileFormat::Text && drift {
            diag = Some(
                Diagnostic::new(
                    Severity::Warning,
                    "orphaned_modified_file",
                    format!(
                        "{} was edited outside Muster after it created the file; it is no longer                          managed but was kept instead of deleted",
                        path.display()
                    ),
                )
                .with_path(path.display().to_string()),
            );
            Some(text.clone())
        } else {
            None
        }
    } else if record.format == FileFormat::Text && !record.created {
        // Skill tree files that pre-existed on disk were not created by Muster;
        // pruning Text format would truncate them to 0 bytes. Leave untouched.
        Some(text.clone())
    } else {
        Some(pruned)
    };
    (
        Some(Entry {
            path: path.to_path_buf(),
            agents: vec![agent],
            format: record.format,
            drift,
            before,
            after,
            managed: false,
            owned: Vec::new(),
            private: record.private,
            executable: false,
            dotfile_mode: None,
            created: record.created,
        }),
        diag,
    )
}

fn merge_entry(entries: &mut BTreeMap<PathBuf, Entry>, entry: Entry) {
    match entries.get_mut(&entry.path) {
        Some(existing) => {
            existing.after = entry.after;
            existing.managed |= entry.managed;
            for key in entry.owned {
                if !existing.owned.contains(&key) {
                    existing.owned.push(key);
                }
            }
            existing.private |= entry.private;
            existing.agents.extend(entry.agents);
        }
        None => {
            entries.insert(entry.path.clone(), entry);
        }
    }
}

/// New or changed hooks / MCP servers since the last approval for this target,
/// and, for a project target, agent permissions the project grants beyond
/// what was last approved. Only kinds some selected adapter can install are
/// gated (and recorded).
fn approvals(
    selected: &[&'static Adapter],
    merged: &layer::Merged,
    previous: Approved,
    preapproved: &store::Preapproved,
    target: &Target,
    shared_readers: &[&str],
) -> (Vec<Approval>, Approved) {
    let supports = |caps: &[Capability]| {
        selected
            .iter()
            .any(|a| caps.iter().any(|c| a.capabilities.contains(c)))
    };
    let mut approvals = Vec::new();
    let mut next = previous.clone();
    if supports(&[Capability::Hooks]) {
        next.hooks = BTreeMap::new();
        for (event, hook) in &merged.agents.hooks {
            // A hook no selected agent installs is neither gated nor recorded.
            if !selected.iter().any(|adapter| adapter.installs_hook(event)) {
                continue;
            }
            let value = serde_json::to_value(hook).expect("hook serializes");
            if previous.hooks.get(event) != Some(&value) && !preapproved.allows_hook(event, &value)
            {
                approvals.push(Approval {
                    kind: "hook",
                    name: event.clone(),
                    detail: hook.command.clone(),
                });
            }
            next.hooks.insert(event.clone(), value);
        }
    }
    if supports(&[Capability::McpStdio, Capability::McpRemote]) {
        next.mcp = BTreeMap::new();
        for (name, server) in &merged.mcp {
            if !selected.iter().any(|adapter| {
                merged.mcp_disabled(name, adapter, shared_readers).is_none()
                    && adapter
                        .capabilities
                        .iter()
                        .any(|c| matches!(c, Capability::McpStdio | Capability::McpRemote))
            }) {
                continue;
            }
            let value = serde_json::to_value(server).expect("server serializes");
            if previous.mcp.get(name) != Some(&value) && !preapproved.allows_mcp(name, &value) {
                let detail = match server.transport() {
                    Ok(Transport::Stdio { command }) => std::iter::once(command.to_string())
                        .chain(server.args.iter().cloned())
                        .collect::<Vec<_>>()
                        .join(" "),
                    Ok(Transport::Remote { url }) => url.to_string(),
                    Err(_) => String::new(),
                };
                approvals.push(Approval {
                    kind: "mcp_server",
                    name: name.clone(),
                    detail,
                });
            }
            next.mcp.insert(name.clone(), value);
        }
    }
    // A provider's endpoint and key reference decide where a credential is
    // sent: a new or changed destination needs the user's consent.
    if !selected.is_empty() {
        let in_use: BTreeSet<&str> = merged
            .agents
            .ai_providers
            .iter()
            .filter(|(agent, _)| selected.iter().any(|a| a.id == agent.as_str()))
            .map(|(_, id)| id.as_str())
            .collect();
        next.providers = BTreeMap::new();
        for (id, provider) in &merged.ai_providers {
            if !in_use.contains(id.as_str()) {
                continue;
            }
            let value = json!({
                "kind": provider.kind,
                "base_url": provider.base_url,
                "key": provider.key,
                "api_key_helper": provider.api_key_helper,
            });
            if previous.providers.get(id) != Some(&value) {
                approvals.push(Approval {
                    kind: "ai_provider",
                    name: id.clone(),
                    detail: format!(
                        "endpoint {}, key {}",
                        provider.base_url.as_deref().unwrap_or("default"),
                        provider.key.as_deref().unwrap_or("none")
                    ),
                });
            }
            next.providers.insert(id.clone(), value);
        }
    }
    // A project layer comes from the repository, which may not be trusted:
    // `[agents.permissions] allow = ["Bash"]` would let its agent run commands
    // without asking. Any newly allowed rule needs the user's consent.
    if matches!(target, Target::Project(_)) && supports(&[Capability::Permissions]) {
        let value = merged
            .agents
            .permissions
            .as_ref()
            .map(|p| serde_json::to_value(p).expect("permissions serialize"));
        let approved_allow: BTreeSet<&str> = previous
            .permissions
            .as_ref()
            .and_then(|v| v["allow"].as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if let Some(perms) = &merged.agents.permissions {
            let added: Vec<&str> = perms
                .allow
                .iter()
                .map(String::as_str)
                .filter(|rule| !approved_allow.contains(rule))
                .collect();
            if !added.is_empty() {
                approvals.push(Approval {
                    kind: "permissions",
                    name: "allow".into(),
                    detail: added.join(", "),
                });
            }
        }
        next.permissions = value;
    }
    (approvals, next)
}

/// Native layout chosen for each agent this plan installs.
pub type PlannedLayouts = Vec<(&'static Adapter, Option<String>)>;

/// Plan, apply, and when the apply installed an agent version whose native
/// layout differs from the one just written, plan and apply once more so a
/// single sync leaves the new version's files in place.
pub fn plan_and_apply(ctx: &mut Context, options: &Options) -> Result<Value, MusterError> {
    let plan = self::plan(ctx, options)?;
    apply_following_layouts(ctx, plan, options)
}

/// Applies `plan`; when it installed an agent version that reads another
/// layout, plans and applies once more so its files land where it reads them.
pub fn apply_following_layouts(
    ctx: &mut Context,
    plan: Plan,
    options: &Options,
) -> Result<Value, MusterError> {
    let before = plan.installing_layouts();
    let result = apply(ctx, plan)?;
    let changed = before.iter().any(|(adapter, versions)| {
        adapters::definitions::layout(adapter).map(|l| l.versions.clone()) != *versions
    });
    if !changed || ctx.dry_run {
        return Ok(result);
    }
    let plan = self::plan(ctx, options)?;
    let mut again = apply(ctx, plan)?;
    merge_results(&mut again, result);
    Ok(again)
}

/// One result for two applies of the same sync: what either applied,
/// installed or changed counts.
fn merge_results(second: &mut Value, first: Value) {
    second["applied"] = Value::Bool(first["applied"] == true || second["applied"] == true);
    second["changes"] = json!(
        first["changes"].as_u64().unwrap_or_default()
            + second["changes"].as_u64().unwrap_or_default()
    );
    let installs = merge_files(&first["installs"], &second["installs"]);
    second["installs"] = installs;
    let files = merge_files(&first["files"], &second["files"]);
    second["files"] = files;
    let mut agents = first["agents"].as_array().cloned().unwrap_or_default();
    for later in second["agents"].as_array().cloned().unwrap_or_default() {
        match agents.iter_mut().find(|a| a["id"] == later["id"]) {
            Some(earlier) => {
                let files = merge_files(&earlier["files"], &later["files"]);
                let changed = files
                    .as_array()
                    .is_some_and(|f| f.iter().any(|f| f["changed"] == true));
                let status = earlier["status"].clone();
                *earlier = later;
                earlier["files"] = files;
                if changed && earlier["status"] == "unchanged" {
                    earlier["status"] = status;
                }
            }
            None => agents.push(later),
        }
    }
    second["agents"] = Value::Array(agents);
}

/// One list of file results from two passes: the later entry for a path wins,
/// unless it is unchanged and the earlier pass changed that file.
fn merge_files(first: &Value, second: &Value) -> Value {
    let mut merged = first.as_array().cloned().unwrap_or_default();
    for later in second.as_array().cloned().unwrap_or_default() {
        let same = later.get("path").and_then(|path| {
            merged
                .iter()
                .position(|item| item.get("path") == Some(path))
        });
        match same {
            Some(i) if later["changed"] != true && merged[i]["changed"] == true => {}
            Some(i) => merged[i] = later,
            None => merged.push(later),
        }
    }
    Value::Array(merged)
}

impl Plan {
    /// The same plan without agent installs: `doctor` installs pinned agents
    /// through its own repair, which backs the old binary up first.
    pub(crate) fn without_agent_installs(mut self) -> Self {
        self.installs.clear();
        self.approvals.retain(|a| a.kind != "agent");
        self
    }

    fn installing_layouts(&self) -> PlannedLayouts {
        self.installs
            .iter()
            .filter_map(|(agent, _)| adapters::find(agent))
            .map(|adapter| {
                (
                    adapter,
                    adapters::definitions::layout(adapter).map(|l| l.versions.clone()),
                )
            })
            .collect()
    }

    /// Every managed file: the adapters that render it, its path and the
    /// contents it has once applied (`None`: removed). Unlike
    /// [`Plan::to_json`] the contents are NOT redacted: they may hold
    /// resolved secrets.
    pub fn rendered(&self) -> impl Iterator<Item = (&[&'static str], &Path, Option<&str>)> {
        self.entries
            .iter()
            .map(|e| (e.agents.as_slice(), e.path.as_path(), e.after.as_deref()))
    }

    pub fn has_changes(&self) -> bool {
        !self.installs.is_empty() || self.entries.iter().any(|e| e.action() != Action::Unchanged)
    }

    /// JSON for CLI/MCP/web. Secret values are always redacted.
    ///
    /// ```json
    /// {"target": "global", "dry_run": true, "applied": false, "generation": 3,
    ///  "changes": 1,
    ///  "agents": [{"id": "claude", "status": "planned|applied|unchanged|failed",
    ///              "files": [{"path", "action": "add|modify|remove|unchanged",
    ///                         "changed", "drift", "private", "diff"}]}],
    ///  "files": [<managed dotfiles, same shape as agent files>],
    ///  "approvals": [{"kind": "hook|mcp_server", "name", "detail"}]}
    /// ```
    /// Last applied generation the plan was computed against.
    /// The layers this plan merged and the fixed precedence (`--explain`).
    pub fn explain(&self) -> Value {
        layer::explain(&self.layers)
    }

    pub fn base_generation(&self) -> Option<u64> {
        self.base.as_ref().map(|(n, _)| *n)
    }

    /// Persist a stat-cache entry when this plan represents a converged Global
    /// run with no pending changes, approvals, or failures.
    pub fn maybe_save_stat_cache(&self, ctx: &Context, json_value: &Value, include_apply: bool) {
        let (Some(generation), Some(started)) = (self.base_generation(), &self.started) else {
            return;
        };
        if !self.cacheable_inputs
            || self.target != Target::Global
            || self.has_changes()
            // Reported until a sync records it, and never after that.
            || self.entries.iter().any(|e| e.drift)
            || !self.approvals.is_empty()
            || self.agents.values().any(Option::is_some)
            || (!include_apply && self.codex_hooks.is_some())
            || self.entries.iter().any(|e| e.before.is_none())
        {
            return;
        }
        let all_diags = ctx.diagnostics();
        let diag_start = self.diag_start.min(all_diags.len());
        let diag_end = self.diag_end.min(all_diags.len()).max(diag_start);
        let plan_diagnostics = all_diags[diag_start..diag_end].to_vec();
        let apply_diagnostics = if include_apply {
            all_diags[diag_end..].to_vec()
        } else {
            Vec::new()
        };
        let targets: Vec<PathBuf> = self.entries.iter().map(|e| e.path.clone()).collect();
        let _ = stat_cache::save(
            ctx,
            generation,
            json_value,
            &plan_diagnostics,
            &apply_diagnostics,
            &targets,
            &self.declared_sources,
            started,
        );
    }

    pub fn to_json(&self, dry_run: bool, applied: bool, generation: Option<u64>) -> Value {
        let mut agents = Vec::new();
        for (id, failure) in &self.agents {
            let files: Vec<Value> = self
                .entries
                .iter()
                .filter(|e| e.agents.contains(id))
                .map(|e| self.file_json(e))
                .collect();
            let changed = files.iter().any(|f| f["changed"] == true);
            let status = match (failure, changed, applied) {
                (Some(_), _, _) => "failed",
                (None, false, _) => "unchanged",
                (None, true, true) => "applied",
                (None, true, false) => "planned",
            };
            let mut agent = json!({ "id": id, "status": status, "files": files });
            if let Some(message) = failure {
                agent["error"] = json!(message);
            }
            agents.push(agent);
        }
        let approvals: Vec<Value> = self
            .approvals
            .iter()
            .map(|a| json!({ "kind": a.kind, "name": a.name, "detail": a.detail }))
            .collect();
        let files: Vec<Value> = self
            .entries
            .iter()
            .filter(|e| e.agents == [dotfiles::OWNER])
            .map(|e| self.file_json(e))
            .collect();
        json!({
            "target": match &self.target {
                Target::Global => json!("global"),
                Target::Project(dir) => json!({ "project": dir }),
            },
            "dry_run": dry_run,
            "applied": applied,
            "generation": generation,
            "changes": self.entries.iter().filter(|e| e.action() != Action::Unchanged).count()
                + self.installs.len(),
            "installs": self.installs.iter().map(|(agent, pin)| json!({
                "agent": agent,
                "version": pin.version,
                "action": "install",
            })).collect::<Vec<_>>(),
            "agents": agents,
            "files": files,
            "approvals": approvals,
            "skipped_skills": self.skipped_skills,
            "disabled": self.disabled,
        })
    }

    fn file_json(&self, entry: &Entry) -> Value {
        let action = entry.action();
        let diff = if action == Action::Unchanged {
            String::new()
        } else {
            let redact = |text: &Option<String>| {
                text.as_deref()
                    .map(|t| redact(t, &self.secrets))
                    .unwrap_or_default()
            };
            let path = entry.path.display().to_string();
            // A private file never shows lines: not its context, not its additions.
            if entry.private {
                diff::private_placeholder(entry.before.as_deref(), entry.after.as_deref(), &path)
            } else {
                diff::unified(&redact(&entry.before), &redact(&entry.after), &path, false)
            }
        };
        json!({
            "path": entry.path,
            "action": action,
            "changed": action != Action::Unchanged,
            "drift": entry.drift,
            "private": entry.private,
            "diff": diff,
        })
    }
}

/// Finish an interrupted application before planning another mutation. Callers
/// hold the mutation lock. Read-only commands leave recovery for a later sync.
pub(crate) fn recover(ctx: &Context) -> Result<(), MusterError> {
    if !ctx.dry_run {
        store::recovery::recover(&ctx.state_dir)?;
    }
    Ok(())
}

/// Whether a previous application stopped half-way (`recover` finishes it).
pub(crate) fn interrupted(state_dir: &std::path::Path) -> bool {
    store::recovery::interrupted(state_dir)
}

/// How long one sync may spend on the file copies of old generations.
#[cfg(all(feature = "native", unix))]
const SHARING_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

/// Replace some of the file copies old generations hold with links to one shared
/// file. Only under the mutation lock; it never fails the command.
#[cfg(all(feature = "native", unix))]
pub(crate) fn share_generation_files(ctx: &Context) {
    if ctx.dry_run || ctx.read_only || !crate::lock::held_by_this_thread() {
        return;
    }
    for note in store::share::run(&ctx.state_dir, SHARING_BUDGET) {
        ctx.detail(&note);
    }
}

/// Apply a plan: approvals, backups, atomic writes, ownership records and a
/// new generation. With `--dry-run` this only reports the plan. Returns the
/// plan JSON with `applied`/`generation` filled in.
pub fn apply(ctx: &mut Context, mut plan: Plan) -> Result<Value, MusterError> {
    #[cfg(feature = "native")]
    {
        ctx.repeated = None;
    }
    if ctx.dry_run {
        let out = plan.to_json(true, false, plan.base_generation());
        plan.maybe_save_stat_cache(ctx, &out, false);
        return Ok(out);
    }
    let unattended = !ctx.is_tty && !ctx.yes;
    if !plan.approvals.is_empty()
        && (!unattended || plan.approvals.iter().any(|a| a.kind != "agent"))
    {
        let list: Vec<String> = plan
            .approvals
            .iter()
            .map(|a| format!("{} `{}` ({})", a.kind.replace('_', " "), a.name, a.detail))
            .collect();
        ctx.confirm_approval(
            &format!(
                "Install new or changed code that runs on this machine: {}",
                list.join(", ")
            ),
            "Ask the user to run `muster sync` in a terminal or approve in `muster ui`.",
        )?;
    }

    if unattended {
        if !plan.installs.is_empty() {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "agent_approval_needed",
                "agent installs need approval; current binaries were left alone (run sync --yes to approve)",
            ));
        }
        // Configuration and verified skills still converge without installing code.
        plan.installs.clear();
    } else {
        for (agent, pin) in &plan.installs {
            ctx.progress(&format!("Installing {agent} {}", pin.version));
            match installer::install(agent, pin, &plan.bin_dir, false) {
                Ok(_) => {
                    let identity = installer::approval_identity(agent, pin)
                        .unwrap_or_else(|| pin.version.clone());
                    plan.approved.agents.insert(agent.clone(), identity);
                }
                Err(error) => {
                    ctx.diag(Diagnostic::error(
                        "agent_install_failed",
                        format!("{agent}: {error}"),
                    ));
                    ctx.mark_failed();
                }
            }
        }
    }

    let key = plan.target.key();
    let base_state = plan
        .base
        .as_ref()
        .map(|(_, s)| s.clone())
        .unwrap_or_default();
    let mut next = base_state.clone();
    next.approved.insert(key.clone(), plan.approved.clone());
    for entry in &plan.entries {
        set_record(&mut next, &key, entry);
    }
    // Nothing to write: trust Codex hooks now (a retry after Codex was
    // missing) and keep Codex's config.toml write in the record.
    let mut trusted = false;
    if !plan.has_changes()
        && next.approved == base_state.approved
        && records_match(&next.files, &base_state.files)
    {
        trusted = true;
        if let Some(config) = trust_codex_hooks(ctx, &plan) {
            refresh_record(&mut next, &config);
        }
        if records_match(&next.files, &base_state.files) {
            let out = plan.to_json(false, false, plan.base_generation());
            plan.maybe_save_stat_cache(ctx, &out, true);
            return Ok(out);
        }
    }

    // Roots never pruned when a whole file's emptied directories are removed.
    let mut keep: Vec<PathBuf> = match Roots::from_env() {
        Ok(roots) => vec![roots.home, roots.xdg_config],
        Err(_) => Vec::new(),
    };
    if let Target::Project(dir) = &plan.target {
        keep.push(dir.clone());
    }
    let confine = match &plan.target {
        Target::Project(dir) => Some(dir.as_path()),
        Target::Global => None,
    };
    let mut pending = Applying::begin(&ctx.state_dir, &key, &plan.approved)?;
    let mut failed: BTreeSet<&'static str> = BTreeSet::new();
    let mut batch = batch::Batch::new(confine);
    for (index, entry) in plan.entries.iter().enumerate() {
        batch.prepare(&mut pending, &plan.entries, index, &next, &failed)?;
        let path = entry.path.to_string_lossy();
        let mut refreshed = None;
        if !entry.agents.iter().any(|a| failed.contains(a)) {
            match shared_files::refreshed(entry, base_state.files.get(path.as_ref())) {
                Ok(entry) => refreshed = entry,
                Err(err) => {
                    fail(ctx, &mut plan.agents, &mut failed, entry, &err);
                    restore_record(&mut next, &base_state, entry);
                    continue;
                }
            }
        }
        if let Some(Entry {
            after: Some(text), ..
        }) = &refreshed
        {
            if let Some(record) = next.files.get_mut(path.as_ref()) {
                record.set_contents(text.clone());
            }
        }
        // A planned change is written also when the agent just made it: writing
        // is what closes the file to other users.
        let planned_change = refreshed.is_some();
        let entry = refreshed.as_ref().unwrap_or(entry);
        let record = next.files.get(path.as_ref());
        if entry.action() == Action::Unchanged && !planned_change {
            if record != base_state.files.get(path.as_ref()) {
                let change = pending.stage(index, &entry.path, Effect::RecordOnly, record, None)?;
                interrupt_sync("staged");
                change.ready()?;
                interrupt_sync("ready");
                change.complete()?;
                interrupt_sync("done");
            }
            continue;
        }
        if entry.agents.iter().any(|a| failed.contains(a)) {
            restore_record(&mut next, &base_state, entry);
            if let Some(change) = batch.take(index) {
                batch.cancel(&change, &entry.path)?;
            }
            continue;
        }
        let mut staged = batch.take(index);
        let result = (|| {
            check_symlinks(&entry.path, confine)?;
            if let (Some(change), Some(after)) = (&staged, &entry.after) {
                return write_file_with_permissions(
                    &entry.path,
                    after,
                    entry.private,
                    entry.executable,
                    confine,
                    None,
                    Some(change),
                    true,
                );
            }
            let effect = if entry.after.is_some() {
                Effect::replace(&entry.path)?
            } else {
                Effect::remove(&entry.path)?
            };
            let change = staged.insert(pending.stage(
                index,
                &entry.path,
                effect,
                record,
                entry.before.as_deref(),
            )?);
            interrupt_sync("staged");
            match &entry.after {
                Some(after) => write_file_with_permissions(
                    &entry.path,
                    after,
                    entry.private,
                    entry.executable,
                    confine,
                    entry
                        .dotfile_mode
                        .as_ref()
                        .filter(|mode| mode.changed && entry.before == entry.after)
                        .map(|mode| mode.permissions.clone()),
                    Some(change),
                    false,
                ),
                None => {
                    change.ready()?;
                    interrupt_sync("ready");
                    crate::platform::fs::remove_file(&entry.path)
                        .map_err(|e| io_error(&entry.path, e))?;
                    // Whole files (skills) leave no empty skill directories.
                    if entry.format == FileFormat::Text {
                        remove_empty_parents(&entry.path, &keep);
                    }
                    Ok(Written::File)
                }
            }
        })();
        if let Some(change) = staged {
            if result.is_ok() {
                change.complete()?;
                interrupt_sync("done");
            } else {
                batch.cancel(&change, &entry.path)?;
            }
        }
        match result {
            Ok(written) => report_replaced_symlink(ctx, entry, &written),
            Err(err) => {
                fail(ctx, &mut plan.agents, &mut failed, entry, &err);
                restore_record(&mut next, &base_state, entry);
            }
        }
    }
    // Codex records hook trust in the config.toml Muster just wrote; keep
    // that in the record so the next sync does not report it as drift.
    if !trusted {
        if let Some(config) = trust_codex_hooks(ctx, &plan) {
            refresh_record(&mut next, &config);
        }
    }
    interrupt_sync("before-commit");
    let (generation, metadata) = pending.commit(&next)?;
    if plan.target == Target::Global {
        // The generation now records them; a stale copy must not outlive it.
        if let Err(error) = store::prune_preapproved(&ctx.state_dir, &plan.approved) {
            ctx.detail(&format!("could not prune pre-approvals: {error}"));
        }
    }
    ctx.progress(&format!("Applied generation {generation}"));
    let out = plan.to_json(false, true, Some(generation));
    #[cfg(feature = "native")]
    if failed.is_empty() {
        ctx.repeated = plan.repeated(ctx, generation, metadata);
    }
    Ok(out)
}

/// Saves the answer the last [`apply`] left true (see [`repeat`]).
#[cfg(feature = "native")]
pub(crate) fn save_repeated(ctx: &mut Context) {
    let repeated = ctx.repeated.take();
    interrupt_sync("before-cache-save");
    if let Some(repeated) = repeated.filter(|_| !ctx.failed()) {
        repeated.save(ctx);
    }
}

fn report_replaced_symlink(ctx: &mut Context, entry: &Entry, written: &Written) {
    let Written::ReplacedSymlink { target } = written else {
        return;
    };
    ctx.diag(
        Diagnostic::new(
            Severity::Warning,
            "symlink_replaced",
            format!(
                "{} was a symlink to {}; Muster replaced it with a regular file it manages (the target was not modified). If a dotfiles manager (chezmoi, stow, yadm) owns this path, stop managing it there.",
                entry.path.display(),
                target.display(),
            ),
        )
        .with_path(entry.path.display().to_string()),
    );
}

/// Report that `entry` could not be written, for each of its agents.
fn fail(
    ctx: &mut Context,
    agents: &mut BTreeMap<&'static str, Option<String>>,
    failed: &mut BTreeSet<&'static str>,
    entry: &Entry,
    err: &MusterError,
) {
    for agent in &entry.agents {
        failed.insert(agent);
        ctx.diag(adapter_failure(agent, agent, &err.to_string()));
        agents.insert(agent, Some(err.to_string()));
    }
}

/// Record `path`'s current contents when Muster manages it.
fn refresh_record(next: &mut State, path: &Path) {
    if let Some(record) = next.files.get_mut(&path.display().to_string()) {
        if let Ok(text) = crate::platform::fs::read_to_string(path) {
            record.set_contents(text);
        }
    }
}

/// After approved hooks reach Codex's `hooks.json`, have Codex trust them
/// (it skips untrusted hooks). Warnings only; the files are already written.
/// Returns Codex's `config.toml` when Codex rewrote it.
fn trust_codex_hooks(ctx: &mut Context, plan: &Plan) -> Option<PathBuf> {
    let trust = plan.codex_hooks.as_ref()?;
    if plan
        .agents
        .get(adapters::codex::ADAPTER.id)
        .is_none_or(Option::is_some)
    {
        return None;
    }
    // The adapter writes under ~/.codex, so Codex is asked about that home.
    let codex_home = Roots::from_env().ok()?.home.join(".codex");
    let outcome = adapters::codex_trust::ensure(trust, &codex_home, &plan.bin_dir, &ctx.state_dir);
    for diagnostic in outcome.diagnostics {
        ctx.diag(diagnostic);
    }
    outcome.wrote_config.then(|| codex_home.join("config.toml"))
}

fn set_record(state: &mut State, key: &str, entry: &Entry) {
    let path = entry.path.display().to_string();
    match (&entry.after, entry.managed) {
        (Some(after), true) => {
            if let Some(existing) = state.files.get_mut(&path) {
                if existing.matches_str(after) {
                    existing.agent = entry.agents[0].to_string();
                    existing.target = key.to_string();
                    existing.format = entry.format;
                    existing.owned = entry.owned.clone();
                    existing.private = entry.private;
                    existing.created = entry.created;
                    existing.executable = entry.executable;
                    return;
                }
            }
            state.files.insert(
                path,
                Record::eager(
                    entry.agents[0].to_string(),
                    key.to_string(),
                    entry.format,
                    entry.owned.clone(),
                    entry.private,
                    entry.created,
                    entry.executable,
                    after.clone(),
                ),
            );
        }
        _ => {
            state.files.remove(&path);
        }
    }
}

fn restore_record(next: &mut State, base: &State, entry: &Entry) {
    let path = entry.path.display().to_string();
    match base.files.get(&path) {
        Some(record) => next.files.insert(path, record.clone()),
        None => next.files.remove(&path),
    };
}

fn interrupt_sync(point: &str) {
    // `<point>:<from>:<to>`: an agent saves its own file at this moment.
    #[cfg(debug_assertions)]
    if let Some((from, to)) = crate::platform::env::var("MUSTER_TEST_SYNC_SAVE")
        .ok()
        .as_deref()
        .and_then(|save| save.strip_prefix(point)?.strip_prefix(':')?.split_once(':'))
    {
        let _ = crate::platform::fs::rename(from, to);
    }
    #[cfg(debug_assertions)]
    if let Ok(wanted) = crate::platform::env::var("MUSTER_TEST_SYNC_CRASH") {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(1);
        // The name of a point, or `#7` for the seventh point of any name.
        let step = STEP.fetch_add(1, Ordering::SeqCst);
        if wanted == point || wanted == format!("#{step}") {
            std::process::exit(86);
        }
    }
    // `<point>:<file>`: create the file and wait until the test removes it.
    #[cfg(debug_assertions)]
    if let Some(marker) = crate::platform::env::var("MUSTER_TEST_SYNC_PAUSE")
        .ok()
        .as_deref()
        .and_then(|pause| pause.strip_prefix(point)?.strip_prefix(':'))
    {
        let _ = crate::platform::fs::write(marker, "");
        for _ in 0..12_000 {
            if !crate::platform::exists(Path::new(marker)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    let _ = point;
}

/// Metadata of every generation (for history views); no file contents.
pub fn generations(state_dir: &std::path::Path) -> Result<Vec<Value>, MusterError> {
    store::summaries(state_dir)
}

/// The newest `limit` generations numbered below `before`; see [`store::page`].
pub(crate) fn generation_page(
    state_dir: &std::path::Path,
    limit: usize,
    before: Option<u64>,
) -> Result<(Vec<Value>, usize, Option<u64>), MusterError> {
    store::page(state_dir, limit, before)
}

/// Restore the exact managed files of generation `n`; recorded as a new
/// generation. Files Muster created after `n` are removed; files it only
/// adopted later are left as they are.
pub fn rollback(ctx: &mut Context, n: u64) -> Result<Value, MusterError> {
    recover(ctx)?;
    let wanted = store::load(&ctx.state_dir, n)?;
    let note = "Rollback restores managed files; agent binaries are not downgraded.";
    ctx.diag(Diagnostic::new(
        Severity::Info,
        "rollback_agents_unchanged",
        note,
    ));
    let current = store::latest(&ctx.state_dir)?
        .map(|(_, s)| s)
        .unwrap_or_default();

    let mut actions: Vec<(PathBuf, Option<String>, Option<&Record>, Action)> = Vec::new();
    for (path, record) in &wanted.files {
        let path = PathBuf::from(path);
        check_symlinks(
            &path,
            (record.target != "global").then(|| Path::new(&record.target)),
        )?;
        let before = read_optional(&path)?;
        let action = match &before {
            None => Action::Add,
            Some(text) if *text == record.contents => Action::Unchanged,
            Some(_) => Action::Modify,
        };
        actions.push((path, before, Some(record), action));
    }
    for (path, record) in &current.files {
        if wanted.files.contains_key(path) {
            continue;
        }
        let path = PathBuf::from(path);
        check_symlinks(
            &path,
            (record.target != "global").then(|| Path::new(&record.target)),
        )?;
        let before = read_optional(&path)?;
        if record.created && before.is_some() {
            actions.push((path, before, None, Action::Remove));
        } else {
            ctx.diag(
                Diagnostic::new(
                    Severity::Info,
                    "rollback_kept",
                    format!(
                        "{} was not managed in generation {n} and existed before Muster; left as is",
                        path.display()
                    ),
                )
                .with_path(path.display().to_string()),
            );
        }
    }
    let files_json = |actions: &[(PathBuf, Option<String>, Option<&Record>, Action)]| {
        actions
            .iter()
            .map(|(path, _, _, action)| json!({ "path": path, "action": action }))
            .collect::<Vec<_>>()
    };
    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "rollback_to": n,
            "note": note,
            "generation": null,
            "files": files_json(&actions),
        }));
    }
    ctx.confirm(&format!("Restore the managed files of generation {n}"))?;

    let mut pending = store::begin(&ctx.state_dir)?;
    for (path, before, record, action) in &actions {
        if *action == Action::Unchanged {
            continue;
        }
        if let Some(before) = before {
            pending.backup(path, before)?;
        }
        match record {
            Some(record) => {
                let confine = (record.target != "global").then(|| Path::new(&record.target));
                let _ = write_file(
                    path,
                    &record.contents,
                    record.private,
                    record.executable,
                    confine,
                )?;
            }
            None => crate::platform::fs::remove_file(path).map_err(|e| io_error(path, e))?,
        }
    }
    let (generation, _) = pending.commit("rollback", Some(n), &wanted)?;
    Ok(json!({
        "dry_run": false,
        "rollback_to": n,
        "note": note,
        "generation": generation,
        "files": files_json(&actions),
    }))
}

// ---------------------------------------------------------------------------
// Helpers shared with `muster agents`
// ---------------------------------------------------------------------------

/// Adapters to apply: `[agents] enabled`, else every stable adapter.
pub fn enabled_adapters(
    agents: Option<&AgentsConfig>,
) -> Result<Vec<&'static Adapter>, MusterError> {
    let Some(declared) = agents.and_then(|a| a.enabled.as_ref()) else {
        return Ok(adapters::default_enabled()
            .into_iter()
            .filter_map(adapters::find)
            .collect());
    };
    let mut out = Vec::new();
    for id in declared {
        let adapter = adapters::find(id).ok_or_else(|| MusterError::InvalidConfig {
            message: format!("unknown agent `{id}` in agents.enabled"),
            path: Some(format!("{}: agents.enabled", manifest::FILE_NAME)),
        })?;
        if adapter.available() {
            out.push(adapter);
        }
    }
    Ok(out)
}

fn shared_project_mcp_readers(enabled: &[&Adapter], selected: &[&Adapter]) -> Vec<&'static str> {
    let mut readers: Vec<_> = enabled
        .iter()
        .chain(selected)
        .filter(|adapter| adapter.reads_shared_project_mcp())
        .map(|adapter| adapter.id)
        .collect();
    readers.sort_unstable();
    readers.dedup();
    readers
}

fn single_adapter(id: &str) -> Result<&'static Adapter, MusterError> {
    let adapter = adapters::find(id).ok_or_else(|| {
        adapters::unknown_agent_error_for(
            id,
            format!("unknown agent `{id}`; run `muster agents` to list adapters"),
        )
    })?;
    if !adapter.available() {
        return Err(MusterError::Unavailable(format!(
            "the {} adapter is experimental and not available yet",
            adapter.name
        )));
    }
    Ok(adapter)
}

/// Filesystem roots managed paths are relative to.
#[derive(PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Roots {
    home: PathBuf,
    xdg_config: PathBuf,
}

impl Roots {
    pub fn from_env() -> Result<Self, MusterError> {
        let var = |name: &str| {
            crate::platform::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let home = var("HOME").ok_or_else(|| MusterError::Operational("HOME is not set".into()))?;
        let xdg_config = var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        Ok(Self { home, xdg_config })
    }

    /// User-scope path of a managed file.
    pub fn resolve(&self, file: &ManagedFile) -> PathBuf {
        self.base(file.base).join(file.native_path())
    }

    /// Path of `base` (user home or `$XDG_CONFIG_HOME`), where user-scope
    /// managed files live.
    pub fn base(&self, base: Base) -> &Path {
        match base {
            Base::Home => &self.home,
            Base::XdgConfig => &self.xdg_config,
        }
    }

    /// Path of `file` for `target`; `None` when the agent has no
    /// project-scoped equivalent.
    fn locate(&self, file: &ManagedFile, target: &Target) -> Option<PathBuf> {
        match target {
            Target::Global => Some(self.resolve(file)),
            Target::Project(dir) => file.native_project().map(|p| dir.join(p)),
        }
    }
}

/// Managed files that held resolved secrets as of the last generation (they
/// must stay 0600). Used by `doctor`.
pub fn private_files(state_dir: &Path) -> Result<Vec<PathBuf>, MusterError> {
    Ok(store::latest_lazy(state_dir)?
        .map(|(_, state)| {
            state
                .files
                .into_iter()
                .filter(|(_, record)| record.private)
                .map(|(path, _)| PathBuf::from(path))
                .collect()
        })
        .unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------

fn adapter_failure(id: &str, name: &str, message: &str) -> Diagnostic {
    Diagnostic::error(
        "adapter_failed",
        format!("{name} ({id}) adapter failed: {message}"),
    )
    .with_path(id)
}

/// Every textual form a secret can take once an adapter serializes it: the
/// raw value plus its JSON, TOML basic-string and YAML (double- and
/// single-quoted) escapes. Longest first so overlapping forms redact cleanly.
fn secret_forms(value: &str) -> Vec<String> {
    if value.is_empty() {
        return Vec::new();
    }
    let json = serde_json::to_string(value).expect("a string serializes");
    let json = json[1..json.len() - 1].to_owned();
    let mut json_ascii = String::new();
    for c in json.chars() {
        if c.is_ascii() {
            json_ascii.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                json_ascii.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    let (mut toml, mut yaml) = (String::new(), String::new());
    for c in value.chars() {
        match c {
            '\\' => {
                toml.push_str("\\\\");
                yaml.push_str("\\\\");
            }
            '"' => {
                toml.push_str("\\\"");
                yaml.push_str("\\\"");
            }
            '\n' => {
                toml.push_str("\\n");
                yaml.push_str("\\n");
            }
            '\t' => {
                toml.push_str("\\t");
                yaml.push_str("\\t");
            }
            '\r' => {
                toml.push_str("\\r");
                yaml.push_str("\\r");
            }
            '\u{8}' => {
                toml.push_str("\\b");
                yaml.push_str("\\b");
            }
            '\u{c}' => {
                toml.push_str("\\f");
                yaml.push_str("\\f");
            }
            c if c.is_control() => {
                toml.push_str(&format!("\\u{:04X}", c as u32));
                yaml.push_str(&format!("\\x{:02X}", c as u32 & 0xff));
            }
            c => {
                toml.push(c);
                yaml.push(c);
            }
        }
    }
    let mut forms = vec![
        value.to_owned(),
        json,
        json_ascii,
        toml,
        yaml,
        value.replace('\'', "''"),
    ];
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    forms.dedup();
    forms.retain(|f| !f.is_empty());
    forms
}

struct SecretMatcher {
    set: Option<regex::RegexSet>,
}

impl SecretMatcher {
    fn new(secrets: &BTreeMap<String, SecretValue>) -> Self {
        let mut patterns = Vec::new();
        for secret in secrets.values() {
            for form in secret_forms(secret.expose()) {
                patterns.push(regex::escape(&form));
            }
        }
        let set = if patterns.is_empty() {
            None
        } else {
            regex::RegexSet::new(&patterns).ok()
        };
        Self { set }
    }

    fn is_empty(&self) -> bool {
        self.set.is_none()
    }

    fn is_match(&self, text: &str) -> bool {
        self.set.as_ref().is_some_and(|set| set.is_match(text))
    }
}

fn records_match(a: &BTreeMap<String, Record>, b: &BTreeMap<String, Record>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, ra)| {
        b.get(k).is_some_and(|rb| {
            ra.agent == rb.agent
                && ra.target == rb.target
                && ra.format == rb.format
                && ra.owned == rb.owned
                && ra.private == rb.private
                && ra.created == rb.created
                && ra.executable == rb.executable
                && ra.byte_len == rb.byte_len
                && match (&ra.sha256, &rb.sha256) {
                    (Some(sa), Some(sb)) => sa == sb,
                    _ => ra.load_contents().ok() == rb.load_contents().ok(),
                }
        })
    })
}

fn redact(text: &str, secrets: &BTreeMap<String, SecretValue>) -> String {
    let mut out = text.to_string();
    for (reference, secret) in secrets {
        for form in secret_forms(secret.expose()) {
            out = out.replace(&form, &format!("<redacted:{reference}>"));
        }
    }
    out
}

/// Resolve secrets written by adapters. Runtime stdio bindings are resolved by
/// the wrapper after it checks the agent's policy at server launch.
/// An AI provider key that fails gets no diagnostic here: the adapter reports
/// the unresolved reference.
fn resolve_secrets(
    ctx: &mut Context,
    mcp: &BTreeMap<String, McpServer>,
    ai_keys: &[&str],
) -> (BTreeMap<String, SecretValue>, Asked) {
    let mut uses = Vec::new();
    for (name, server) in mcp {
        if server.uses_runtime_secrets() {
            continue;
        }
        for (key, value) in server.env.iter().chain(&server.headers) {
            for reference in adapters::secret_references(value) {
                uses.push((name, key, reference));
            }
        }
    }
    let references = uses.iter().map(|(_, _, reference)| reference.as_str());
    let results = Providers::new(&ctx.config_dir, &ctx.state_dir)
        .resolve_all(references.chain(ai_keys.iter().copied()));
    let mut resolved = BTreeMap::new();
    let mut asked = Asked::new();
    for (reference, result) in results {
        let outcome = result.map(|secret| {
            resolved.insert(reference.clone(), secret);
        });
        asked.insert(reference, outcome);
    }
    // A failed reference is reported once, where the manifest first uses it.
    let mut reported = BTreeSet::new();
    for (name, key, reference) in &uses {
        if let Some(Err(err)) = asked.get(reference) {
            if reported.insert(reference) {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Warning,
                        err.code(),
                        format!("MCP server `{name}` key `{key}`: {err}"),
                    )
                    .with_path(format!("{}: mcp.{name}", manifest::FILE_NAME)),
                );
            }
        }
    }
    (resolved, asked)
}

/// Whether `skip_instructions` turns instructions off for this agent here.
fn skips_instructions(merged: &layer::Merged, target: &Target, agent: &str) -> bool {
    matches!(target, Target::Global)
        && merged
            .agents
            .skip_instructions
            .as_ref()
            .is_some_and(|ids| ids.iter().any(|id| id == agent))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Skill,
    Subagent,
}

/// Names of the skills or subagents Muster installed for `target` last time,
/// from the owned files under each agent's skills or subagents directory: a
/// skill is the first directory below it, a subagent the stem of a file
/// directly inside it.
fn installed_items(
    records: &BTreeMap<String, Record>,
    key: &str,
    target: &Target,
    roots: &Roots,
    kind: Kind,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let builtins = (kind == Kind::Skill).then(crate::skills::builtin::builtin_skills);
    for (path, record) in records {
        if record.target != key {
            continue;
        }
        let Some(adapter) = adapters::find(&record.agent) else {
            continue;
        };
        let context = adapter.context_roots();
        let dir = match (target, kind) {
            (Target::Global, Kind::Skill) => Some(roots.base(context.base).join(context.skills)),
            (Target::Global, Kind::Subagent) => context
                .subagents
                .map(|dir| roots.base(context.base).join(dir)),
            (Target::Project(project), Kind::Skill) => Some(project.join(context.project_skills)),
            (Target::Project(project), Kind::Subagent) => {
                context.project_subagents.map(|dir| project.join(dir))
            }
        };
        let Some(relative) = dir.and_then(|dir| Path::new(path).strip_prefix(dir).ok()) else {
            continue;
        };
        let parts: Vec<_> = relative.components().collect();
        let name = match (kind, parts.as_slice()) {
            (Kind::Skill, [name, rest @ ..]) if !rest.is_empty() => {
                let name = name.as_os_str().to_str();
                // A built-in's own copy is not an installed own skill.
                let file = rest
                    .iter()
                    .filter_map(|c| c.as_os_str().to_str())
                    .collect::<Vec<_>>()
                    .join("/");
                let builtin = name.is_some_and(|name| {
                    builtins
                        .as_ref()
                        .and_then(|b| b.get(name))
                        .and_then(|files| files.get(&file))
                        .is_some_and(|b| record.matches_str(b))
                });
                name.filter(|_| !builtin)
            }
            (Kind::Subagent, [_]) => relative.file_stem().and_then(|s| s.to_str()),
            _ => None,
        };
        if let Some(name) = name {
            names.insert(name.to_string());
        }
    }
    names
}

/// Canonical AGENTS.md text. A declared but missing source is a warning
/// (the instructions installed last time are kept); an absent default
/// source is silent.
fn read_instructions(
    ctx: &mut Context,
    merged: &layer::Merged,
) -> Result<Option<String>, MusterError> {
    let (path, declared) = merged.instructions_path()?;
    match read_optional(&path)? {
        Some(text) => Ok(Some(text)),
        None => {
            if declared {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Warning,
                        "instructions_missing",
                        format!(
                            "instructions source {} does not exist; the installed instructions were kept unchanged",
                            path.display()
                        ),
                    )
                    .with_path(path.display().to_string()),
                );
            }
            Ok(None)
        }
    }
}

const BUILTIN_MCP_NAME: &str = "muster";

fn builtin_mcp_command() -> Result<String, MusterError> {
    let exe = crate::platform::env::current_exe()
        .map_err(|e| MusterError::Operational(format!("locate running Muster executable: {e}")))?;
    if crate::providers::cli::find_on_path(BUILTIN_MCP_NAME)
        .is_some_and(|path| same_file::is_same_file(&path, &exe).unwrap_or(false))
    {
        return Ok(BUILTIN_MCP_NAME.into());
    }
    exe.into_os_string()
        .into_string()
        .map_err(|_| MusterError::Operational("Muster executable path is not valid UTF-8".into()))
}

/// `command`, unless `current` (the adapter's files) already starts this very
/// executable by its full path: a timer and a terminal with another `PATH`
/// would otherwise rewrite each other's files for ever. Only that path is kept.
/// It names the binary that is running, while a bare `muster` that this `PATH`
/// does not resolve to it could start anything.
fn kept_builtin_mcp_command<'a>(
    adapter: &Adapter,
    current: &Current,
    command: &'a str,
    project: bool,
) -> Cow<'a, str> {
    if command == BUILTIN_MCP_NAME {
        if let Some(exe) = crate::platform::env::current_exe()
            .ok()
            .and_then(|exe| exe.into_os_string().into_string().ok())
            .filter(|exe| effective::starts_builtin_mcp(adapter, current, exe, project))
        {
            return Cow::Owned(exe);
        }
    }
    Cow::Borrowed(command)
}

fn builtin_mcp_server(command: &str, agent: &str) -> McpServer {
    McpServer {
        command: Some(command.to_owned()),
        args: vec!["mcp".into(), "--agent".into(), agent.into()],
        ..McpServer::default()
    }
}

/// Names of the skills, subagents and MCP servers in user scope (the
/// global merge). Names are listed without validation or diagnostics: the
/// `toggle_unknown_item` warning for a project run only asks whether an
/// inherited toggle names something that exists in either scope.
fn user_scope_names(merged: &layer::Merged) -> BTreeSet<(&'static str, String)> {
    let mut names = BTreeSet::from([("mcp", BUILTIN_MCP_NAME.into())]);
    for name in crate::skills::builtin::builtin_skills().keys() {
        names.insert(("skill", name.clone()));
    }
    if let Ok(Some(dir)) = merged.skills_path() {
        for entry in crate::platform::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    if !crate::skills::is_ignored_skill_name(name, true) {
                        names.insert(("skill", name.to_string()));
                    }
                }
            }
        }
    }
    if let Ok(Some(dir)) = merged.subagents_path() {
        for entry in crate::platform::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                    if !name.starts_with('.') {
                        names.insert(("subagent", name.to_string()));
                    }
                }
            }
        }
    }
    for name in merged.mcp.keys() {
        names.insert(("mcp", name.clone()));
    }
    names
}

/// Files of every skill under `[agents.skills] source`: one subdirectory per
/// skill, regular files only (any depth), keyed by `/`-separated relative path.
fn read_skills(
    ctx: &mut Context,
    merged: &layer::Merged,
    target: &Target,
    installed: &BTreeSet<String>,
) -> Result<(adapters::Skills, Vec<String>), MusterError> {
    let (mut skills, skipped) = read_user_skills(ctx, merged, installed)?;
    if matches!(target, Target::Global) {
        // Built-ins are trusted (embedded); a user skill of the same name wins.
        for (name, files) in crate::skills::builtin::builtin_skills() {
            if !skills.contains_key(&name) && !skipped.contains(&name) {
                skills.insert(name, files);
            }
        }
    }
    Ok((skills, skipped))
}

pub fn stitch_skill_append(base: &str, append: &str) -> String {
    let base = base.trim_end();
    let append = append.trim();
    if append.is_empty() {
        if base.is_empty() {
            String::new()
        } else {
            format!("{base}\n")
        }
    } else if base.is_empty() {
        format!("{append}\n")
    } else {
        format!("{base}\n\n---\n\n{append}\n")
    }
}

/// `installed`: skill names Muster installed for this target last time; when
/// the declared folder is missing, the own (pinned) ones among them are kept.
fn read_user_skills(
    ctx: &mut Context,
    merged: &layer::Merged,
    installed: &BTreeSet<String>,
) -> Result<(adapters::Skills, Vec<String>), MusterError> {
    let mut skills = adapters::Skills::new();
    let mut skipped = Vec::new();
    let lock = crate::skills::lock::SkillsLock::load(&ctx.config_dir)?;
    let Some(dir) = merged.skills_path()? else {
        return Ok((skills, skipped));
    };
    let entries = match crate::platform::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "skills_missing",
                    format!(
                        "skills source {} does not exist; the installed skills were kept unchanged",
                        dir.display()
                    ),
                )
                .with_path(dir.display().to_string()),
            );
            // Every installed own skill has a pin: keep each one as if it
            // were unreadable, so a built-in of the same name cannot replace it.
            skipped.extend(
                lock.skills
                    .iter()
                    .filter(|entry| installed.contains(&entry.name))
                    .map(|entry| entry.name.clone()),
            );
            skipped.sort();
            return Ok((skills, skipped));
        }
        Err(e) => return Err(io_error(&dir, e)),
    };
    let mut skill_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io_error(&dir, e))?;
        let file_type = entry.file_type().map_err(|e| io_error(&entry.path(), e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !file_type.is_dir() || crate::skills::is_ignored_skill_name(&name, true) {
            continue;
        }
        skill_dirs.push((name, entry.path()));
    }
    skill_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let lock_by_name: std::collections::HashMap<&str, &crate::skills::lock::LockEntry> = lock
        .skills
        .iter()
        .map(|entry| (entry.name.as_str(), entry))
        .collect();

    enum SkillOutcome {
        Empty,
        Skipped(String, Vec<Diagnostic>),
        Invalid(Vec<Diagnostic>),
        Ok(String, BTreeMap<String, String>),
    }

    let process_one = |(name, path): &(String, PathBuf)| -> Result<SkillOutcome, MusterError> {
        let mut files = match crate::skills::read_skill_files(path) {
            Ok(files) => files,
            Err(error) => {
                let diag = Diagnostic::new(
                    Severity::Warning,
                    "skill_unreadable",
                    format!("skill `{name}` could not be read: {error}; skipped, keeping the previously installed copy"),
                )
                .with_path(path.display().to_string());
                return Ok(SkillOutcome::Skipped(name.clone(), vec![diag]));
            }
        };
        if files.is_empty() {
            return Ok(SkillOutcome::Empty);
        }
        let mut diags = Vec::new();
        let valid = validate_skill_files(name, &files, path, &mut diags);
        let hash = crate::skills::content_hash(&files);
        let pin = lock_by_name.get(name.as_str()).copied();
        let reason = match pin {
            None => Some(("skill_unreviewed", "has no pin in skills.lock")),
            Some(pin) if pin.content_hash != hash => Some((
                "skill_verification_failed",
                "does not match its pin in skills.lock",
            )),
            Some(_) => None,
        };
        if let Some((code, reason)) = reason {
            let hint = if code == "skill_verification_failed" && pin.is_some_and(|p| p.is_local()) {
                format!("; review it and run `muster skill pin {name}`")
            } else {
                String::new()
            };
            diags.push(
                Diagnostic::new(
                    Severity::Warning,
                    code,
                    format!(
                        "skill `{name}` {reason}; skipped, keeping the previously installed copy{hint}"
                    ),
                )
                .with_path(path.display().to_string()),
            );
            return Ok(SkillOutcome::Skipped(name.clone(), diags));
        }
        if !valid {
            return Ok(SkillOutcome::Invalid(diags));
        }
        // Overlays go on after the pin check so upstream hashes stay clean.
        crate::skills::apply_overlays(
            name,
            pin.and_then(|p| p.upstream.as_deref()),
            &mut files,
            &merged.overlay_roots,
            &merged.customize,
        )?;
        Ok(SkillOutcome::Ok(name.clone(), files))
    };

    #[cfg(feature = "native")]
    let outcomes: Vec<SkillOutcome> = {
        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(skill_dirs.len().max(1));
        if n_threads <= 1 || skill_dirs.len() < 8 {
            skill_dirs
                .iter()
                .map(process_one)
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let chunk_size = skill_dirs.len().div_ceil(n_threads);
            let chunks: Vec<Result<Vec<SkillOutcome>, MusterError>> = std::thread::scope(|scope| {
                let handles: Vec<_> = skill_dirs
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let process_one = &process_one;
                        scope.spawn(move || {
                            chunk.iter().map(process_one).collect::<Result<Vec<_>, _>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("skill worker panicked"))
                    .collect()
            });
            let mut out = Vec::with_capacity(skill_dirs.len());
            for chunk in chunks {
                out.extend(chunk?);
            }
            out
        }
    };
    #[cfg(not(feature = "native"))]
    let outcomes: Vec<SkillOutcome> = skill_dirs
        .iter()
        .map(process_one)
        .collect::<Result<Vec<_>, _>>()?;

    for outcome in outcomes {
        match outcome {
            SkillOutcome::Empty => {}
            SkillOutcome::Skipped(name, diags) => {
                for d in diags {
                    ctx.diag(d);
                }
                skipped.push(name);
            }
            SkillOutcome::Invalid(diags) => {
                for d in diags {
                    ctx.diag(d);
                }
            }
            SkillOutcome::Ok(name, files) => {
                skills.insert(name, files);
            }
        }
    }
    skipped.sort();
    Ok((skills, skipped))
}

fn read_optional(path: &Path) -> Result<Option<String>, MusterError> {
    match crate::platform::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path, e)),
    }
}

/// Every declared subagent under `[agents.subagents] source`: one Markdown
/// file per subagent (`<name>.md`), validated frontmatter, keyed by file stem.
/// The flag is true when the declared directory does not exist.
fn read_subagents(
    ctx: &mut Context,
    merged: &layer::Merged,
) -> Result<(adapters::Subagents, Vec<String>, bool), MusterError> {
    let mut subagents = adapters::Subagents::new();
    let mut skipped = Vec::new();
    let Some(dir) = merged.subagents_path()? else {
        return Ok((subagents, skipped, false));
    };
    let entries = match crate::platform::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "subagents_missing",
                    format!(
                        "subagents source {} does not exist; the installed subagents were kept unchanged",
                        dir.display()
                    ),
                )
                .with_path(dir.display().to_string()),
            );
            return Ok((subagents, skipped, true));
        }
        Err(e) => return Err(io_error(&dir, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| io_error(&dir, e))?;
        let path = entry.path();
        if !entry.file_type().map_err(|e| io_error(&path, e))?.is_file() {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        if path.extension().and_then(|e| e.to_str()) != Some("md") || name.starts_with('.') {
            continue;
        }
        let source = match crate::platform::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Warning,
                        "subagent_unreadable",
                        format!("subagent `{name}` could not be read: {error}; skipped"),
                    )
                    .with_path(path.display().to_string()),
                );
                skipped.push(name);
                continue;
            }
        };
        if let Some(subagent) = read_subagent(ctx, &name, &path, &source) {
            subagents.insert(name, subagent);
        }
    }
    Ok((subagents, skipped, false))
}

/// Parse and validate one canonical subagent file; `None` (with a
/// `subagent_invalid` warning) when it must be skipped.
fn read_subagent(
    ctx: &mut Context,
    stem: &str,
    path: &Path,
    source: &str,
) -> Option<adapters::Subagent> {
    match parse_subagent(stem, source) {
        Ok(subagent) => Some(subagent),
        Err(why) => {
            ctx.diag(subagent_invalid(stem, path, &why));
            None
        }
    }
}

/// Parse and validate one canonical subagent file named `<stem>.md`; `Err`
/// says why it must be skipped.
pub(crate) fn parse_subagent(stem: &str, source: &str) -> Result<adapters::Subagent, String> {
    let (frontmatter, body) = match parse_frontmatter(source) {
        ParsedFrontmatter::Missing => {
            return Err("no YAML frontmatter".into());
        }
        ParsedFrontmatter::Invalid(why) => {
            return Err(format!("invalid YAML frontmatter: {why}"));
        }
        ParsedFrontmatter::Ok(frontmatter, body) => (frontmatter, body),
    };
    // Check the raw (untrimmed) values first: `yaml_scalar` trims, and the
    // trimmed edges would hide leading/trailing controls (VT, FF, NUL, DEL)
    // from this check while the translating adapters still emit them.
    let has_unsupported_control = |s: &str| {
        s.chars()
            .any(|c| c.is_ascii_control() && c != '\n' && c != '\r' && c != '\t')
    };
    let raw_scalar = |key: &str| yaml_raw_scalar(&frontmatter, key);
    let mut raw_values: Vec<String> = ["name", "description", "model"]
        .into_iter()
        .filter_map(raw_scalar)
        .collect();
    // Raw `tools` entries: a string form value or each list item; a field
    // that is neither is reported by `yaml_tools` below.
    if let Some(entries) = yaml_raw_tools(&frontmatter) {
        raw_values.extend(entries);
    }
    if raw_values
        .iter()
        .any(|value| has_unsupported_control(value))
    {
        return Err("frontmatter contains unsupported control characters".into());
    }
    let scalar = |key: &str| yaml_scalar(&frontmatter, key);
    let (Some(subagent_name), Some(description)) = (scalar("name"), scalar("description")) else {
        return Err("frontmatter must have non-empty `name` and `description`".into());
    };
    // The name becomes a file name under every agents directory: confine it
    // to the source directory by requiring the installed shape and an exact
    // match with the file stem.
    if !is_valid_agent_name(&subagent_name) || subagent_name != stem {
        return Err(format!(
            "frontmatter `name` `{subagent_name}` is invalid: names must match \
             `[a-z0-9][a-z0-9._-]*` (no `/`, `\\`, `..` or leading dot) and equal the file stem"
        ));
    }
    let tools = yaml_tools(&frontmatter)?;
    // Everything the canonical format does not define is reported by the
    // translating adapters (the byte-exact ones install the whole file).
    let extra_fields = frontmatter
        .keys()
        .filter_map(|key| key.as_str().map(str::to_owned))
        .filter(|key| !matches!(key.as_str(), "name" | "description" | "tools" | "model"))
        .collect();
    Ok(adapters::Subagent {
        name: subagent_name,
        description,
        tools,
        model: scalar("model"),
        extra_fields,
        body,
        source: source.to_owned(),
    })
}

/// A subagent name is also its installed file name: lowercase letters and
/// digits first, then lowercase letters, digits, dots, underscores or
/// hyphens. `/`, `\` and any `..` are rejected so a frontmatter name can
/// never escape the agents directory.
fn is_valid_agent_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        && !name.contains("..")
}

/// Raw scalar text for a frontmatter key: strings verbatim (untrimmed),
/// numbers and booleans as written. `None` when the key is absent or not a
/// scalar.
fn yaml_raw_scalar(frontmatter: &Hash, key: &str) -> Option<String> {
    match frontmatter.get(&Yaml::String(key.into()))? {
        Yaml::String(text) => Some(text.clone()),
        Yaml::Integer(number) => Some(number.to_string()),
        Yaml::Real(number) => Some(number.clone()),
        Yaml::Boolean(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Trimmed scalar text for a frontmatter key: strings verbatim, numbers and
/// booleans as written. `None` when the key is absent, empty or not a scalar.
fn yaml_scalar(frontmatter: &Hash, key: &str) -> Option<String> {
    let text = yaml_raw_scalar(frontmatter, key)?;
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Raw (untrimmed) `tools` values in string or list form for the raw control
/// check: the whole string, or each list item. `None` when the field is
/// neither, which `yaml_tools` reports as an error.
fn yaml_raw_tools(frontmatter: &Hash) -> Option<Vec<String>> {
    match frontmatter.get(&Yaml::String("tools".into())) {
        None | Some(Yaml::Null) => Some(Vec::new()),
        Some(Yaml::String(raw)) => Some(vec![raw.clone()]),
        Some(Yaml::Array(items)) => items
            .iter()
            .map(|item| match item {
                Yaml::String(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        Some(_) => None,
    }
}

/// `tools` in string (`Read, Grep`) or list form; an error means the field
/// is neither, which invalidates the subagent.
fn yaml_tools(frontmatter: &Hash) -> Result<Vec<String>, String> {
    match frontmatter.get(&Yaml::String("tools".into())) {
        None | Some(Yaml::Null) => Ok(Vec::new()),
        Some(Yaml::String(raw)) => Ok(raw
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect()),
        Some(Yaml::Array(items)) => {
            let mut tools = Vec::new();
            for item in items {
                match yaml_scalar_item(item) {
                    Some(tool) => tools.push(tool),
                    None => return Err("`tools` must be a list of strings".into()),
                }
            }
            Ok(tools)
        }
        Some(_) => Err("`tools` must be a string or a list of strings".into()),
    }
}

fn yaml_scalar_item(item: &Yaml) -> Option<String> {
    match item {
        Yaml::String(text) => {
            let text = text.trim().to_owned();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn subagent_invalid(name: &str, path: &Path, why: &str) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        "subagent_invalid",
        format!("subagent `{name}`: {why}; skipped"),
    )
    .with_path(path.display().to_string())
}

/// Frontmatter outcome for a Markdown source file.
pub(crate) enum ParsedFrontmatter {
    /// No `---` block at the start of the file.
    Missing,
    /// A block is present but is not a YAML mapping (or fails to parse).
    Invalid(String),
    /// The parsed frontmatter mapping and the Markdown body after it.
    Ok(Hash, String),
}

/// Split YAML frontmatter from the Markdown body: the frontmatter is the
/// mapping between the opening `---` and the closing `---`, parsed with
/// `yaml-rust2` (so block scalars, lists and quoting work); the body is
/// everything after it. `Missing` when there is no frontmatter block.
pub(crate) fn parse_frontmatter(text: &str) -> ParsedFrontmatter {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix("---") else {
        return ParsedFrontmatter::Missing;
    };
    let Some(rest) = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
    else {
        return ParsedFrontmatter::Missing;
    };
    let Some(end) = rest.find("\n---") else {
        return ParsedFrontmatter::Missing;
    };
    let (block, body) = rest.split_at(end);
    let body = body[4..]
        .strip_prefix('\n')
        .unwrap_or(&body[4..])
        .to_owned();
    match YamlLoader::load_from_str(block) {
        Ok(docs) if docs.len() <= 1 => match docs.into_iter().next().unwrap_or(Yaml::Null) {
            Yaml::Hash(frontmatter) => ParsedFrontmatter::Ok(frontmatter, body),
            Yaml::Null => ParsedFrontmatter::Ok(Hash::new(), body),
            _ => ParsedFrontmatter::Invalid("expected a YAML mapping".into()),
        },
        Ok(_) => ParsedFrontmatter::Invalid("expected a single YAML document".into()),
        Err(e) => ParsedFrontmatter::Invalid(e.to_string()),
    }
}
/// Structured agent configuration (JSON/TOML/YAML) carries MCP server `env`
/// and `headers`, provider settings and API keys. It is always written 0600,
/// not only when it happens to hold a secret Muster resolved this run: a value
/// the user pasted in, or a credential a provider later rotates, is just as
/// sensitive. Instructions (Markdown) and whole-file text stay as they are.
fn is_agent_config(format: FileFormat) -> bool {
    matches!(
        format,
        FileFormat::Json | FileFormat::Toml | FileFormat::Yaml
    )
}

/// Refuse symlinks that would let a project write escape or replace links.
///
/// - Inside `confine` (a project directory, which comes from a repository
///   that may be untrusted), `path` itself must not be a symlink and no
///   directory between `confine` and `path` may be a symlink, so `.claude -> ~/.ssh`
///   cannot redirect a write out of the project.
/// - User-scope paths (`confine == None`) are not confined: `$HOME` belongs to
///   the user, and symlinked dotfile directories there are a normal setup.
///   Destination symlinks in user scope are adopted by replacing the symlink
///   with a regular file in [`write_file`], leaving the link target untouched.
fn check_symlinks(path: &Path, confine: Option<&Path>) -> Result<(), MusterError> {
    let Some(root) = confine else {
        return Ok(());
    };
    let is_link = |p: &Path| {
        crate::platform::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
    };
    if is_link(path) {
        return Err(MusterError::Security(format!(
            "{} is a symlink; refusing to write through it (replace it with a regular file)",
            path.display()
        )));
    }
    let rel = path.strip_prefix(root).map_err(|_| {
        MusterError::Security(format!(
            "{} is outside the project {}",
            path.display(),
            root.display()
        ))
    })?;
    let mut current = root.to_path_buf();
    let mut parents = rel.components().collect::<Vec<_>>();
    parents.pop();
    for component in parents {
        let std::path::Component::Normal(part) = component else {
            return Err(MusterError::Security(format!(
                "{} escapes the project {}",
                path.display(),
                root.display()
            )));
        };
        current.push(part);
        if is_link(&current) {
            return Err(MusterError::Security(format!(
                "{} is a symlink inside the project; refusing to write {} through it",
                current.display(),
                path.display()
            )));
        }
    }
    Ok(())
}

/// Whether `path` is a regular file that only its owner can access.
fn is_private_file(path: &Path) -> bool {
    crate::platform::fs::symlink_metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let private = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 == 0;
        #[cfg(not(unix))]
        let private = true;
        meta.is_file() && private
    })
}

/// How [`write_file`] put the contents in place.
#[derive(Debug, PartialEq, Eq)]
enum Written {
    /// A regular file was created or replaced.
    File,
    /// `path` was a symlink; it is now a regular file and the link's old
    /// `target` was left untouched.
    ReplacedSymlink { target: PathBuf },
}

/// Write via a sibling temp file + rename, keeping the existing file mode, or
/// forcing 0600 when `private`. `executable` adds the execute bits (0755, or
/// 0700 when private). See [`check_symlinks`] for `confine`.
fn write_file(
    path: &Path,
    contents: &str,
    private: bool,
    executable: bool,
    confine: Option<&Path>,
) -> Result<Written, MusterError> {
    write_file_with_permissions(
        path, contents, private, executable, confine, None, None, false,
    )
}

/// `flushed`: the contents already are in the staged temporary, on disk.
#[allow(clippy::too_many_arguments)]
fn write_file_with_permissions(
    path: &Path,
    contents: &str,
    private: bool,
    executable: bool,
    confine: Option<&Path>,
    permissions: Option<crate::platform::fs::Permissions>,
    staged: Option<&Staged>,
    flushed: bool,
) -> Result<Written, MusterError> {
    check_symlinks(path, confine)?;
    let symlink_target = crate::platform::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_symlink())
        .map(|_| crate::platform::fs::read_link(path).map_err(|e| io_error(path, e)))
        .transpose()?;
    let tmp = if let Some(temporary) = staged.and_then(Staged::temporary) {
        temporary.to_path_buf()
    } else {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".muster-tmp.{}", crate::platform::process::id()));
        let tmp = PathBuf::from(tmp);
        let _ = crate::platform::fs::remove_file(&tmp);
        tmp
    };
    if !flushed {
        write_temporary(
            path,
            &tmp,
            contents,
            private,
            executable,
            permissions.as_ref(),
        )?;
    }
    if !private {
        let permissions = permissions.or_else(|| {
            if symlink_target.is_none() {
                crate::platform::fs::metadata(path)
                    .ok()
                    .map(|meta| meta.permissions())
            } else {
                None
            }
        });
        if let Some(permissions) = permissions {
            #[cfg(unix)]
            let permissions = if symlink_target.is_some() {
                use std::os::unix::fs::PermissionsExt;
                // A new file cannot inherit special bits from the link target.
                crate::platform::fs::Permissions::from_mode(permissions.mode() & 0o777)
            } else {
                permissions
            };
            crate::platform::fs::set_permissions(&tmp, permissions)
                .map_err(|e| io_error(&tmp, e))?;
        }
    }
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let meta = crate::platform::fs::metadata(&tmp).map_err(|e| io_error(&tmp, e))?;
        let mode = meta.permissions().mode();
        let exec = if private { 0o100 } else { 0o111 };
        crate::platform::fs::set_permissions(
            &tmp,
            crate::platform::fs::Permissions::from_mode(mode | exec),
        )
        .map_err(|e| io_error(&tmp, e))?;
    }
    if let Some(change) = staged {
        change.ready()?;
        interrupt_sync("before-file-rename");
    }
    batch::trace("rename", path);
    let renamed =
        batch::fail_point("rename", path).and_then(|()| crate::platform::fs::rename(&tmp, path));
    renamed.map_err(|e| {
        if staged.is_none() {
            let _ = crate::platform::fs::remove_file(&tmp);
        }
        io_error(path, e)
    })?;
    if staged.is_some() {
        interrupt_sync("after-file-rename");
    }
    Ok(match symlink_target {
        Some(target) => Written::ReplacedSymlink { target },
        None => Written::File,
    })
}

/// Create `tmp`, next to `path`, with the contents flushed to disk.
fn write_temporary(
    path: &Path,
    tmp: &Path,
    contents: &str,
    private: bool,
    executable: bool,
    permissions: Option<&crate::platform::fs::Permissions>,
) -> Result<(), MusterError> {
    if let Some(parent) = path.parent() {
        crate::platform::fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
    }
    let mut options = crate::platform::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if let Some(permissions) = permissions {
            options.mode(permissions.mode() & if private { 0o700 } else { 0o666 });
        } else if private {
            // The plaintext never exists with looser permissions, even briefly.
            options.mode(if executable { 0o700 } else { 0o600 });
        }
    }
    let mut file = options.open(tmp).map_err(|e| io_error(tmp, e))?;
    std::io::Write::write_all(&mut file, contents.as_bytes()).map_err(|e| io_error(tmp, e))?;
    if let Some(permissions) = permissions.filter(|_| private) {
        file.set_permissions(permissions.clone())
            .map_err(|e| io_error(tmp, e))?;
    }
    interrupt_sync("written");
    batch::fail_point("flush", path).map_err(|e| io_error(tmp, e))?;
    file.sync_all().map_err(|e| io_error(tmp, e))?;
    batch::trace("flush", path);
    interrupt_sync("flushed");
    Ok(())
}

fn io_error(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

/// Remove the directories above `path` that are left empty, stopping below a
/// root in `keep` (and never removing a root's direct child, like `~/.gemini`).
fn remove_empty_parents(path: &Path, keep: &[PathBuf]) {
    let mut dir = path.parent();
    while let Some(current) = dir {
        let Some(parent) = current.parent() else {
            break;
        };
        if keep.iter().any(|k| k == current || k == parent) {
            break;
        }
        // Fails (and stops) as soon as a directory still holds anything.
        if crate::platform::fs::remove_dir(current).is_err() {
            break;
        }
        dir = Some(parent);
    }
}

fn validate_skill_files(
    name: &str,
    files: &BTreeMap<String, String>,
    skill_dir: &Path,
    diags: &mut Vec<Diagnostic>,
) -> bool {
    let Some(skill_md) = files.get("SKILL.md") else {
        diags.push(
            Diagnostic::new(
                Severity::Warning,
                "skill_invalid",
                format!("skill `{name}` has no SKILL.md; skipped"),
            )
            .with_path(skill_dir.display().to_string()),
        );
        return false;
    };

    if !has_valid_frontmatter(skill_md) {
        diags.push(
            Diagnostic::new(
                Severity::Warning,
                "skill_invalid",
                format!(
                    "skill `{name}` SKILL.md must have YAML frontmatter with non-empty `name` and `description`; skipped"
                ),
            )
            .with_path(skill_dir.join("SKILL.md").display().to_string()),
        );
        return false;
    }

    true
}

fn has_valid_frontmatter(content: &str) -> bool {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return false;
    }
    let after_start = &trimmed[3..];
    let after_newline = if let Some(rest) = after_start.strip_prefix("\r\n") {
        rest
    } else if let Some(rest) = after_start.strip_prefix('\n') {
        rest
    } else {
        return false;
    };

    let Some(end_idx) = after_newline.find("\n---") else {
        return false;
    };
    let fm_block = &after_newline[..end_idx];

    let mut has_name = false;
    let mut has_desc = false;

    for line in fm_block.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = line.split_once(':') {
            let key = key.trim();
            let val = val.trim().trim_matches(|c| c == '\'' || c == '"').trim();
            if !val.is_empty() {
                if key == "name" {
                    has_name = true;
                } else if key == "description" {
                    has_desc = true;
                }
            }
        }
    }

    has_name && has_desc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::config::Permissions;

    fn merged_with(permissions: Option<Permissions>) -> layer::Merged {
        let mut merged = layer::merge(&[]);
        merged.agents.permissions = permissions;
        merged
    }

    fn allow(rules: &[&str]) -> Option<Permissions> {
        Some(Permissions {
            allow: rules.iter().map(|r| (*r).to_string()).collect(),
            ask: Vec::new(),
            deny: Vec::new(),
        })
    }

    #[test]
    fn new_adapter_declares_shared_project_instructions_without_engine_changes() {
        let mut adapter = adapters::codex::ADAPTER;
        adapter.id = "future-agent";
        let adapter = Box::leak(Box::new(adapter));
        let instructions =
            adapter.instruction_text(Some("canonical"), Some("private overlay"), true, 2);
        assert_eq!(instructions.as_deref(), Some("canonical"));
        let desired = Desired {
            config_dir: Path::new("/config"),
            agents: &Default::default(),
            ai_providers: &Default::default(),
            mcp: &Default::default(),
            instructions: instructions.as_deref(),
            secrets: &Default::default(),
            access: &Default::default(),
            skills: &Default::default(),
            subagents: &Default::default(),
        };
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            home: dir.path().into(),
            xdg_config: dir.path().join("config"),
        };
        let (entries, diagnostics) = plan_adapter(
            adapter,
            &desired,
            &roots,
            &Target::Project(dir.path().to_path_buf()),
            &|_| None,
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        assert!(diagnostics.is_empty());
        let file = entries
            .iter()
            .find(|e| e.path == dir.path().join("AGENTS.md"))
            .unwrap();
        assert_eq!(file.agents, vec!["future-agent"]);
        assert!(file.after.as_ref().unwrap().contains("canonical"));
        assert!(!file.after.as_ref().unwrap().contains("private overlay"));
    }

    #[test]
    fn project_permission_expansions_require_approval() {
        let claude = adapters::find("claude").unwrap();
        let project = Target::Project(PathBuf::from("/tmp/repo"));

        // A project that grants itself rules must ask first.
        let merged = merged_with(allow(&["Bash", "Edit"]));
        let (asks, approved) = approvals(
            &[claude],
            &merged,
            Approved::default(),
            &store::Preapproved::default(),
            &project,
            &[],
        );
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].kind, "permissions");
        assert_eq!(asks[0].detail, "Bash, Edit");

        // Once approved, the same rules do not ask again.
        let (asks, approved) = approvals(
            &[claude],
            &merged,
            approved,
            &store::Preapproved::default(),
            &project,
            &[],
        );
        assert!(
            asks.is_empty(),
            "{:?}",
            asks.iter().map(|a| &a.detail).collect::<Vec<_>>()
        );

        // Expanding asks for the new rule only.
        let merged = merged_with(allow(&["Bash", "Edit", "*"]));
        let (asks, approved) = approvals(
            &[claude],
            &merged,
            approved,
            &store::Preapproved::default(),
            &project,
            &[],
        );
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].detail, "*");

        // Narrowing never asks.
        let merged = merged_with(allow(&["Edit"]));
        let (asks, _) = approvals(
            &[claude],
            &merged,
            approved,
            &store::Preapproved::default(),
            &project,
            &[],
        );
        assert!(asks.is_empty());

        // The user's own (global) configuration is not gated.
        let merged = merged_with(allow(&["Bash"]));
        let (asks, _) = approvals(
            &[claude],
            &merged,
            Approved::default(),
            &store::Preapproved::default(),
            &Target::Global,
            &[],
        );
        assert!(asks.is_empty());
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn check_symlinks_rejects_traversal_and_symlinked_parents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        // `..` components escape the project.
        let escape = root.join("..").join("evil");
        assert!(check_symlinks(&escape, Some(&root)).is_err());
        let escape = root.join("a").join("..").join("..").join("evil");
        assert!(check_symlinks(&escape, Some(&root)).is_err());
        // A path outside the project is refused.
        assert!(check_symlinks(&dir.path().join("other"), Some(&root)).is_err());
        // A symlinked parent directory is refused.
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".claude")).unwrap();
        assert!(check_symlinks(&root.join(".claude").join("x"), Some(&root)).is_err());
        assert!(write_file(
            &root.join(".claude").join("x"),
            "d",
            false,
            false,
            Some(&root)
        )
        .is_err());
        assert!(!outside.join("x").exists());
        // A plain nested path is fine.
        assert!(check_symlinks(&root.join("ok").join("x"), Some(&root)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn write_file_in_user_scope_replaces_a_symlink_and_leaves_its_target_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("AGENTS.md");
        std::fs::write(&target, "dotfiles copy\n").unwrap();
        let link = dir.path().join("CLAUDE.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let outcome = write_file(&link, "managed\n", false, false, None).unwrap();

        assert_eq!(
            outcome,
            Written::ReplacedSymlink {
                target: target.clone()
            }
        );
        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_file(), "the link became a regular file");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "managed\n");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "dotfiles copy\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_file_reports_a_plain_write_when_the_destination_is_not_a_symlink() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("CLAUDE.md");

        assert_eq!(
            write_file(&file, "managed\n", false, false, None).unwrap(),
            Written::File
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "managed\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_file_in_a_project_still_refuses_a_symlink_destination() {
        let project = tempfile::TempDir::new().unwrap();
        let victim = project.path().join("victim");
        std::fs::write(&victim, "keep\n").unwrap();
        let link = project.path().join("CLAUDE.md");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let err = write_file(&link, "{}", false, false, Some(project.path())).unwrap_err();

        assert!(matches!(err, MusterError::Security(_)), "{err}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep\n");
        assert_eq!(std::fs::read_link(&link).unwrap(), victim);
    }

    #[cfg(unix)]
    #[test]
    fn write_file_refuses_a_symlinked_directory_inside_a_project() {
        let project = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join(".claude")).unwrap();
        let file = project.path().join(".claude/settings.json");

        let err = write_file(&file, "{}", false, false, Some(project.path())).unwrap_err();
        assert!(matches!(err, MusterError::Security(_)), "{err}");
        assert!(!outside.path().join("settings.json").exists());

        // User scope is not confined: a symlinked dotfiles directory is fine.
        write_file(&file, "{}", false, false, None).unwrap();
        assert!(outside.path().join("settings.json").exists());
    }

    #[test]
    fn prune_keeps_a_created_skill_the_user_edited() {
        let path = PathBuf::from("/home/u/.claude/skills/pdf/SKILL.md");
        let record = Record::eager(
            "claude".into(),
            "global".into(),
            FileFormat::Text,
            ownership::owned_keys(FileFormat::Text, "original\n"),
            false,
            true,
            false,
            "original\n".into(),
        );

        let (entry, diag) = unmanaged_entry("claude", &path, Some("original\n".into()), &record);
        assert_eq!(entry.unwrap().after, None, "an untouched file is removed");
        assert!(diag.is_none());

        let (entry, diag) = unmanaged_entry("claude", &path, Some("my notes\n".into()), &record);
        let entry = entry.unwrap();
        assert_eq!(
            entry.after.as_deref(),
            Some("my notes\n"),
            "an edited file is kept"
        );
        assert_eq!(entry.action(), Action::Unchanged);
        assert!(!entry.managed);
        assert_eq!(diag.unwrap().code, "orphaned_modified_file");
    }

    #[test]
    fn unmanaged_entry_leaves_preexisting_text_file_untouched() {
        let path = PathBuf::from("/home/u/.claude/skills/pdf/SKILL.md");
        let record = Record::eager(
            "claude".into(),
            "global".into(),
            FileFormat::Text,
            ownership::owned_keys(FileFormat::Text, "original\n"),
            false,
            false,
            false,
            "original\n".into(),
        );

        let (entry, diag) = unmanaged_entry("claude", &path, Some("original\n".into()), &record);
        let entry = entry.unwrap();
        assert_eq!(
            entry.after.as_deref(),
            Some("original\n"),
            "a text file Muster did not create is kept untouched"
        );
        assert_eq!(entry.action(), Action::Unchanged);
        assert!(!entry.managed);
        assert!(diag.is_none());
    }

    #[test]
    fn structured_agent_configs_are_always_private() {
        assert!(is_agent_config(FileFormat::Json));
        assert!(is_agent_config(FileFormat::Toml));
        assert!(is_agent_config(FileFormat::Yaml));
        assert!(!is_agent_config(FileFormat::Markdown));
        assert!(!is_agent_config(FileFormat::Text));
    }

    #[cfg(unix)]
    #[test]
    fn private_write_tightens_a_loose_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let cfg = dir.path().join("settings.json");
        std::fs::write(&cfg, "{}").unwrap();
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_file(&cfg, "{\"a\":1}", true, false, None).unwrap();
        let mode = std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[cfg(test)]
mod digest_tests {
    use super::*;

    #[test]
    fn approval_digests_hide_definitions_and_ignore_the_home_directory() {
        let home = std::env::var("HOME").unwrap_or_default();
        let mut approved = Approved::default();
        approved.mcp.insert(
            "api".into(),
            json!({"url": "https://example.com", "headers": {"Authorization": "Bearer s3cret"}}),
        );
        approved
            .files
            .insert(format!("{home}/.gitconfig"), "abc".into());
        let digests = ApprovalDigests::of(&approved);
        let wire = serde_json::to_string(&digests).unwrap();
        assert!(!wire.contains("s3cret"), "{wire}");
        assert!(digests.files.contains_key("~/.gitconfig"), "{wire}");
        assert_eq!(digests.mcp["api"].len(), 64);
    }
}
