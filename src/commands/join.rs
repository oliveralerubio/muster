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
/// in the config directory (files, a config, a signed state, or config
/// history) or a pin is refused before a byte is pulled, so undoing a
/// refused join can never touch the user's own files. A repo left empty by
/// a refused join (only `.git`) is fine.
pub(crate) fn preflight(ctx: &Context) -> Result<(), MusterError> {
    let has_files = std::fs::read_dir(&ctx.config_dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name() != std::ffi::OsStr::new(".git"))
    });
    let has_config = has_files
        || ctx.config_dir.join(crate::manifest::FILE_NAME).exists()
        || ctx.config_dir.join(crate::fleet_state::STATE_FILE).exists()
        // Only this directory's own repo: a parent checkout's history is not
        // a Muster config.
        || (crate::git::is_repo(&ctx.config_dir)
            && crate::git::head_commit_opt(&ctx.config_dir).is_some());
    if has_config || TrustAnchor::load(&ctx.state_dir)?.is_some() {
        return Err(MusterError::Usage(format!(
            "this machine already has a Muster config or other files in {}; `muster join` \
             only sets up a machine whose config directory is empty. Run `muster status` to see whether it is enrolled, `muster \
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
            "next": [format!(
                "run `muster join {} --name {name}` without --dry-run",
                text::shell_word(&shown)
            )],
        });
        return Ok(text::human(ctx, result, text::join));
    }

    let mut pull = Params::default();
    pull.set("remote", Value::from(remote.as_str()));
    pull.set("pull", Value::Bool(true));
    let transport = super::sync::join_pull(ctx, &pull)?;
    // `join` is the path for a signed fleet: a repo without a signed state
    // gives this machine nothing to pin, so it is refused and undone instead
    // of being enrolled into on trust.
    let state = FleetState::load(&ctx.config_dir)?;
    let (Some(state), true) = (state, TrustAnchor::load(&ctx.state_dir)?.is_some()) else {
        let restored = crate::git::restore_after_pull(&ctx.config_dir, None);
        return Err(MusterError::Security(format!(
            "the repo at {shown} has no signed fleet state this machine can pin, so `muster \
             join` refuses it{}. Check the URL, and run `muster trust show` on a machine already \
             in that fleet",
            match restored {
                Ok(()) => "; the pulled changes were discarded".to_string(),
                Err(e) => format!("; the pulled changes could not be discarded ({e})"),
            }
        )));
    };
    let signer = Some(crate::signing::fingerprint(&state.payload.signer));
    // A governance change short of its admin signatures is not accepted:
    // like `enroll`, `join` publishes nothing against it.
    if ctx.governance_pending {
        return Err(MusterError::Security(format!(
            "this machine pulled and pinned the fleet's last accepted state, but the repo holds \
             a governance change that has not gathered enough admin signatures, so no \
             enrollment request was published. Once an admin completes it with `muster trust \
             cosign`, run `muster sync --pull` and then `muster enroll --name {name}` here"
        )));
    }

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
