//! `muster import agents|bws|chezmoi|cuartel`: bring in what the agents on
//! this machine already use, or migrate from the tools Muster replaces. Every importer honours `--dry-run` (report only, no writes) and
//! otherwise commits its result to the config repo. Existing secrets, files
//! and manifest entries are never overwritten: differences are reported as
//! `import_conflict` warnings and the current value is kept.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::adapters::config::{AgentsConfig, SubagentsConfig, DEFAULT_INSTRUCTIONS_SOURCE};
use crate::context::Context;
use crate::engine::{dotfiles, Roots};
use crate::errors::MusterError;
use crate::identity::Identity;
use crate::importers::{agents, chezmoi, cuartel};
use crate::machine;
use crate::manifest::{self, ManagedDotfile, Manifest};
use crate::output::{Diagnostic, Severity};
use crate::providers::cli::bws_list;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::secrets;
use crate::vault::Vault;

/// Config repo directory keeping chezmoi templates for manual conversion.
const TEMPLATES_DIR: &str = "imports/chezmoi";

pub const AGENTS: CommandSpec = CommandSpec {
    name: "import.agents",
    about: "Import what the agents on this machine already use (instructions, MCP servers, \
            models, permissions, hooks, packages, providers, subagents, skills); secret values \
            are never copied",
    params: &[
        ParamSpec {
            name: "agent",
            about: "Agent to import from, repeatable [default: every stable agent with \
                    configuration on this machine]",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "no-skills",
            about: "Leave unmanaged skills alone (by default they are imported too)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: import_agents,
};

pub const BWS: CommandSpec = CommandSpec {
    name: "import.bws",
    about: "Import a Bitwarden Secrets Manager project into the native vault (values never shown)",
    params: &[
        ParamSpec {
            name: "project",
            about: "Bitwarden project ID [default: every project the token can read]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "group",
            about: "Vault group to store the secrets in [default: bws]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: import_bws,
};

pub const CHEZMOI: CommandSpec = CommandSpec {
    name: "import.chezmoi",
    about: "Import a chezmoi source directory as managed dotfiles",
    params: &[SOURCE_PARAM],
    mutating: true,
    handler: import_chezmoi,
};

pub const CUARTEL: CommandSpec = CommandSpec {
    name: "import.cuartel",
    about: "Import a Cuartel configuration (instructions, MCP servers, secret references)",
    params: &[SOURCE_PARAM],
    mutating: true,
    handler: import_cuartel,
};

const SOURCE_PARAM: ParamSpec = ParamSpec {
    name: "source",
    about: "Directory to import from",
    kind: ParamKind::String,
    required: true,
    positional: true,
};

fn source_dir(params: &Params) -> Result<PathBuf, MusterError> {
    params
        .get_string("source")
        .map(PathBuf::from)
        .ok_or_else(|| MusterError::Usage("a source directory is required".into()))
}

fn conflict(ctx: &mut Context, message: String, path: String) {
    ctx.diag(Diagnostic::new(Severity::Warning, "import_conflict", message).with_path(path));
}

// ---------------------------------------------------------------------------
// bws
// ---------------------------------------------------------------------------

/// Normalizes a raw Bitwarden secret key into a valid Muster secret name.
/// Replaces unsupported separators (like `/`) and strips leading non-alphanumeric chars.
pub fn normalize_secret_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('/', ".");
    if secrets::is_name(&normalized) {
        Some(normalized)
    } else {
        None
    }
}

fn import_bws(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let project = params.get_string("project");
    if let Some(project) = project {
        crate::providers::cli::validate_bws_project(project)?;
    }
    let group = params.get_string("group").unwrap_or("bws").to_string();
    if !secrets::is_name(&group) {
        return Err(MusterError::Usage(format!("invalid vault group `{group}`")));
    }
    let manifest = Manifest::load(&ctx.config_dir)?;
    let vault = Vault::open(&ctx.config_dir)?;
    let existing: Vec<String> = if vault.groups()?.contains(&group) {
        vault.list(&group)?.into_iter().map(|s| s.name).collect()
    } else {
        Vec::new()
    };

    let mut accepted = Vec::new();
    let mut skipped = Vec::new();
    for (raw_name, value) in bws_list(project)? {
        let normalized = normalize_secret_name(&raw_name);
        let name = normalized.as_deref().unwrap_or(&raw_name);
        let reason = if !secrets::is_name(name) {
            Some("not a valid secret name (letters, digits, `_`, `-`, `.`)")
        } else if existing.contains(&name.to_string()) || accepted.iter().any(|(n, _)| n == name) {
            Some("already in the vault; use `muster secret rotate` to replace it")
        } else {
            None
        };
        match reason {
            Some(reason) => {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Warning,
                        "secret_skipped",
                        format!("{group}/{raw_name}: {reason}"),
                    )
                    .with_path(format!("native://{group}/{raw_name}")),
                );
                skipped.push(json!({ "name": raw_name, "reason": reason }));
            }
            None => accepted.push((name.to_string(), value)),
        }
    }
    let imported: Vec<Value> = accepted
        .iter()
        .map(|(name, _)| json!({ "name": name, "reference": format!("native://{group}/{name}") }))
        .collect();
    let result = |dry_run: bool| {
        json!({
            "source": "bws",
            "project": project,
            "group": group,
            "dry_run": dry_run,
            "imported": imported,
            "skipped": skipped,
        })
    };
    if ctx.dry_run || accepted.is_empty() {
        return Ok(result(ctx.dry_run));
    }

    let identity = Identity::load(&ctx.state_dir)?;
    let readers = if manifest.explicit_readers {
        let readers = crate::commands::secret::resolve_recipients(ctx, &vault, &group, &identity)?;
        crate::trust::ensure_can_sign(ctx, None, std::slice::from_ref(&group))?;
        readers
    } else {
        let mut readers = vec![identity.recipient()];
        readers.extend(manifest.recovery.map(|recovery| recovery.recipient));
        readers
    };
    let mut vault = vault.with_actor(machine::load_name(&ctx.state_dir));
    for (name, value) in accepted {
        vault.add(&group, &name, value, &readers, &identity)?;
        ctx.detail(&format!("imported native://{group}/{name}"));
    }
    crate::trust::commit(
        ctx,
        &format!(
            "feat(import): import {} secret(s) from Bitwarden into {group}",
            imported.len()
        ),
    )?;
    Ok(result(false))
}

// ---------------------------------------------------------------------------
// chezmoi
// ---------------------------------------------------------------------------

fn import_chezmoi(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let scan = chezmoi::scan(&source_dir(params)?)?;
    let mut manifest = Manifest::load(&ctx.config_dir)?;

    let mut files = Vec::new();
    let mut writes: Vec<(PathBuf, String)> = Vec::new();
    let mut skipped: Vec<Value> = scan
        .skipped
        .iter()
        .map(|s| json!({ "source": s.source, "reason": s.reason }))
        .collect();

    let mut detected = BTreeMap::new();
    for file in &scan.files {
        if crate::importers::ai_providers::is_credential_store(&file.target) {
            skipped.push(json!({"source": file.source, "reason": "device-bound login credentials are never imported"}));
            continue;
        }
        if crate::importers::ai_providers::NATIVE_FILES.contains(&file.target.as_str()) {
            detected.extend(crate::importers::ai_providers::detect(
                &file.target,
                &file.contents,
            )?);
            skipped.push(json!({"source": file.source, "reason": "native AI provider settings imported canonically; raw file not copied"}));
            continue;
        }
        if let Err(reason) = dotfiles::locate(ctx, &file.target) {
            skipped.push(json!({ "source": file.source, "reason": reason }));
            continue;
        }
        let spec = ManagedDotfile {
            source: format!("{}/{}", dotfiles::STORE_DIR, file.target),
            private: file.private,
            executable: file.executable,
        };
        let stored = ctx.config_dir.join(&spec.source);
        let same_contents = read(&stored)?.as_deref() == Some(file.contents.as_str());
        let action = match manifest.files.get(&file.target) {
            Some(current) if *current == spec && same_contents => "unchanged",
            Some(_) => {
                conflict(
                    ctx,
                    format!(
                        "{} is already managed with different settings or contents; kept as is",
                        file.target
                    ),
                    format!("{}: files.\"{}\"", manifest::FILE_NAME, file.target),
                );
                "conflict"
            }
            None if crate::platform::exists(&stored) && !same_contents => {
                conflict(
                    ctx,
                    format!(
                        "{} already exists in the config repo; kept as is",
                        spec.source
                    ),
                    spec.source.clone(),
                );
                "conflict"
            }
            None => {
                writes.push((stored, file.contents.clone()));
                manifest.files.insert(file.target.clone(), spec.clone());
                "add"
            }
        };
        files.push(json!({
            "target": file.target,
            "source": file.source,
            "stored_at": spec.source,
            "private": file.private,
            "executable": file.executable,
            "action": action,
        }));
    }

    let mut templates = Vec::new();
    for template in &scan.templates {
        if crate::importers::ai_providers::is_credential_store(&template.target)
            || crate::importers::ai_providers::NATIVE_FILES.contains(&template.target.as_str())
        {
            skipped.push(json!({"source": template.source, "reason": "native credentials or templated AI providers require manual conversion; raw file not copied"}));
            continue;
        }
        let kept = format!("{TEMPLATES_DIR}/{}", template.source);
        ctx.diag(
            Diagnostic::new(
                Severity::Warning,
                "chezmoi_template_untranslated",
                format!(
                    "{} uses chezmoi template syntax Muster cannot translate; kept at {kept} \
                     for manual conversion, {} is not managed",
                    template.source, template.target
                ),
            )
            .with_path(template.source.clone()),
        );
        writes.push((ctx.config_dir.join(&kept), template.contents.clone()));
        templates
            .push(json!({ "source": template.source, "target": template.target, "kept_at": kept }));
    }
    for rule in &scan.ignored_rules {
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "chezmoi_ignore_unsupported",
            format!("`.chezmoiignore` rule `{rule}` is templated or negated and was not applied"),
        ));
    }
    for s in &scan.skipped {
        ctx.diag(
            Diagnostic::new(
                Severity::Info,
                "import_skipped",
                format!("{}: {}", s.source, s.reason),
            )
            .with_path(s.source.clone()),
        );
    }

    let ai_providers = merge_ai_providers(ctx, &mut manifest, detected);
    let providers_added = ai_providers.values().any(|p| p["action"] == "add");
    let added = files.iter().filter(|f| f["action"] == "add").count();
    let result = |dry_run: bool| {
        json!({
            "source": "chezmoi",
            "providers": ai_providers,
            "dry_run": dry_run,
            "files": files,
            "templates": templates,
            "skipped": skipped,
        })
    };
    if ctx.dry_run || (writes.is_empty() && !providers_added) {
        return Ok(result(ctx.dry_run));
    }
    for (path, contents) in &writes {
        write(path, contents)?;
    }
    if added > 0 || providers_added {
        manifest.save(&ctx.config_dir)?;
    }
    crate::trust::commit(
        ctx,
        &format!("feat(import): import {added} dotfile(s) from chezmoi"),
    )?;
    ctx.progress(&format!(
        "Imported {added} dotfile(s); run `muster plan` to review them"
    ));
    Ok(result(false))
}

// ---------------------------------------------------------------------------
// Cuartel
// ---------------------------------------------------------------------------

fn import_cuartel(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let proposal = cuartel::scan(&source_dir(params)?)?;
    for d in proposal.diagnostics {
        ctx.diag(d);
    }
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let mut changed = false;

    let ai_providers = merge_ai_providers(ctx, &mut manifest, proposal.ai_providers);
    changed |= ai_providers.values().any(|p| p["action"] == "add");

    let mut agents_added = Vec::new();
    if let Some(imported) = proposal.agents {
        let current = manifest.agents.get_or_insert_with(AgentsConfig::default);
        let mut conflicts = Vec::new();
        agents_added = merge_agents(current, imported, &mut conflicts);
        for key in conflicts {
            conflict(
                ctx,
                format!("agents.{key} differs from the current manifest; kept as is"),
                format!("{}: agents.{key}", manifest::FILE_NAME),
            );
        }
        if manifest.agents.as_ref() == Some(&AgentsConfig::default()) {
            manifest.agents = None;
        }
        changed |= !agents_added.is_empty();
    }

    let mut mcp = Vec::new();
    for (name, server) in proposal.mcp {
        let action = match manifest.mcp.get(&name) {
            Some(current) if *current == server => "unchanged",
            Some(_) => {
                conflict(
                    ctx,
                    format!("MCP server `{name}` differs from the current manifest; kept as is"),
                    format!("{}: mcp.{name}", manifest::FILE_NAME),
                );
                "conflict"
            }
            None => {
                manifest.mcp.insert(name.clone(), server);
                changed = true;
                "add"
            }
        };
        mcp.push(json!({ "name": name, "action": action }));
    }

    let mut instructions = Value::Null;
    let mut write_instructions = None;
    if let Some(text) = proposal.instructions {
        let source = manifest
            .agents
            .as_ref()
            .and_then(|a| a.instructions.as_ref())
            .map_or(DEFAULT_INSTRUCTIONS_SOURCE, |i| i.source.as_str())
            .to_string();
        if !dotfiles::is_relative_inside(&source) {
            return Err(MusterError::InvalidConfig {
                message: format!("instructions source `{source}` must be inside the config repo"),
                path: Some(format!(
                    "{}: agents.instructions.source",
                    manifest::FILE_NAME
                )),
            });
        }
        let path = ctx.config_dir.join(&source);
        let action = match read(&path)? {
            Some(current) if current == text => "unchanged",
            Some(_) => {
                conflict(
                    ctx,
                    format!("{source} already exists with different text; kept as is"),
                    source.clone(),
                );
                "conflict"
            }
            None => {
                write_instructions = Some((path, text));
                "add"
            }
        };
        instructions = json!({ "path": source, "action": action });
    }

    let result = json!({
        "source": "cuartel",
        "providers": ai_providers,
        "dry_run": ctx.dry_run,
        "agents": agents_added,
        "mcp": mcp,
        "instructions": instructions,
    });
    if ctx.dry_run {
        return Ok(result);
    }
    if changed {
        manifest.save(&ctx.config_dir)?;
    }
    if let Some((path, text)) = &write_instructions {
        write(path, text)?;
    }
    crate::trust::commit(ctx, "feat(import): import Cuartel configuration")?;
    Ok(result)
}

// ---------------------------------------------------------------------------
// agents
// ---------------------------------------------------------------------------

/// Default location of imported subagents in the config repo.
const SUBAGENTS_SOURCE: &str = "subagents";

fn import_agents(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let roots = Roots::from_env()?;
    let selected = selected_agents(&roots, &params.get_list("agent"))?;
    import_agent_configs(ctx, &roots, &selected, !params.get_bool("no-skills"))
}

/// The requested agents in priority order, or every stable agent with
/// configuration on this machine.
fn selected_agents(roots: &Roots, requested: &[String]) -> Result<Vec<&'static str>, MusterError> {
    let supported = agents::supported();
    if requested.is_empty() {
        return Ok(agents::present(roots));
    }
    let mut selected = Vec::new();
    for input in requested.iter().flat_map(|r| r.split(',')).map(str::trim) {
        if input.is_empty() {
            continue;
        }
        let id = crate::adapters::resolve_agent_id(input)
            .ok_or_else(|| MusterError::Usage(crate::adapters::unknown_agent_message(input)))?;
        if !supported.contains(&id) {
            return Err(MusterError::Usage(format!(
                "the {id} adapter is experimental; configuration can be imported from {}",
                supported.join(", ")
            )));
        }
        if !selected.contains(&id) {
            selected.push(id);
        }
    }
    selected.sort_by_key(|id| supported.iter().position(|s| s == id));
    Ok(selected)
}

/// Import the native configuration of `selected` into the config repo. Shared
/// by `muster import agents` and `muster init --import`.
pub(crate) fn import_agent_configs(
    ctx: &mut Context,
    roots: &Roots,
    selected: &[&'static str],
    with_skills: bool,
) -> Result<Value, MusterError> {
    if selected.is_empty() {
        ctx.diag(Diagnostic::new(
            Severity::Info,
            "import_nothing_found",
            format!(
                "no configuration of {} was found on this machine; nothing to import",
                agents::supported().join(", ")
            ),
        ));
    }
    let mut scan = agents::scan(roots, selected);
    for d in std::mem::take(&mut scan.diagnostics) {
        ctx.diag(d);
    }
    let literals = std::mem::take(&mut scan.mcp_literals);
    let found_hooks = scan.hooks.clone();
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let declared_before: std::collections::BTreeSet<String> =
        manifest.secrets.keys().cloned().collect();
    let mut changed = false;
    let mut writes: Vec<(PathBuf, String)> = Vec::new();

    let ai_providers =
        merge_ai_providers(ctx, &mut manifest, std::mem::take(&mut scan.ai_providers));
    changed |= ai_providers.values().any(|p| p["action"] == "add");

    let imported = AgentsConfig {
        models: std::mem::take(&mut scan.models),
        permissions: scan.permissions.take(),
        hooks: std::mem::take(&mut scan.hooks),
        packages: std::mem::take(&mut scan.packages),
        ..AgentsConfig::default()
    };
    let current = manifest.agents.get_or_insert_with(AgentsConfig::default);
    let mut conflicts = Vec::new();
    let settings = merge_agents(current, imported, &mut conflicts);
    for key in conflicts {
        conflict(
            ctx,
            format!("agents.{key} differs from the current manifest; kept as is"),
            format!("{}: agents.{key}", manifest::FILE_NAME),
        );
    }
    changed |= !settings.is_empty();

    let mut mcp = Vec::new();
    // The agent an MCP server came from already received its variables:
    // keep that access, and only that, for the references its own entry uses.
    let mut grants: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut added_here = std::collections::BTreeSet::new();
    let mut kept_native = std::mem::take(&mut scan.mcp_kept_native);
    // A generated reference someone already declared (without a value in the
    // vault) cannot take this credential: such servers stay in the agent's
    // own file, so applying never strips their key.
    let vault = crate::vault::Vault::open(&ctx.config_dir)?;
    let mut blocked = std::collections::BTreeSet::new();
    for literal in &literals {
        let path = literal.reference.trim_start_matches("native://");
        let (group, name) = path
            .split_once('/')
            .expect("imported references have a group");
        let stored = vault.groups()?.iter().any(|g| g == group)
            && vault.list(group)?.iter().any(|s| s.name == name);
        if declared_before.contains(&literal.reference) && !stored {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "literal_secret_dropped",
                    format!(
                        "{} is already declared in {} without a stored value; MCP server `{}` \
                         of {} was not imported and stays in its own file",
                        literal.reference,
                        manifest::FILE_NAME,
                        literal.server,
                        literal.agent
                    ),
                )
                .with_path(literal.reference.clone()),
            );
            blocked.insert(literal.reference.clone());
        }
    }
    // Servers now in the manifest exactly as this machine's agents run them.
    let mut adopted_mcp = std::collections::BTreeSet::new();
    let mut used_references = std::collections::BTreeSet::new();
    for found in std::mem::take(&mut scan.mcp) {
        let name = found.name;
        // Every agent's server that names a blocked reference stays native.
        if found
            .server
            .env
            .values()
            .chain(found.server.headers.values())
            .any(|value| blocked.contains(value))
        {
            kept_native.push((found.agent, name.clone()));
            mcp.push(json!({ "name": name, "agent": found.agent, "action": "skipped" }));
            continue;
        }
        let action = match manifest.mcp.get(&name) {
            Some(current) if already_managed(current, &found.server) => "unchanged",
            Some(_) => {
                conflict(
                    ctx,
                    format!(
                        "MCP server `{name}` of {} differs from the one in {}; kept as is",
                        found.agent,
                        manifest::FILE_NAME
                    ),
                    format!("{}: mcp.{name}", manifest::FILE_NAME),
                );
                // Another agent's server, imported just now, must not
                // replace this agent's own one on apply.
                if added_here.contains(&name) {
                    kept_native.push((found.agent, name.clone()));
                }
                "conflict"
            }
            None => {
                manifest.mcp.insert(name.clone(), found.server.clone());
                added_here.insert(name.clone());
                changed = true;
                "add"
            }
        };
        if action != "conflict" {
            // Pre-approve only a definition identical to what this machine
            // runs: a repo entry with extra fields is not what ran here.
            let same = manifest.mcp.get(&name).is_some_and(|current| {
                serde_json::to_value(current).ok() == serde_json::to_value(&found.server).ok()
            });
            if same {
                adopted_mcp.insert(name.clone());
            }
            used_references.extend(
                found
                    .server
                    .env
                    .values()
                    .chain(found.server.headers.values())
                    .cloned(),
            );
            let refs = found
                .server
                .env
                .values()
                .chain(found.server.headers.values());
            for reference in refs.filter(|r| secrets::is_reference(r)) {
                if manifest.secrets.contains_key(reference) {
                    continue;
                }
                let allow = grants.entry(reference.clone()).or_default();
                if !allow.iter().any(|a| a == found.agent) {
                    allow.push(found.agent.to_string());
                }
            }
        }
        mcp.push(json!({ "name": name, "agent": found.agent, "action": action }));
    }
    let secret_access: Vec<Value> = grants
        .iter()
        .map(|(reference, allow)| json!({ "reference": reference, "allow": allow }))
        .collect();
    for (reference, allow) in grants {
        manifest.secrets.insert(
            reference,
            crate::manifest::SecretPolicy {
                allow: Some(allow),
                ..Default::default()
            },
        );
        changed = true;
    }
    let mut kept = Vec::new();
    for (agent, name) in kept_native {
        if !added_here.contains(&name) {
            continue;
        }
        let item = format!("mcp:{name}@{agent}");
        if crate::adapters::config::parse_toggle(&item).is_err() {
            ctx.diag(Diagnostic::new(
                Severity::Warning,
                "import_conflict",
                format!(
                    "MCP server `{name}` was imported from another agent and will replace {agent}'s \
                     own `{name}` on apply; rename one of them"
                ),
            ));
            continue;
        }
        let toggles = manifest
            .agents
            .get_or_insert_with(AgentsConfig::default)
            .toggles
            .get_or_insert_with(Default::default);
        if !toggles.disable.contains(&item) {
            toggles.disable.push(item.clone());
            changed = true;
        }
        kept.push(item);
    }

    // Literal credentials of adopted servers go to the vault (unless an earlier
    // import already stored them there).
    let mut store_secrets = Vec::new();
    for literal in literals {
        if !used_references.contains(&literal.reference) {
            continue;
        }
        let path = literal
            .reference
            .trim_start_matches("native://")
            .to_string();
        let (group, name) = path
            .split_once('/')
            .expect("imported references have a group");
        if vault.groups()?.iter().any(|g| g == group)
            && vault.list(group)?.iter().any(|s| s.name == name)
        {
            // Imported before: keep the vault's value, but say so when the
            // agent's file now holds another one.
            let identity = Identity::load(&ctx.state_dir)?;
            let differs = vault
                .get(group, name, &identity)
                .map(|stored| stored.expose() != literal.value.expose())
                .unwrap_or(true);
            if differs {
                conflict(
                    ctx,
                    format!(
                        "{} already holds another value than {}'s config; kept the vault's \
                         value (replace it with `muster secret rotate {}`)",
                        literal.reference, literal.agent, literal.reference
                    ),
                    literal.reference.clone(),
                );
            }
            continue;
        }
        store_secrets.push((path, literal));
    }
    let stored: Vec<Value> = store_secrets
        .iter()
        .map(|(_, l)| json!({ "reference": l.reference, "server": l.server, "agent": l.agent }))
        .collect();

    let subagents = plan_subagents(ctx, &mut manifest, &scan, &mut writes, &mut changed)?;
    let (instructions, adopt) = plan_instructions(ctx, &manifest, &scan, &mut writes)?;

    if manifest.agents.as_ref() == Some(&AgentsConfig::default()) {
        manifest.agents = None;
    }
    let mut result = json!({
        "source": "agents",
        "dry_run": ctx.dry_run,
        "agents": selected,
        "instructions": instructions,
        "mcp": mcp,
        "secrets": secret_access,
        "stored_secrets": stored,
        "disabled": kept,
        "settings": settings,
        "providers": ai_providers,
        "subagents": subagents,
        "adopted": Vec::<String>::new(),
        "skills": Value::Null,
    });
    if !ctx.dry_run {
        for (path, literal) in store_secrets {
            let mut params = Params::default();
            params.set("path", json!(path));
            let allow = manifest
                .secrets
                .get(&literal.reference)
                .map(|policy| policy.allow_list().to_vec())
                .unwrap_or_else(|| vec![literal.agent.to_string()]);
            params.set("allow", json!(allow));
            crate::commands::secret::add_with_value(ctx, &params, literal.value)?;
        }
    }
    if !ctx.dry_run && (changed || !writes.is_empty()) {
        if changed {
            manifest.save(&ctx.config_dir)?;
        }
        for (path, contents) in &writes {
            write(path, contents)?;
        }
        crate::trust::commit(ctx, "feat(import): import existing agent configuration")?;
    }
    if !ctx.dry_run {
        // This machine already runs these servers and hooks: applying them
        // here installs nothing new, so the next sync does not ask again.
        let current = manifest.agents.clone().unwrap_or_default();
        let preapproved = crate::engine::store::Approved {
            mcp: adopted_mcp
                .iter()
                .filter_map(|name| manifest.mcp.get(name).map(|s| (name.clone(), s)))
                .map(|(name, server)| {
                    (
                        name,
                        serde_json::to_value(server).expect("server serializes"),
                    )
                })
                .collect(),
            hooks: found_hooks
                .iter()
                .filter(|(event, hook)| current.hooks.get(*event) == Some(*hook))
                .map(|(event, hook)| {
                    (
                        event.clone(),
                        serde_json::to_value(hook).expect("hook serializes"),
                    )
                })
                .collect(),
            ..Default::default()
        };
        crate::engine::store::add_preapproved(&ctx.state_dir, &preapproved)?;
    }
    if !ctx.dry_run {
        result["adopted"] = json!(adopt_instructions(&adopt)?);
    }
    if with_skills && !selected.is_empty() {
        result["skills"] = match crate::commands::skill::import_unmanaged(ctx, selected) {
            Ok(skills) => skills,
            Err(e) => {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Warning,
                        "skill_import_failed",
                        format!("skills were not imported: {e}"),
                    )
                    .with_suggestion("run `muster skill import --all` once the cause is fixed"),
                );
                Value::Null
            }
        };
    }
    if !ctx.dry_run && !selected.is_empty() {
        ctx.progress(
            "Imported the existing agent configuration; run `muster plan` to review it, \
             then `muster agents apply`",
        );
    }
    Ok(result)
}

/// `found` is what Muster renders from `current`: same command line and URL,
/// and no variable `current` lacks. A rendered file holds the resolved value
/// of a reference (or leaves it out), so a literal may stand for a declared
/// reference; a reference must match exactly.
fn already_managed(
    current: &crate::adapters::config::McpServer,
    found: &crate::adapters::config::McpServer,
) -> bool {
    let covers = |declared: &BTreeMap<String, String>, rendered: &BTreeMap<String, String>| {
        rendered.iter().all(|(k, v)| {
            declared
                .get(k)
                .is_some_and(|d| d == v || (!secrets::is_reference(v) && secrets::is_reference(d)))
        })
    };
    current.command == found.command
        && current.args == found.args
        && current.url == found.url
        && covers(&current.env, &found.env)
        && covers(&current.headers, &found.headers)
}

/// Queue canonical subagent files that are not in the config repo yet.
fn plan_subagents(
    ctx: &mut Context,
    manifest: &mut Manifest,
    scan: &agents::Scan,
    writes: &mut Vec<(PathBuf, String)>,
    changed: &mut bool,
) -> Result<Vec<Value>, MusterError> {
    let declared = manifest
        .agents
        .as_ref()
        .and_then(|a| a.subagents.as_ref())
        .map(|s| s.source.clone());
    let source = declared.clone().unwrap_or_else(|| SUBAGENTS_SOURCE.into());
    if !dotfiles::is_relative_inside(&source) {
        return Err(MusterError::InvalidConfig {
            message: format!("subagents source `{source}` must be inside the config repo"),
            path: Some(format!("{}: agents.subagents.source", manifest::FILE_NAME)),
        });
    }
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    let mut out = Vec::new();
    let mut added = false;
    for found in &scan.subagents {
        let rel = format!("{source}/{}.md", found.name);
        let path = ctx.config_dir.join(&rel);
        let action = if let Some(first) = seen.get(found.name.as_str()) {
            if *first == found.text {
                "unchanged"
            } else {
                conflict(
                    ctx,
                    format!(
                        "subagent `{}` of {} differs from the one already imported from another \
                         agent; kept the first one",
                        found.name, found.agent
                    ),
                    found.path.display().to_string(),
                );
                "conflict"
            }
        } else {
            seen.insert(&found.name, &found.text);
            match read(&path)? {
                Some(current) if current == found.text => "unchanged",
                Some(_) => {
                    conflict(
                        ctx,
                        format!("{rel} already exists with different text; kept as is"),
                        rel.clone(),
                    );
                    "conflict"
                }
                None => {
                    writes.push((path, found.text.clone()));
                    added = true;
                    "add"
                }
            }
        };
        out.push(json!({
            "name": found.name,
            "agent": found.agent,
            "path": rel,
            "action": action,
        }));
    }
    if added && declared.is_none() {
        manifest
            .agents
            .get_or_insert_with(AgentsConfig::default)
            .subagents = Some(SubagentsConfig { source });
        *changed = true;
    }
    Ok(out)
}

/// A native instruction file and the text it holds.
type NativeText = (PathBuf, String);

/// Queue AGENTS.md (from the first agent with instructions) and one
/// `AGENTS.<agent>.md` overlay per agent whose text differs. Returns the
/// per-agent outcome and the native files whose whole text is now in the
/// config repo (they are adopted after the commit).
fn plan_instructions(
    ctx: &mut Context,
    manifest: &Manifest,
    scan: &agents::Scan,
    writes: &mut Vec<(PathBuf, String)>,
) -> Result<(Vec<Value>, Vec<NativeText>), MusterError> {
    let mut out = Vec::new();
    let mut adopt = Vec::new();
    let Some(primary) = scan.instructions.first() else {
        return Ok((out, adopt));
    };
    let source = manifest
        .agents
        .as_ref()
        .and_then(|a| a.instructions.as_ref())
        .map_or(DEFAULT_INSTRUCTIONS_SOURCE, |i| i.source.as_str())
        .to_string();
    if !dotfiles::is_relative_inside(&source) {
        return Err(MusterError::InvalidConfig {
            message: format!("instructions source `{source}` must be inside the config repo"),
            path: Some(format!(
                "{}: agents.instructions.source",
                manifest::FILE_NAME
            )),
        });
    }
    let path = ctx.config_dir.join(&source);
    let canonical = match read(&path)? {
        Some(current) if current.trim_end() == primary.text.trim_end() => {
            out.push(json!({ "agent": primary.agent, "path": source, "action": "unchanged" }));
            current
        }
        Some(_) => {
            let names: Vec<&str> = scan.instructions.iter().map(|i| i.agent).collect();
            conflict(
                ctx,
                format!(
                    "{source} already exists with different text; kept as is, so the \
                     instructions of {} were not imported",
                    names.join(", ")
                ),
                source.clone(),
            );
            for found in &scan.instructions {
                out.push(json!({ "agent": found.agent, "path": source, "action": "conflict" }));
            }
            return Ok((out, adopt));
        }
        None => {
            writes.push((path.clone(), primary.text.clone()));
            out.push(json!({ "agent": primary.agent, "path": source, "action": "add" }));
            primary.text.clone()
        }
    };
    adopt.extend(primary.files.iter().cloned());

    for found in scan.instructions.iter().skip(1) {
        if found.text.trim_end() == canonical.trim_end() {
            out.push(json!({ "agent": found.agent, "path": source, "action": "unchanged" }));
            adopt.extend(found.files.iter().cloned());
            continue;
        }
        // Text that extends the shared one keeps only its extra part.
        let shared = canonical.trim_end();
        let (extra, superset) = match found.text.strip_prefix(shared) {
            Some(rest) if rest.starts_with('\n') => (rest.trim().to_string(), true),
            _ => (found.text.trim().to_string(), false),
        };
        let file_name = format!("AGENTS.{}.md", found.agent);
        let overlay = path.with_file_name(&file_name);
        let rel = Path::new(&source)
            .with_file_name(&file_name)
            .to_string_lossy()
            .into_owned();
        let text = format!("{extra}\n");
        let action = match read(&overlay)? {
            _ if overlay == path => {
                conflict(
                    ctx,
                    format!(
                        "{rel} is the shared instructions source; the instructions of {} \
                         were not imported",
                        found.agent
                    ),
                    rel.clone(),
                );
                "conflict"
            }
            Some(current) if current.trim_end() == extra => "unchanged",
            Some(_) => {
                conflict(
                    ctx,
                    format!(
                        "{rel} already exists with different text; kept as is, so the \
                         instructions of {} were not imported",
                        found.agent
                    ),
                    rel.clone(),
                );
                "conflict"
            }
            None => {
                writes.push((overlay, text));
                "add"
            }
        };
        if action != "conflict" {
            adopt.extend(found.files.iter().cloned());
            if !superset {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Info,
                        "instructions_overlay_imported",
                        format!(
                            "the instructions of {} differ from those of {}; they were kept \
                             in {rel}, which {} reads after the shared {source}",
                            found.agent, primary.agent, found.agent
                        ),
                    )
                    .with_path(rel.clone()),
                );
            }
        }
        out.push(json!({ "agent": found.agent, "path": rel, "action": action }));
    }
    Ok((out, adopt))
}

/// Mark the imported text of each native instruction file as Muster's
/// managed block. The words stay the same; `muster agents apply` then
/// replaces the block with the canonical text instead of adding a second
/// copy after it.
fn adopt_instructions(files: &[NativeText]) -> Result<Vec<String>, MusterError> {
    let mut adopted = Vec::new();
    for (path, text) in files {
        // A symlinked file belongs to another tool (a dotfiles repo): leave it.
        let linked =
            crate::platform::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
        let block = crate::adapters::markdown_block(None, text);
        if linked || read(path)?.as_deref() == Some(block.as_str()) {
            continue;
        }
        write(path, &block)?;
        adopted.push(path.display().to_string());
    }
    Ok(adopted)
}

/// Fill in what `current` does not declare yet. Returns the keys added and
/// pushes the keys that differ into `conflicts`.
fn merge_agents(
    current: &mut AgentsConfig,
    imported: AgentsConfig,
    conflicts: &mut Vec<String>,
) -> Vec<String> {
    let mut added = Vec::new();
    fn fill<T: PartialEq>(
        slot: &mut Option<T>,
        value: Option<T>,
        key: &str,
        added: &mut Vec<String>,
        conflicts: &mut Vec<String>,
    ) {
        match (slot.as_ref(), value) {
            (_, None) => {}
            (None, Some(v)) => {
                *slot = Some(v);
                added.push(key.to_string());
            }
            (Some(c), Some(v)) if *c != v => conflicts.push(key.to_string()),
            _ => {}
        }
    }
    fn fill_map<T: PartialEq>(
        slot: &mut BTreeMap<String, T>,
        values: BTreeMap<String, T>,
        key: &str,
        added: &mut Vec<String>,
        conflicts: &mut Vec<String>,
    ) {
        for (k, v) in values {
            match slot.get(&k) {
                None => {
                    slot.insert(k.clone(), v);
                    added.push(format!("{key}.{k}"));
                }
                Some(c) if *c != v => conflicts.push(format!("{key}.{k}")),
                _ => {}
            }
        }
    }
    fill(
        &mut current.enabled,
        imported.enabled,
        "enabled",
        &mut added,
        conflicts,
    );
    fill(
        &mut current.instructions,
        imported.instructions,
        "instructions",
        &mut added,
        conflicts,
    );
    fill(
        &mut current.permissions,
        imported.permissions,
        "permissions",
        &mut added,
        conflicts,
    );
    fill_map(
        &mut current.models,
        imported.models,
        "models",
        &mut added,
        conflicts,
    );
    fill_map(
        &mut current.ai_providers,
        imported.ai_providers,
        "providers",
        &mut added,
        conflicts,
    );
    fill_map(
        &mut current.hooks,
        imported.hooks,
        "hooks",
        &mut added,
        conflicts,
    );
    fill_map(
        &mut current.packages,
        imported.packages,
        "packages",
        &mut added,
        conflicts,
    );
    added
}

fn read(path: &Path) -> Result<Option<String>, MusterError> {
    match crate::platform::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(MusterError::Operational(format!("{}: {e}", path.display()))),
    }
}

fn write(path: &Path, contents: &str) -> Result<(), MusterError> {
    let io =
        |p: &Path, e: std::io::Error| MusterError::Operational(format!("{}: {e}", p.display()));
    if let Some(parent) = path.parent() {
        crate::platform::fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
    }
    crate::platform::fs::write(path, contents).map_err(|e| io(path, e))
}

/// Merge proposals without overwriting existing endpoints. Only references survive detection.
fn merge_ai_providers(
    ctx: &mut Context,
    manifest: &mut Manifest,
    detected: BTreeMap<String, crate::adapters::config::AiProvider>,
) -> BTreeMap<String, Value> {
    let mut proposals = BTreeMap::new();
    for (id, provider) in detected {
        let action = match manifest.ai_providers.get(&id) {
            Some(current) if current == &provider => "unchanged",
            Some(_) => {
                conflict(
                    ctx,
                    "AI provider differs from the current manifest; kept as is".into(),
                    format!("providers.{id}"),
                );
                "conflict"
            }
            None => {
                manifest.ai_providers.insert(id.clone(), provider.clone());
                "add"
            }
        };
        let mut value = serde_json::to_value(provider).expect("AI provider JSON");
        value["action"] = json!(action);
        proposals.insert(id, value);
    }
    proposals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_secret_name() {
        assert_eq!(
            normalize_secret_name("claude/env/ANTHROPIC_AUTH_TOKEN"),
            Some("claude.env.ANTHROPIC_AUTH_TOKEN".to_string())
        );
        assert_eq!(
            normalize_secret_name("/env/marketingai/api/API_DOMAIN/"),
            Some("env.marketingai.api.API_DOMAIN".to_string())
        );
        assert_eq!(
            normalize_secret_name("SIMPLE_KEY"),
            Some("SIMPLE_KEY".to_string())
        );
        assert_eq!(normalize_secret_name(""), None);
        assert_eq!(normalize_secret_name("///"), None);
    }
}
