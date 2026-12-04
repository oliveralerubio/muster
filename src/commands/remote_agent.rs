//! `muster remote-agent add|list|revoke`: identities for agents that connect
//! to `muster mcp --http` from elsewhere (Claude web, Hermes, OpenClaw, your
//! own agents). The id is declared in `muster.toml` `remote_agents` so allow
//! lists can name it; the token is shown once and only its hash is kept, in
//! this machine's local state.

use serde_json::{json, Value};

use crate::broker::local::LocalIdentities;
use crate::context::Context;
use crate::errors::MusterError;
use crate::manifest::{validate_remote_agent_id, Manifest};
use crate::output::Format;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

const ID: ParamSpec = ParamSpec {
    name: "id",
    about: "Identity id in kebab-case, e.g. claude-web",
    kind: ParamKind::String,
    required: true,
    positional: true,
};

pub const ADD: CommandSpec = CommandSpec {
    name: "remote-agent.add",
    about: "Create a remote agent identity and print its bearer token once",
    params: &[
        ID,
        ParamSpec {
            name: "label",
            about: "Human-readable label, e.g. \"Claude web (sales)\"",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "rotate",
            about: "Replace the token of an active identity (the old one stops working)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: add,
};

pub const LIST: CommandSpec = CommandSpec {
    name: "remote-agent.list",
    about: "List remote agent identities (never their tokens)",
    params: &[],
    mutating: false,
    handler: list,
};

pub const REVOKE: CommandSpec = CommandSpec {
    name: "remote-agent.revoke",
    about: "Revoke a remote agent identity; its next request is refused",
    params: &[ID],
    mutating: true,
    handler: revoke,
};

fn required<'p>(params: &'p Params, name: &str) -> Result<&'p str, MusterError> {
    params
        .get_string(name)
        .ok_or_else(|| MusterError::Usage(format!("{name} is required")))
}

fn add(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let id = required(params, "id")?;
    validate_remote_agent_id(id).map_err(MusterError::Usage)?;
    let label = params.get_string("label").unwrap_or("").trim();
    if label.chars().count() > 100 || label.chars().any(char::is_control) {
        return Err(MusterError::Usage(
            "label must be at most 100 characters without control characters".into(),
        ));
    }
    let rotate = params.get_bool("rotate");
    ctx.confirm(&format!(
        "Create a token for remote agent `{id}`? It is shown once."
    ))?;
    if ctx.dry_run {
        return Ok(json!({ "dry_run": true, "id": id }));
    }
    let identities = LocalIdentities::new(&ctx.state_dir);
    if let Some(existing) = identities.get(id)? {
        if existing.active() && !rotate {
            return Err(MusterError::Usage(format!(
                "remote agent `{id}` already has an active token; pass --rotate to replace it"
            )));
        }
    }
    // Declare the id first, through the signed publication circuit, so allow
    // lists may name it on every machine.
    let mut manifest = Manifest::load(&ctx.config_dir)?;
    let mut declared_now = false;
    if !manifest.remote_agents.iter().any(|r| r == id) {
        let path = ctx.config_dir.join(crate::manifest::FILE_NAME);
        let original = crate::platform::fs::read_to_string(&path).ok();
        manifest.remote_agents.push(id.to_owned());
        manifest.save(&ctx.config_dir)?;
        if let Err(e) = crate::trust::commit(ctx, &format!("feat(remote-agent): declare {id}")) {
            if let Some(text) = original {
                let _ = crate::platform::fs::write(&path, text);
            }
            return Err(e);
        }
        declared_now = true;
    }
    let (record, token) = identities.issue(id, label, rotate)?;
    crate::audit::record(&ctx.state_dir, "remote-agent.add", id)?;
    let mut result = record.to_json();
    result["token"] = json!(token);
    result["declared"] = json!(declared_now);
    result["header"] = json!("Authorization: Bearer <token>");
    if ctx.format == Format::Text {
        return Ok(Value::String(format!(
            "Remote agent `{id}` is active.\n\nToken (shown once, copy it now):\n  {token}\n\n\
             The agent sends it as `Authorization: Bearer <token>` to `muster mcp --http`.\n\
             Grant it a secret with `muster secret allow <reference> --entry {id}`.\n"
        )));
    }
    Ok(result)
}

fn list(ctx: &mut Context, _: &Params) -> Result<Value, MusterError> {
    let records = LocalIdentities::new(&ctx.state_dir).list()?;
    let declared = Manifest::load(&ctx.config_dir)
        .map(|m| m.remote_agents)
        .unwrap_or_default();
    let mut agents: Vec<Value> = records.iter().map(|r| r.to_json()).collect();
    for id in &declared {
        if !records.iter().any(|r| &r.id == id) {
            agents.push(json!({
                "id": id,
                "label": "",
                "status": "declared",
                "created_at": null,
                "last_used_at": null,
                "revoked_at": null,
            }));
        }
    }
    if ctx.format == Format::Text {
        if agents.is_empty() {
            return Ok(Value::String(
                "No remote agents. Create one with `muster remote-agent add <id>`.".into(),
            ));
        }
        let mut text = String::new();
        for agent in &agents {
            text.push_str(&format!(
                "{}  {}  last used {}{}\n",
                agent["id"].as_str().unwrap_or_default(),
                agent["status"].as_str().unwrap_or_default(),
                agent["last_used_at"].as_str().unwrap_or("never"),
                agent["label"]
                    .as_str()
                    .filter(|l| !l.is_empty())
                    .map(|l| format!("  ({l})"))
                    .unwrap_or_default(),
            ));
        }
        return Ok(Value::String(text));
    }
    Ok(json!({ "agents": agents }))
}

fn revoke(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let id = required(params, "id")?;
    ctx.confirm(&format!(
        "Revoke remote agent `{id}`? Its next request is refused."
    ))?;
    if ctx.dry_run {
        return Ok(json!({ "dry_run": true, "id": id }));
    }
    let record = LocalIdentities::new(&ctx.state_dir).revoke(id)?;
    crate::audit::record(&ctx.state_dir, "remote-agent.revoke", id)?;
    if ctx.format == Format::Text {
        return Ok(Value::String(format!(
            "Remote agent `{id}` is revoked. Issue a new token with `muster remote-agent add {id}`.\n"
        )));
    }
    Ok(record.to_json())
}
