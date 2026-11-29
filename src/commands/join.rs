//! `muster join <git-url>`: set up a second machine in one step. Pulls the
//! fleet's config repo (pinning its signer exactly like `muster sync --remote
//! <url> --pull`) and publishes this machine's enrollment request (`muster
//! enroll`), so an enrolled machine only has to run `muster approve`.

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::fleet_state::{FleetState, TrustAnchor};
use crate::identity::Identity;
use crate::machine;
use crate::manifest::Manifest;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

use super::text;

pub const SPEC: CommandSpec = CommandSpec {
    name: "join",
    about: "Join an existing fleet from its Git remote and request enrollment, in one step",
    params: &[
        ParamSpec {
            name: "remote",
            about: "Git URL of the fleet's config repo (`muster trust show` on an enrolled \
                    machine prints the full command)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "name",
            about: "Name of this machine in the fleet [default: hostname]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: run,
};

/// `join` only sets up a machine with no Muster config: anything already
/// here (a config, a pin, a signed state, or config history) is refused
/// before a byte is pulled. A repo left empty by a refused join is fine.
pub(crate) fn preflight(ctx: &Context) -> Result<(), MusterError> {
    let has_config = ctx.config_dir.join(crate::manifest::FILE_NAME).exists()
        || ctx.config_dir.join(crate::fleet_state::STATE_FILE).exists()
        || crate::git::head_commit_opt(&ctx.config_dir).is_some();
    if has_config || TrustAnchor::load(&ctx.state_dir)?.is_some() {
        return Err(MusterError::Usage(format!(
            "this machine already has a Muster config ({}); `muster join` only sets up a \
             machine that has none. Run `muster status` to see whether it is enrolled, `muster \
             enroll` to publish its enrollment request again, or `muster sync --remote <url> \
             --pull --expect-signer <fingerprint>` to replace this machine's own config with \
             the fleet's",
            ctx.config_dir.display()
        )));
    }
    Ok(())
}

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let remote = params
        .get_string("remote")
        .ok_or_else(|| MusterError::Usage("the fleet's Git URL is required".into()))?
        .to_string();
    let name = match params.get_string("name") {
        Some(n) => machine::validate_name(n)?,
        None => machine::default_name(),
    };
    preflight(ctx)?;
    let shown = text::display_url(&remote);
    if ctx.dry_run {
        let result = json!({
            "dry_run": true,
            "joined": false,
            "enrolled": false,
            "remote": shown,
            "machine": name,
            "recipient": Value::Null,
            "pushed": false,
            "next": [format!("run `muster join {shown} --name {name}` without --dry-run")],
        });
        return Ok(text::human(ctx, result, text::join));
    }

    let mut pull = Params::default();
    pull.set("remote", Value::from(remote.as_str()));
    pull.set("pull", Value::Bool(true));
    let transport = super::sync::join_pull(ctx, &pull)?;
    let signer = FleetState::load(&ctx.config_dir)?
        .map(|state| crate::signing::fingerprint(&state.payload.signer));

    let manifest = Manifest::load(&ctx.config_dir)?;
    let identity = Identity::load(&ctx.state_dir).ok();
    let member = identity.as_ref().and_then(|id| {
        manifest
            .machines
            .iter()
            .find(|(_, m)| m.recipient == id.recipient())
            .map(|(n, _)| n.clone())
    });
    if let Some(member) = member {
        let result = json!({
            "joined": true,
            "enrolled": false,
            "status": "member",
            "remote": shown,
            "machine": member,
            "recipient": identity.map(|id| id.recipient()),
            "pushed": false,
            "signer_fingerprint": signer,
            "transport": transport,
            "next": ["run `muster sync` to apply the fleet's configuration on this machine"],
        });
        return Ok(text::human(ctx, result, text::join));
    }
    if manifest.machines.contains_key(&name) {
        return Err(MusterError::Usage(format!(
            "the fleet already has a machine named '{name}'. This machine pulled and pinned \
             the fleet; request enrollment under another name with `muster enroll --name \
             <name>`"
        )));
    }

    let request = super::enroll::request(ctx, Some(&name))?;
    let pushed = request["pushed"] == true;
    let mut next = Vec::new();
    if !pushed {
        next.push(
            "run `muster sync --push` once the remote is reachable to publish the request"
                .to_string(),
        );
    }
    next.push(format!(
        "run `muster approve {name}` on a machine that is already in the fleet"
    ));
    next.push("then run `muster sync` here".to_string());
    let result = json!({
        "joined": true,
        "enrolled": true,
        "status": "pending",
        "remote": shown,
        "machine": name,
        "recipient": request["recipient"],
        "pushed": pushed,
        "request_path": request["request_path"],
        "signer_fingerprint": signer,
        "transport": transport,
        "next": next,
    });
    Ok(text::human(ctx, result, text::join))
}
