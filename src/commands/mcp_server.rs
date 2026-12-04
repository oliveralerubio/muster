//! `muster mcp-server`: manage the manifest's declared MCP servers
//! (`[mcp.<name>]`). The same tables power profiles (`[profiles.<n>.mcp]`);
//! these commands edit the fleet-wide declaration. In team mode only admins
//! change them. Env and header values are stored exactly as given, so secret
//! references (`native://group/name`) stay references; raw values are only
//! ever plain settings (e.g. `NODE_ENV=production`).

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::adapters::config::McpServer;
use crate::context::Context;
use crate::engine::diff::unified;
use crate::errors::MusterError;
use crate::machine;
use crate::manifest::{Manifest, FILE_NAME};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::secrets::SecretRef;
use crate::team;

pub(crate) const BUILTIN_STATUS: CommandSpec = CommandSpec {
    mutating: false,
    ..BUILTIN
};

const NAME: ParamSpec = ParamSpec {
    name: "name",
    about: "Server name (lowercase letters, digits and '-')",
    kind: ParamKind::String,
    required: true,
    positional: true,
};

pub const LIST: CommandSpec = CommandSpec {
    name: "mcp-server.list",
    about: "List the MCP servers declared in the manifest",
    params: &[],
    mutating: false,
    handler: list,
};

pub const ADD: CommandSpec = CommandSpec {
    name: "mcp-server.add",
    about: "Add or replace an MCP server ([mcp.<name>], command xor url)",
    params: &[
        NAME,
        ParamSpec {
            name: "command",
            about: "Stdio command to run (e.g. `npx`; arguments via --args)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "url",
            about: "Remote server URL (instead of --command)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "args",
            about: "Command argument (repeat; use --args=-y for a flag or --args '-c,SCRIPT' for a flag with a value)",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "env",
            about: "Environment entry KEY=VALUE (repeat; VALUE may be a secret reference)",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "runtime-secrets",
            about: "Inject stdio environment secrets when the server starts",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "no-runtime-secrets",
            about: "Remove runtime secret injection from an existing server",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "header",
            about: "Remote header KEY=VALUE (repeat; VALUE may be a secret reference)",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: add,
};

pub const RM: CommandSpec = CommandSpec {
    name: "mcp-server.rm",
    about: "Remove an MCP server from the manifest",
    params: &[NAME],
    mutating: true,
    handler: rm,
};

pub const BUILTIN: CommandSpec = CommandSpec {
    name: "mcp-server.builtin",
    about: "Show or change registration of Muster's built-in MCP server",
    params: &[
        ParamSpec {
            name: "on",
            about: "Register the built-in server on sync",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "off",
            about: "Remove the built-in server on sync",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: builtin,
};

pub const REVEAL: CommandSpec = CommandSpec {
    name: "mcp-server.reveal",
    about: "Add or remove a secret reference on the built-in MCP server's reveal list",
    params: &[
        ParamSpec {
            name: "reference",
            about: "Secret reference (e.g. native://ci/token)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "remove",
            about: "Remove the reference from the reveal list",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: reveal,
};

/// Team mode: declared MCP servers are part of the team profile.
fn actor(ctx: &Context, manifest: &Manifest) -> Result<Option<team::Actor>, MusterError> {
    if manifest.members.is_empty() {
        return Ok(None);
    }
    team::admin(manifest, &ctx.state_dir).map(Some)
}

fn commit(
    ctx: &mut Context,
    actor: Option<&team::Actor>,
    summary: &str,
) -> Result<(), MusterError> {
    match actor {
        Some(actor) => team::commit(ctx, actor, summary),
        None => crate::trust::commit(ctx, summary).map(|_| ()),
    }
}

fn server_name(params: &Params) -> Result<String, MusterError> {
    let name = params
        .get_string("name")
        .ok_or_else(|| MusterError::Usage("server name is required".into()))?;
    machine::validate_name(name)
}

/// `KEY=VALUE` entries → map. The value may be empty; the key may not.
fn pairs(params: &Params, param: &str) -> Result<BTreeMap<String, String>, MusterError> {
    let mut map = BTreeMap::new();
    for entry in params.get_list(param) {
        let Some((key, value)) = entry.split_once('=') else {
            return Err(MusterError::Usage(format!(
                "--{param} entries must be KEY=VALUE, got '{entry}'"
            )));
        };
        if key.is_empty() || key.trim() != key {
            return Err(MusterError::Usage(format!(
                "--{param} key must be a non-empty, untrimmed name, got '{key}'"
            )));
        }
        map.insert(key.to_owned(), value.to_owned());
    }
    Ok(map)
}

/// The server as TOML text, exactly what `muster.toml` stores under
/// `[mcp.<name>]`.
fn server_toml(server: &McpServer) -> String {
    toml::to_string_pretty(server).unwrap_or_default()
}

fn transport_of(server: &McpServer) -> &'static str {
    match server.transport() {
        Ok(crate::adapters::config::Transport::Stdio { .. }) => "stdio",
        Ok(crate::adapters::config::Transport::Remote { .. }) => "remote",
        Err(_) => "invalid",
    }
}

fn list(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let layers = crate::engine::layer::global_layers(
        &ctx.config_dir,
        &manifest,
        crate::machine::load_name(&ctx.state_dir).as_deref(),
    );
    let merged = crate::engine::layer::merge(&layers);
    let servers: Vec<_> = manifest
        .mcp
        .iter()
        .map(|(name, server)| {
            json!({
                "name": name,
                "server": server,
                "transport": transport_of(server),
                "enabled": merged.disabled("mcp", name, "").is_none(),
            })
        })
        .collect();
    let result = json!({ "servers": servers });
    Ok(super::text::human(
        ctx,
        result,
        super::text::mcp_server_list,
    ))
}

fn add(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let name = server_name(params)?;
    let command = params.get_string("command");
    let url = params.get_string("url");
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let previous = manifest.mcp.get(&name);
    let runtime_secrets = match (
        params.get_bool("runtime-secrets"),
        params.get_bool("no-runtime-secrets"),
    ) {
        (true, true) => {
            return Err(MusterError::Usage(
                "choose either --runtime-secrets or --no-runtime-secrets".into(),
            ));
        }
        (true, false) => Some(true),
        (false, true) => None,
        (false, false) => previous.and_then(|server| server.runtime_secrets),
    };
    let server = McpServer {
        command: command.map(str::to_owned),
        args: params.get_list("args"),
        env: pairs(params, "env")?,
        runtime_secrets,
        startup_timeout_sec: previous.and_then(|server| server.startup_timeout_sec),
        tool_timeout_sec: previous.and_then(|server| server.tool_timeout_sec),
        url: url.map(str::to_owned),
        headers: pairs(params, "header")?,
    };
    server
        .transport()
        .map_err(|why| MusterError::InvalidConfig {
            message: format!("MCP server '{name}' {why}"),
            path: Some(format!("{FILE_NAME}: mcp.{name}")),
        })?;

    let actor = actor(ctx, &manifest)?;
    let replaced = previous.is_some();
    let diff = unified(
        &previous.map(server_toml).unwrap_or_default(),
        &server_toml(&server),
        &format!("/{FILE_NAME}"),
        false,
    );
    let result = json!({
        "name": name,
        "server": server,
        "transport": transport_of(&server),
        "replaced": replaced,
        "diff": diff,
    });
    if ctx.dry_run {
        return Ok(result);
    }
    ctx.confirm(&format!("Set MCP server '{name}'?"))?;
    manifest.mcp.insert(name.clone(), server);
    manifest.save(&ctx.config_dir)?;
    commit(
        ctx,
        actor.as_ref(),
        &format!("feat(mcp): set MCP server {name}"),
    )?;
    Ok(result)
}

fn rm(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let name = server_name(params)?;
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let actor = actor(ctx, &manifest)?;
    if !manifest.mcp.contains_key(&name) {
        return Err(MusterError::Usage(format!(
            "MCP server '{name}' is not declared"
        )));
    }
    ctx.confirm(&format!("Remove MCP server '{name}'?"))?;

    let result = json!({ "removed": name });
    if ctx.dry_run {
        return Ok(result);
    }
    manifest.mcp.remove(&name);
    manifest.save(&ctx.config_dir)?;
    commit(
        ctx,
        actor.as_ref(),
        &format!("feat(mcp): remove MCP server {name}"),
    )?;
    Ok(result)
}

fn builtin(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let current = manifest.registers_builtin_mcp();
    let register = match (params.get_bool("on"), params.get_bool("off")) {
        (true, true) => return Err(MusterError::Usage("choose either --on or --off".into())),
        (false, false) => return Ok(json!({ "register": current })),
        (on, _) => on,
    };
    let actor = actor(ctx, &manifest)?;
    let result = json!({ "register": register, "changed": current != register });
    if current == register || ctx.dry_run {
        return Ok(result);
    }
    let action = if register { "enable" } else { "disable" };
    ctx.confirm(&format!(
        "{} Muster's built-in MCP server?",
        if register { "Enable" } else { "Disable" }
    ))?;
    manifest
        .mcp_server
        .get_or_insert_with(Default::default)
        .register = Some(register);
    manifest.save(&ctx.config_dir)?;
    commit(
        ctx,
        actor.as_ref(),
        &format!("feat(mcp): {action} built-in server"),
    )?;
    Ok(result)
}

fn reveal(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let raw = params
        .get_string("reference")
        .ok_or_else(|| MusterError::Usage("secret reference is required".into()))?;
    let reference = SecretRef::parse(raw)?;
    let path = ctx.config_dir.join(FILE_NAME);
    let previous = crate::platform::fs::read_to_string(&path)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))?;
    let mut manifest = Manifest::parse(&previous, &path.display().to_string())?;
    let actor = actor(ctx, &manifest)?;
    let allow = !params.get_bool("remove");
    let reveal = &mut manifest
        .mcp_server
        .get_or_insert_with(Default::default)
        .reveal;
    let listed = reveal.iter().any(|entry| entry == reference.as_str());
    let changed = listed != allow;
    let result = json!({
        "reference": reference.as_str(),
        "allowed": allow,
        "changed": changed,
    });
    if !changed || ctx.dry_run {
        return Ok(result);
    }

    let action = if allow { "Allow" } else { "Disallow" };
    ctx.confirm(&format!("{action} MCP to reveal {reference}?"))?;
    if allow {
        reveal.push(reference.as_str().to_owned());
    } else {
        reveal.retain(|entry| entry != reference.as_str());
    }

    let previous_state = crate::fleet_state::FleetState::load(&ctx.config_dir)?;
    manifest.save(&ctx.config_dir)?;
    if let Err(error) = commit(
        ctx,
        actor.as_ref(),
        &format!("feat(mcp): {action} reveal of {reference}"),
    ) {
        // Roll back an unsigned edit. A Git failure after sealing leaves the
        // manifest and its new signature together so the commit can be retried.
        if crate::fleet_state::FleetState::load(&ctx.config_dir)? == previous_state {
            crate::manifest::write_atomic(&path, previous.as_bytes()).map_err(|e| {
                MusterError::Operational(format!(
                    "{error}. Could not restore {}: {e}",
                    path.display()
                ))
            })?;
        }
        return Err(error);
    }
    Ok(result)
}
