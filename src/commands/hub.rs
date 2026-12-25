//! `muster hub invite` and `muster hub serve`: the first machine serves the fleet
//! to the machines it invites (see `crate::hub`), so adding a machine is one
//! pasted line with no Git hosting, account or SSH key.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::context::{Context, Globals};
use crate::errors::MusterError;
use crate::fleet::EnrollmentRequest;
use crate::fleet_state::FleetState;
use crate::git;
use crate::hub;
use crate::identity::Identity;
use crate::machine;
use crate::manifest::Manifest;
use crate::output::Format;
use crate::registry::{CommandSpec, Params};

/// The installer a new machine runs; `MUSTER_INSTALL_URL` points tests at a copy.
const INSTALL_URL: &str = "https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh";

pub const INVITE: CommandSpec = CommandSpec {
    name: "hub.invite",
    about: "Print the one command that adds another machine to this fleet (valid once, for an \
            hour; this machine serves the fleet to it, no Git remote needed)",
    params: &[],
    mutating: true,
    handler: invite,
};

pub const START: CommandSpec = CommandSpec {
    name: "start",
    about: "Set up this machine with no questions: create the fleet (importing what your agents \
            already use), apply it, and print the one command that adds your next machine",
    params: &[],
    mutating: false,
    handler: start,
};

pub const SERVE: CommandSpec = CommandSpec {
    name: "hub.serve",
    about:
        "Serve this fleet to invited machines (started in the background by `muster hub invite` \
            and `muster sync`)",
    params: &[],
    mutating: false,
    handler: serve,
};

/// Internal spec for the hub's own approval run (lock and trust guard).
const ADMIT: CommandSpec = CommandSpec {
    name: "hub.admit",
    about: "",
    params: &[],
    mutating: true,
    handler: |_, _| Ok(Value::Null),
};

fn member_name(ctx: &Context, manifest: &Manifest) -> Result<String, MusterError> {
    let me = Identity::load(&ctx.state_dir)?;
    manifest
        .machines
        .iter()
        .find(|(_, m)| m.recipient == me.recipient())
        .map(|(name, _)| name.clone())
        .ok_or_else(|| {
            MusterError::Security(
                "this machine is not a fleet member yet, so it cannot invite others".into(),
            )
        })
}

/// Makes the hub's bare repository this fleet's `origin` (a fleet that
/// already syncs through another remote keeps it and is told how to join).
fn adopt_hub(ctx: &Context) -> Result<(), MusterError> {
    let repo = hub::prepare(&ctx.state_dir)?;
    let repo_text = repo.to_string_lossy().into_owned();
    if git::has_remote(&ctx.config_dir) {
        let url = git::remote_url(&ctx.config_dir)?;
        if url != repo_text {
            return Err(MusterError::Usage(format!(
                "this fleet already syncs through {}; on the other machine run `muster join {}`",
                super::text::display_url(&url),
                super::text::shell_word(&super::text::display_url(&url))
            )));
        }
    } else {
        git::set_remote(&ctx.config_dir, &repo_text)?;
    }
    git::commit_if_configured(&ctx.config_dir, "chore: muster config")?;
    git::push(&ctx.config_dir)
}

fn invite(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let me = member_name(ctx, &manifest)?;
    if ctx.dry_run {
        return Ok(json!({"dry_run": true, "machine": me}));
    }
    adopt_hub(ctx)?;
    let port = hub::ensure_running(&ctx.config_dir, &ctx.state_dir)?;
    let (ticket, expires) = hub::issue_ticket(&ctx.state_dir, port)?;
    let ticket_text = ticket.encode();
    let install = std::env::var("MUSTER_INSTALL_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| INSTALL_URL.to_string());
    // The invite rides in the environment: never in a process's arguments.
    let env = super::join::INVITE_ENV;
    let command = format!("curl -fsSL {install} | {env}={ticket_text} sh");
    let result = json!({
        "machine": me,
        "ticket": ticket_text,
        "command": command,
        "join": format!("{env}={ticket_text} muster join"),
        "expires_at": expires,
        "addresses": ticket.addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
        "port": port,
    });
    Ok(super::text::human(ctx, result, |r| {
        format!(
            "To add another machine, run this there (works once, for the next hour):\n\n  {}\n\n\
             It installs Muster, joins this fleet and syncs its skills and secrets. \
             Muster already installed there? Run `{}` instead.\n",
            r["command"].as_str().unwrap_or_default(),
            r["join"].as_str().unwrap_or_default()
        )
    }))
}

/// Minutes between background syncs `start` and an invite join set up.
pub(crate) const SCHEDULE_MINUTES: i64 = 15;

/// `schedule enable` with the interval new machines get.
pub(crate) fn schedule_params() -> Params {
    let mut params = Params::default();
    params.set("interval", Value::from(SCHEDULE_MINUTES));
    params
}

/// Runs `spec` as its own command (own lock and trust checks) and returns its
/// result, or its diagnostics as the error.
fn run_step(
    ctx: &Context,
    spec: &'static CommandSpec,
    params: &Params,
) -> Result<Value, MusterError> {
    let globals = Globals {
        config: Some(ctx.config_dir.clone()),
        format: Some(Format::Json),
        yes: true,
        quiet: true,
        ..Default::default()
    };
    let (envelope, _) = crate::cli::execute(spec, globals, params, false);
    if envelope.ok {
        return Ok(envelope.result);
    }
    let message = envelope
        .diagnostics
        .iter()
        .filter(|d| d.severity == crate::output::Severity::Error)
        .map(|d| d.message.clone())
        .collect::<Vec<_>>()
        .join("; ");
    Err(MusterError::Operational(format!(
        "`muster {}` failed: {message}",
        spec.name.replace('.', " ")
    )))
}

fn start(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let fresh = !ctx.config_dir.join(crate::manifest::FILE_NAME).exists();
    if ctx.dry_run {
        return Ok(json!({"dry_run": true, "create": fresh}));
    }
    let mut created = Value::Null;
    if fresh {
        ctx.progress("Creating your fleet...");
        let mut init = Params::default();
        init.set("import", Value::Bool(true));
        init.set("only-detected", Value::Bool(true));
        created = run_step(ctx, &super::init::SPEC, &init)?;
    }
    // From here on a failure must still show the recovery key init returned:
    // it is never printed again.
    let rest = (|| -> Result<(Value, bool), MusterError> {
        if fresh {
            run_step(ctx, &super::sync::SPEC, &Params::default())?;
        }
        let invite = run_step(ctx, &INVITE, &Params::default())?;
        let scheduled = run_step(ctx, &super::schedule::ENABLE, &schedule_params())
            .is_ok_and(|r| r["enabled"] == true);
        Ok((invite, scheduled))
    })();
    let (invite, scheduled, error) = match rest {
        Ok((invite, scheduled)) => (invite, scheduled, None),
        Err(e) if fresh => {
            ctx.mark_failed();
            (Value::Null, false, Some(e.to_string()))
        }
        Err(e) => return Err(e),
    };
    let import = &created["import"];
    let count = |v: &Value| v.as_array().map_or(0, Vec::len);
    let result = json!({
        "created": fresh,
        "machine": invite["machine"].as_str().map(str::to_owned).unwrap_or_else(|| {
            created["machine"]["name"].as_str().unwrap_or_default().to_string()
        }),
        "config_path": ctx.config_dir,
        "recovery_key": created["recovery_key"],
        "recovery_key_file": created["recovery_key_file"],
        "imported": {
            "agents": import["agents"],
            "skills": count(&import["skills"]["imported"]),
            "mcp_servers": count(&import["mcp"]),
            "subagents": count(&import["subagents"]),
        },
        "invite": invite,
        "scheduled": scheduled,
        "error": error,
    });
    Ok(super::text::human(ctx, result, start_text))
}

fn start_text(r: &Value) -> String {
    let mut t = String::new();
    let machine = r["machine"].as_str().unwrap_or_default();
    if r["created"] == true {
        t.push_str(&format!("Muster is set up on '{machine}'.\n"));
        let agents: Vec<&str> = r["imported"]["agents"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !agents.is_empty() {
            t.push_str(&format!(
                "Imported from {}: {} skill(s), {} MCP server(s), {} subagent(s).\n",
                agents.join(", "),
                r["imported"]["skills"],
                r["imported"]["mcp_servers"],
                r["imported"]["subagents"]
            ));
        }
        if let Some(key) = r["recovery_key"].as_str() {
            t.push_str(&format!(
                "\nRecovery key (shown once, never stored; keep it offline, it can rescue the \
                 fleet if every machine is lost):\n  {key}\n"
            ));
        } else if let Some(file) = r["recovery_key_file"].as_str() {
            t.push_str(&format!(
                "\nRecovery key saved to {file}; move it offline and delete the file.\n"
            ));
        }
    } else {
        t.push_str(&format!("Muster is already set up on '{machine}'.\n"));
    }
    if r["scheduled"] == true {
        t.push_str(&format!(
            "It syncs on its own every {SCHEDULE_MINUTES} minutes.\n"
        ));
    }
    if let Some(error) = r["error"].as_str() {
        t.push_str(&format!(
            "\nThe fleet is created, but no invite could be made: {error}\nFix that, then run \
             `muster hub invite`.\n"
        ));
        return t;
    }
    t.push_str(&format!(
        "\nTo add another machine, run this there (works once, for the next hour):\n\n  {}\n",
        r["invite"]["command"].as_str().unwrap_or_default()
    ));
    t
}

fn serve(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    Manifest::load(&ctx.config_dir)?;
    let admit: Arc<hub::Admit> = Arc::new(admit);
    hub::serve(ctx.config_dir.clone(), ctx.state_dir.clone(), admit)?;
    Ok(Value::Null)
}

/// Writes and approves the enrollment request a ticket holder sent, as this
/// (member) machine. Returns the machine's name and the fleet signer.
fn admit(config_dir: &Path, request: Value, readmit: bool) -> Result<Value, MusterError> {
    let mut req: EnrollmentRequest = serde_json::from_value(request)
        .map_err(|e| MusterError::Usage(format!("malformed enrollment request: {e}")))?;
    req.recipient
        .parse::<age::x25519::Recipient>()
        .map_err(|_| MusterError::Usage("the enrollment request has an invalid age key".into()))?;
    let signing_key = req.signing_key.clone().unwrap_or_default();
    crate::signing::parse_public(&signing_key)?;
    if req.nonce.len() < 16 || !req.approvals.is_empty() {
        return Err(MusterError::Usage("malformed enrollment request".into()));
    }
    req.host = None;
    req.role = None;
    req.profile = None;
    req.member = None;
    let wanted = machine::validate_name(&req.name).unwrap_or_else(|_| "machine".to_string());

    // No `yes`: admitting a machine approves nothing else on this one.
    let globals = Globals {
        config: Some(config_dir.to_path_buf()),
        format: Some(Format::Json),
        quiet: true,
        ..Default::default()
    };
    let (envelope, _) = crate::cli::execute_with(
        &ADMIT,
        globals,
        false,
        (None, None, false, false, false),
        false,
        |ctx| {
            // Machines that joined push here: start from what they pushed
            // (verified, like any pull), or publishing the approval fails.
            super::sync::pull_verified(ctx)?;
            let manifest = Manifest::load(&ctx.config_dir)?;
            member_name(ctx, &manifest)?;
            let existing = manifest
                .machines
                .iter()
                .find(|(_, m)| m.recipient == req.recipient)
                .map(|(name, _)| name.clone());
            let name = match (existing, readmit) {
                (Some(name), true) => name,
                (None, true) => {
                    return Err(MusterError::Security(
                        "this machine is no longer in the fleet".into(),
                    ))
                }
                (Some(_), false) => {
                    return Err(MusterError::Usage(
                        "this machine is already in the fleet".into(),
                    ))
                }
                (None, false) => {
                    let name = free_name(&manifest, &ctx.config_dir, &wanted, &req.recipient)?;
                    req.name = name.clone();
                    req.save(&ctx.config_dir)?;
                    git::commit_if_configured(
                        &ctx.config_dir,
                        &format!("chore(fleet): enrollment request for {name}"),
                    )?;
                    let mut params = Params::default();
                    params.set("name", Value::from(name.as_str()));
                    let approved = super::approve::approve_with_identity(ctx, &params, None)?;
                    if approved["status"] == "pending" {
                        return Err(MusterError::Security(
                            "this fleet needs more than one admin approval; approve the machine \
                             with `muster approve`"
                                .into(),
                        ));
                    }
                    name
                }
            };
            // One more try when a machine pushed meanwhile.
            let pushed = git::push(&ctx.config_dir).is_ok()
                || (super::sync::pull_verified(ctx).is_ok() && git::push(&ctx.config_dir).is_ok());
            let state = FleetState::load(&ctx.config_dir)?
                .ok_or_else(|| MusterError::Operational("the fleet has no signed state".into()))?;
            // What this machine approved itself: the new machine applies
            // exactly that code without asking, and nothing else.
            let approved = crate::engine::global_approved(&ctx.state_dir)?;
            Ok(json!({
                "machine": name,
                "signer": state.payload.signer,
                "head": git::head_commit(&ctx.config_dir)?,
                "approved": approved,
                "pushed": pushed,
            }))
        },
    );
    if !envelope.ok {
        let message = envelope
            .diagnostics
            .iter()
            .filter(|d| d.severity == crate::output::Severity::Error)
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(MusterError::Operational(message));
    }
    Ok(envelope.result)
}

/// `wanted`, or `wanted-2`, `wanted-3`, ... when another machine has it.
fn free_name(
    manifest: &Manifest,
    config_dir: &Path,
    wanted: &str,
    recipient: &str,
) -> Result<String, MusterError> {
    for n in 1..100 {
        let name = if n == 1 {
            wanted.to_string()
        } else {
            format!("{wanted}-{n}")
        };
        if manifest.machines.contains_key(&name) {
            continue;
        }
        match EnrollmentRequest::load(config_dir, &name) {
            Ok(existing) if existing.recipient != recipient => continue,
            _ => return Ok(name),
        }
    }
    Err(MusterError::Usage(format!(
        "too many machines are named '{wanted}'"
    )))
}
