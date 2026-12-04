//! `muster join <git-url | invitation link>`: set up a second machine in one
//! step. Pulls the fleet's config repo (pinning its signer exactly like
//! `muster sync --remote <url> --pull`) and publishes this machine's
//! enrollment request (`muster enroll`), so an enrolled machine only has to
//! run `muster approve`.
//!
//! With an invitation link (`muster invite`) the link names the remote and the
//! signer, the request carries the invitation's proof, and `join` waits for
//! the inviting admin's machine to approve it, then runs the first `sync`:
//! one command from an empty machine to configured agents with the group's
//! secrets.

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::fleet_state::{FleetState, TrustAnchor};
use crate::identity::Identity;
use crate::machine;
use crate::manifest::Manifest;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

use crate::invite::Token;

use super::text;

/// Environment variable that carries an invite, so it stays out of argv.
pub const INVITE_ENV: &str = "MUSTER_INVITE";

pub const SPEC: CommandSpec = CommandSpec {
    name: "join",
    about: "Join an existing fleet from its Git remote and request enrollment, in one step",
    params: &[
        ParamSpec {
            name: "remote",
            about: "Invitation link from `muster invite`, a machine invite (`mj1...`) from \
                    `muster hub invite`, or the Git URL of the fleet's config repo (`muster \
                    trust show` on an enrolled machine prints the full command) [default: \
                    $MUSTER_INVITE]",
            kind: ParamKind::String,
            required: false,
            positional: true,
        },
        ParamSpec {
            name: "name",
            about: "Name of this machine in the fleet [default: hostname]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "wait",
            about: "With an invitation: seconds to wait for the approval before giving up \
                    [default: 600]",
            kind: ParamKind::Int,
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
    let has_files = crate::platform::fs::read_dir(&ctx.config_dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name() != std::ffi::OsStr::new(".git"))
    });
    let has_config = has_files
        || crate::platform::exists(&ctx.config_dir.join(crate::manifest::FILE_NAME))
        || crate::platform::exists(&ctx.config_dir.join(crate::fleet_state::STATE_FILE))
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
    // An invite in the environment never shows up in the process list.
    let given = params
        .get_string("remote")
        .map(str::to_owned)
        .or_else(|| {
            crate::platform::env::var(INVITE_ENV)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .ok_or_else(|| {
            MusterError::Usage(format!(
                "name the fleet's Git URL, invitation link or invite, or set {INVITE_ENV}"
            ))
        })?;
    let invite = if Token::looks_like(&given) {
        Some(Token::parse(&given).ok_or_else(|| {
            MusterError::Usage(
                "this invitation link is incomplete or damaged; copy it again whole, or ask the \
                 admin for a new one with `muster invite`"
                    .into(),
            )
        })?)
    } else {
        None
    };
    let remote = invite.as_ref().map_or(given, |t| t.r.clone());
    let name = match params.get_string("name") {
        Some(n) => machine::validate_name(n)?,
        None => machine::default_name(),
    };
    if let Some(token) = &invite {
        // The link names the fleet signer: the same pin `--expect-signer`
        // gives, delivered by the admin who issued the invitation.
        if ctx.expect_signer.is_none() {
            ctx.expect_signer = Some(token.s.clone());
        }
        if resumable(ctx, token) {
            return invited(ctx, params, token, &remote, &name, Value::Null);
        }
    }
    #[cfg(feature = "native")]
    if crate::hub::is_ticket(&remote) {
        // A join through this hub that stopped after the hub admitted this
        // machine (config or pin already written) picks up where it stopped.
        let resuming = crate::hub::Ticket::decode(&remote)
            .is_ok_and(|t| crate::hub::joined_through(&ctx.state_dir, &t))
            && crate::git::remote_url(&ctx.config_dir)
                .map_or(true, |url| url.starts_with(crate::hub::URL_SCHEME));
        if !resuming {
            preflight(ctx)?;
        }
        return join_with_ticket(ctx, &remote, &name);
    }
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
    if let Some(token) = &invite {
        return invited(ctx, params, token, &remote, &name, transport);
    }
    if manifest.machines.contains_key(&name) {
        return Err(MusterError::Usage(format!(
            "the fleet already has a machine named '{name}'. This machine pulled and pinned \
             the fleet; request enrollment under another name with `muster enroll --name \
             <name>`"
        )));
    }

    let request = super::enroll::request(ctx, Some(&name), None)?;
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

/// A machine that already pulled this invitation's fleet (an earlier `join`
/// with the same link stopped while waiting) picks up where it stopped
/// instead of being refused as "not empty".
fn resumable(ctx: &Context, token: &Token) -> bool {
    let pinned = FleetState::load(&ctx.config_dir)
        .ok()
        .flatten()
        .is_some_and(|state| crate::signing::signer_matches(&token.s, &state.payload.signer))
        && TrustAnchor::load(&ctx.state_dir).ok().flatten().is_some();
    pinned && crate::git::remote_url(&ctx.config_dir).is_ok_and(|url| url == token.r)
}

/// The invitation path after the fleet was pulled and pinned: publish the
/// request with the invitation's proof, wait for the admin machine to
/// approve it, then apply the fleet's configuration.
fn invited(
    ctx: &mut Context,
    params: &Params,
    token: &Token,
    remote: &str,
    name: &str,
    transport: Value,
) -> Result<Value, MusterError> {
    let shown = text::display_url(remote);
    let resuming = transport.is_null();
    if resuming {
        // An earlier run may have been approved since: see the fleet now.
        pull_quietly(ctx)?;
    }
    let manifest = Manifest::load(&ctx.config_dir)?;
    // The identity is read each time: `enroll::request` creates it.
    let mine = |ctx: &Context, m: &Manifest| {
        Identity::load(&ctx.state_dir).ok().and_then(|id| {
            m.machines
                .iter()
                .find(|(_, machine)| machine.recipient == id.recipient())
                .map(|(n, _)| n.clone())
        })
    };
    let mut machine = mine(ctx, &manifest);
    if machine.is_none() {
        // A request this machine already published keeps its name; two
        // laptops called "laptop" are common, so a new one takes the member's
        // name as a prefix instead of failing on a taken hostname.
        let recipient = Identity::load(&ctx.state_dir).ok().map(|id| id.recipient());
        let earlier = crate::fleet::EnrollmentRequest::pending(&ctx.config_dir)?
            .into_iter()
            .find(|r| Some(&r.recipient) == recipient.as_ref())
            .map(|r| r.name);
        let name = match earlier {
            Some(earlier) if params.get_string("name").is_none() => earlier,
            _ if manifest.machines.contains_key(name) && params.get_string("name").is_none() => {
                machine::validate_name(&format!("{}-{name}", token.m))?
            }
            _ => name.to_string(),
        };
        super::enroll::request(ctx, Some(&name), Some(token))?;
        publish(ctx, &shown)?;
        ctx.progress(&format!(
            "Waiting for the fleet to approve '{name}' (the inviting admin's Muster does it \
             automatically)…"
        ));
        let wait = params.get_int("wait").unwrap_or(600).max(0) as u64;
        let deadline = crate::platform::time::Instant::now() + std::time::Duration::from_secs(wait);
        loop {
            pull_quietly(ctx)?;
            machine = mine(ctx, &Manifest::load(&ctx.config_dir)?);
            if machine.is_some() || crate::platform::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if machine.is_none() {
            let result = json!({
                "joined": true,
                "enrolled": true,
                "status": "pending",
                "remote": shown,
                "machine": name,
                "member": token.m,
                "pushed": true,
                "resumed": resuming,
                "transport": transport,
                "next": [
                    format!("ask the admin who invited you to run `muster sync` (or `muster \
                             approve {name} --member {}`)", token.m),
                    "then run this same `muster join` command again".to_string(),
                ],
            });
            return Ok(text::human(ctx, result, text::join));
        }
    }
    let machine = machine.unwrap_or_default();
    ctx.progress("Approved. Configuring your agents…");
    let format = ctx.format;
    ctx.format = crate::output::Format::Json;
    let synced = (super::sync::SPEC.handler)(ctx, &Params::default());
    ctx.format = format;
    let synced = synced?;
    let agents: Vec<Value> = synced["agents"]
        .as_array()
        .map(|agents| {
            agents
                .iter()
                .filter(|a| a["status"] != "failed")
                .filter_map(|a| a["id"].as_str())
                .map(|id| {
                    let label = crate::adapters::ADAPTERS
                        .iter()
                        .find(|a| a.id == id)
                        .map_or(id, |a| a.name);
                    Value::from(label)
                })
                .collect()
        })
        .unwrap_or_default();
    let secrets = readable_secrets(ctx);
    let result = json!({
        "joined": true,
        "enrolled": true,
        "status": "active",
        "remote": shown,
        "machine": machine,
        "member": token.m,
        "agents": agents,
        "secrets": secrets,
        "generation": synced["generation"],
        "transport": transport,
    });
    Ok(text::human(ctx, result, text::joined_by_invite))
}

/// Verified pull (as `sync --pull`) without progress lines; a pull that could
/// not run (offline, local changes) is only reported with `--verbose`.
fn pull_quietly(ctx: &mut Context) -> Result<(), MusterError> {
    let quiet = std::mem::replace(&mut ctx.quiet, true);
    let fetched = super::approve::pull_verified(ctx);
    ctx.quiet = quiet;
    if let super::approve::GitFetch::Skipped(why) = fetched? {
        ctx.detail(&format!("pull skipped: {why}"));
    }
    Ok(())
}

/// Pushes the committed request, pulling first when another machine pushed
/// in between (a few tries: admins may be publishing at the same moment).
fn publish(ctx: &mut Context, shown: &str) -> Result<(), MusterError> {
    let mut last = None;
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500 * attempt));
            pull_quietly(ctx)?;
        }
        match crate::git::push(&ctx.config_dir) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(MusterError::Operational(format!(
        "this machine could not publish its request to {shown} ({}); check its network access \
         to that repo and run the same `muster join` command again",
        last.map(|e| e.to_string()).unwrap_or_default()
    )))
}

/// `group/name` of every secret this machine can decrypt (names, never values).
fn readable_secrets(ctx: &Context) -> Vec<String> {
    let (Ok(identity), Ok(vault)) = (
        Identity::load(&ctx.state_dir),
        crate::vault::Vault::open(&ctx.config_dir),
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for group in vault.groups().unwrap_or_default() {
        if !vault
            .readers(&group)
            .is_ok_and(|r| r.contains(&identity.recipient()))
        {
            continue;
        }
        for meta in vault.list(&group).unwrap_or_default() {
            if vault.get(&group, &meta.name, &identity).is_ok() {
                out.push(format!("{group}/{}", meta.name));
            }
        }
    }
    out
}

/// `muster join mj1...`: the ticket names a hub (the first machine). This
/// machine creates its keys, sends its enrollment request over the hub's
/// pinned channel, and the hub approves it; then the fleet is pulled with
/// the signer the hub vouched for pinned, and applied.
#[cfg(feature = "native")]
fn join_with_ticket(
    ctx: &mut Context,
    text_ticket: &str,
    name: &str,
) -> Result<Value, MusterError> {
    let ticket = crate::hub::Ticket::decode(text_ticket)?;
    if ctx.dry_run {
        let result = json!({
            "dry_run": true,
            "joined": false,
            "enrolled": false,
            "remote": ticket.addrs.first().map(|a| format!("{}{a}", crate::hub::URL_SCHEME)),
            "machine": name,
            "recipient": Value::Null,
            "pushed": false,
            "next": ["run the same command without --dry-run"],
        });
        return Ok(text::human(ctx, result, text::join));
    }
    let identity = match Identity::load(&ctx.state_dir) {
        Ok(identity) => identity,
        Err(_) => {
            let identity = Identity::generate();
            identity.save(&ctx.state_dir)?;
            identity
        }
    };
    let signer = crate::signing::Signer::load_or_create(&ctx.state_dir)?;
    let request = super::enroll::new_request(name, &identity, &signer, machine::detect_agents())?;
    let request = serde_json::to_value(&request)
        .map_err(|_| MusterError::Operational("cannot encode the enrollment request".into()))?;
    ctx.progress("Joining the fleet...");
    let admitted = crate::hub::enroll_with_ticket(&ctx.state_dir, &ticket, request)?;
    machine::save_name(&ctx.state_dir, &admitted.machine)?;
    crate::hub::install_helper(&ctx.state_dir)?;
    ctx.expect_signer = Some(admitted.signer.clone());
    let mut pull = Params::default();
    pull.set("remote", Value::from(admitted.url.as_str()));
    pull.set("pull", Value::Bool(true));
    let transport = super::sync::join_pull(ctx, &pull)?;
    // The inviting machine vouched for the code it approved itself (hooks,
    // MCP servers, providers, managed files, agent artifacts): `sync` applies
    // without asking only when everything its plan would ask about is exactly
    // that code. Anything else waits for this machine's own approval.
    let asked_yes = ctx.yes;
    ctx.vouched = Some(admitted.approved);
    ctx.progress("Applying the fleet's configuration...");
    let applied = match (super::sync::SPEC.handler)(ctx, &Params::default()) {
        Ok(applied) => applied,
        // No terminal to ask on: the machine joined; applying waits for it.
        Err(e) if !ctx.is_tty && e.to_string().contains("approval required") => Value::Null,
        Err(e) => return Err(e),
    };
    ctx.vouched = None;
    let vouched = applied["vouched"] == true || (asked_yes && !applied.is_null());
    // Keep pulling on its own where a scheduler exists (best effort).
    ctx.yes = true;
    let scheduled = (super::schedule::ENABLE.handler)(ctx, &super::hub::schedule_params())
        .is_ok_and(|r| r["enabled"] == true);
    ctx.yes = asked_yes;
    let result = json!({
        "joined": true,
        "enrolled": true,
        "status": "member",
        "remote": admitted.url,
        "machine": admitted.machine,
        "recipient": identity.recipient(),
        "pushed": true,
        "signer_fingerprint": crate::signing::fingerprint(&admitted.signer),
        "transport": transport,
        "sync": applied,
        "scheduled": scheduled,
        "vouched": vouched,
        "next": if vouched { json!([]) } else {
            json!(["run `muster sync` in a terminal to review the code (hooks, MCP servers, agent installs) the inviting machine did not approve itself"])
        },
    });
    Ok(text::human(ctx, result, |r| {
        let mut t = format!(
            "Joined the fleet as '{}'. Pinned fleet signer: {}\n",
            r["machine"].as_str().unwrap_or_default(),
            r["signer_fingerprint"].as_str().unwrap_or_default()
        );
        if let Some(summary) = r["sync"].as_str() {
            t.push_str(summary);
            if !summary.ends_with('\n') {
                t.push('\n');
            }
        }
        for step in r["next"].as_array().into_iter().flatten() {
            t.push_str(&format!("Next: {}\n", step.as_str().unwrap_or_default()));
        }
        if r["scheduled"] == true {
            t.push_str(&format!(
                "This machine is in sync and syncs on its own every {} minutes.\n",
                super::hub::SCHEDULE_MINUTES
            ));
        } else {
            t.push_str(
                "This machine is in sync. Run `muster sync` any time to pull new changes.\n",
            );
        }
        t
    }))
}
