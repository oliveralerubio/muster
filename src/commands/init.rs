//! `muster init`: create the config repo, this machine's identity, the offline
//! recovery key and an empty vault.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

use crate::adapters::config::AgentsConfig;
use crate::context::Context;
use crate::engine::Roots;
use crate::errors::MusterError;
use crate::identity::Identity;
use crate::machine;
use crate::manifest::{self, Machine, Manifest, Recovery};
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::signing::Signer;

pub const SPEC: CommandSpec = CommandSpec {
    name: "init",
    about: "Create the config repo, this machine's identity, a recovery key and an empty vault",
    params: &[
        ParamSpec {
            name: "machine",
            about: "Name of this machine in the fleet [default: hostname]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "import",
            about: "Import the configuration the agents on this machine already use \
                    (same as `muster import agents` right after init)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "only-detected",
            about: "Enable only the agents installed here, or else the ones with \
                    configuration here ([agents] enabled), so `agents apply` does not create \
                    folders for agents you do not use",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    if !ctx.yes && !ctx.is_tty {
        return Err(MusterError::Usage(
            "non-interactive init requires --yes (the recovery key must be confirmed as saved)"
                .into(),
        ));
    }
    let config_dir = ctx.config_dir.clone();
    let state_dir = ctx.state_dir.clone();
    ensure_clean_for_init(&config_dir, &state_dir)?;

    let name = match params.get_string("machine") {
        Some(name) => machine::validate_name(name)?,
        None => machine::default_name(),
    };
    let agents = machine::detect_agents();
    let only_detected = params.get_bool("only-detected");
    let enabled: Vec<String> = agents
        .iter()
        .filter(|id| crate::adapters::find(id).is_some_and(|a| !a.experimental))
        .cloned()
        .collect();
    let roots = Roots::from_env()?;
    let configured = crate::importers::agents::present(&roots);
    // No CLI on PATH (a wrapper, a custom install): the agents whose
    // configuration is here are the ones in use.
    let enabled = if enabled.is_empty() {
        configured.iter().map(|id| id.to_string()).collect()
    } else {
        enabled
    };
    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "config_path": config_dir,
            "machine": name,
            "detected_agents": agents,
            "enabled_agents": only_detected.then_some(&enabled),
            "importable_agents": configured,
        }));
    }

    let identity = Identity::generate();
    let recovery = Identity::generate();

    // Interactive: show the key once on the terminal and require confirmation
    // before anything is written. With --yes it is returned in the result.
    let interactive = !ctx.yes;
    if interactive {
        eprintln!(
            "Recovery key (shown only once; it is never saved anywhere by muster):\n\n  {}\n\n\
             What it is: the one offline key that can still administer this fleet when\n\
             every machine is lost or locked out — it can approve machines and members,\n\
             read vault groups and re-sign the fleet state.\n\
             How to store it: a password manager or printed offline, wherever this fleet's\n\
             break-glass credentials belong.\n\
             How to use it later: pipe the saved key to a command that needs it, e.g.\n\
             `cat recovery.key | muster approve <machine> --member <you> --recovery-key-stdin`\n\
             This exact value is never printed again; losing it removes the break-glass path.\n",
            recovery.secret_key().expose()
        );
        ctx.confirm("Have you stored the recovery key somewhere safe?")?;
    }
    let import = params.get_bool("import")
        || (interactive
            && !configured.is_empty()
            && ctx
                .confirm(&format!(
                    "Import existing configuration from detected agents ({})?",
                    configured.join(", ")
                ))
                .is_ok());

    let _lock = crate::lock::acquire_for(&state_dir, crate::lock::wait_budget())?;
    ensure_clean_for_init(&config_dir, &state_dir)?;

    identity.save(&state_dir)?;
    machine::save_name(&state_dir, &name)?;

    create_dir(&config_dir)?;
    git_init(&config_dir)?;
    create_dir(&config_dir.join("vault"))?;

    let mut manifest = Manifest::new();
    let signer = Signer::load_or_create(&state_dir)?;
    manifest.recovery = Some(Recovery {
        recipient: recovery.recipient(),
        signing_key: Some(Signer::from_recovery(&recovery)?.public()),
    });
    manifest.machines.insert(
        name.clone(),
        Machine {
            recipient: identity.recipient(),
            signing_key: Some(signer.public()),
            platform: machine::platform(),
            muster_version: env!("CARGO_PKG_VERSION").into(),
            agents: agents.clone(),
            host: None,
            last_sync: None,
            role: None,
            profile: None,
            applied_profile: None,
        },
    );
    if only_detected && !enabled.is_empty() {
        manifest.agents = Some(AgentsConfig {
            enabled: Some(enabled.clone()),
            ..AgentsConfig::default()
        });
    }
    manifest.save(&config_dir)?;
    let _ = crate::fleet_state::seal(&config_dir, &state_dir, &manifest, &signer, true)?;
    let _ = crate::git::commit_if_configured(&config_dir, "chore(fleet): initialize fleet")?;

    if only_detected && enabled.is_empty() {
        ctx.diag(Diagnostic::new(
            Severity::Info,
            "no_agents_detected",
            "no installed agent or agent configuration was found, so [agents] enabled was \
             left unset (every stable agent stays enabled)",
        ));
    }
    let imported = if import {
        match crate::commands::import::import_agent_configs(ctx, &roots, &configured, true) {
            Ok(result) => result,
            Err(e) => {
                ctx.diag(
                    Diagnostic::new(
                        Severity::Warning,
                        "import_failed",
                        format!("the fleet was created, but the agent import failed: {e}"),
                    )
                    .with_suggestion("run `muster import agents` once the cause is fixed"),
                );
                Value::Null
            }
        }
    } else {
        Value::Null
    };
    if !agents.is_empty() && !import {
        ctx.diag(
            Diagnostic::new(
                Severity::Info,
                "agents_detected",
                format!(
                    "detected {}; their existing configuration can be imported",
                    agents.join(", ")
                ),
            )
            .with_suggestion(
                "run `muster import agents` to import their existing instructions, MCP \
                 servers, skills, subagents and settings",
            ),
        );
    }
    // The key itself is never repeated here (interactive showed it once,
    // --yes returned it in the result); this is only how to use it later.
    ctx.diag(Diagnostic::new(
        Severity::Info,
        "recovery_key_guide",
        "keep the recovery key offline; to use it, pipe the saved key to a command with \
         --recovery-key-stdin (e.g. `cat recovery.key | muster approve <machine> --member \
         <you> --recovery-key-stdin`); it cannot be printed again",
    ));

    let recovery_key = if interactive {
        Value::Null
    } else {
        Value::from(recovery.secret_key().expose())
    };
    Ok(json!({
        "config_path": config_dir,
        "machine": {
            "name": name,
            "recipient": identity.recipient(),
            "platform": machine::platform(),
        },
        "recovery_key": recovery_key,
        "recovery_recipient": recovery.recipient(),
        "detected_agents": agents,
        "enabled_agents": only_detected.then_some(&enabled),
        "import": imported,
    }))
}

const STATE_ARTIFACTS: &[&str] = &[
    crate::fleet_state::TRUST_FILE,
    "machine-name",
    "identity.txt",
    "signing.key",
    "generations",
    "secret-leases.json",
];

fn ensure_clean_for_init(config_dir: &Path, state_dir: &Path) -> Result<(), MusterError> {
    if config_dir.join(manifest::FILE_NAME).exists() {
        return Err(MusterError::Operational(format!(
            "already initialized: {} exists",
            config_dir.join(manifest::FILE_NAME).display()
        )));
    }
    if config_dir.join(crate::fleet_state::STATE_FILE).exists() {
        return Err(MusterError::Operational(format!(
            "already initialized: {} exists",
            config_dir.join(crate::fleet_state::STATE_FILE).display()
        )));
    }
    let found: Vec<&str> = STATE_ARTIFACTS
        .iter()
        .copied()
        .filter(|name| state_dir.join(name).exists())
        .collect();
    if !found.is_empty() {
        return Err(MusterError::Operational(format!(
            "cannot initialize a new fleet: local Muster state in {} already belongs to an \
             existing fleet (found {}); to join or restore that fleet run \
             `muster sync --remote <url> --pull`; to initialize a separate fleet, set \
             XDG_STATE_HOME to a separate directory",
            state_dir.display(),
            found.join(", ")
        )));
    }
    Ok(())
}

fn create_dir(path: &Path) -> Result<(), MusterError> {
    fs::create_dir_all(path)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))
}

fn git_init(dir: &Path) -> Result<(), MusterError> {
    if dir.join(".git").exists() {
        return Ok(());
    }
    let init = |extra: &[&str]| {
        Command::new("git")
            .arg("init")
            .args(extra)
            .arg("--quiet")
            .arg(dir)
            .output()
            .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))
    };
    // The repo starts on `main`: fleet bundles publish `refs/heads/main`, and
    // `git pull` integrates `origin/<current branch>` — the host's configured
    // default branch would never match what the fleet serves.
    let started = match init(&["--initial-branch=main"]) {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(_) => init(&[]),
        Err(e) => Err(e),
    }?;
    if started.status.success() {
        let branch = Command::new("git")
            .arg("symbolic-ref")
            .arg("HEAD")
            .arg("refs/heads/main")
            .current_dir(dir)
            .output()
            .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))?;
        if branch.status.success() {
            return Ok(());
        }
        return Err(MusterError::Operational(format!(
            "git symbolic-ref failed: {}",
            String::from_utf8_lossy(&branch.stderr).trim()
        )));
    }
    Err(MusterError::Operational(format!(
        "git init failed: {}",
        String::from_utf8_lossy(&started.stderr).trim()
    )))
}
