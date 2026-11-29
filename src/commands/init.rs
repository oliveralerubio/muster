//! `muster init`: create the config repo, this machine's identity, the offline
//! recovery key and an empty vault.

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::identity::Identity;
use crate::machine;
use crate::manifest::{self, Machine, Manifest, Recovery};
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};
use crate::signing::Signer;

/// Default filename under `state_dir` when an agent triggers non-interactive `init`.
pub const RECOVERY_KEY_FILE: &str = "recovery.key";

/// Shared human-facing guidance for a recovery key written to disk.
pub const RECOVERY_KEY_MOVE_SUGGESTION: &str =
    "move this file to an offline password manager or printed copy, then delete it from disk, \
     because it decrypts every secret in the fleet";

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
            name: "recovery-key-file",
            about: "Write the recovery key to this new file (mode 0600) instead of printing it",
            kind: ParamKind::String,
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
    let interactive = !ctx.yes;

    let key_file_target = resolve_recovery_key_target(params, interactive, &state_dir)?;
    if let Some((ref path, auto_saved)) = key_file_target {
        validate_recovery_key_destination(path, &config_dir, &state_dir, auto_saved)?;
    }
    if let Some((ref path, false)) = key_file_target {
        ensure_recovery_key_file_absent(path)?;
    }
    ensure_clean_for_init(&config_dir, &state_dir)?;
    if let Some((ref path, _)) = key_file_target {
        ensure_recovery_key_file_absent(path)?;
    }

    let name = match params.get_string("machine") {
        Some(name) => machine::validate_name(name)?,
        None => machine::default_name(),
    };
    let agents = machine::detect_agents();
    if ctx.dry_run {
        return Ok(json!({
            "dry_run": true,
            "config_path": config_dir,
            "machine": name,
            "detected_agents": agents,
            "recovery_key_file": key_file_target.as_ref().map(|(p, _)| p.display().to_string()),
        }));
    }

    let identity = Identity::generate();
    let recovery = Identity::generate();

    // Interactive: show the key once on the terminal and require confirmation
    // before anything is written. With --yes it is returned in the result,
    // unless written to a file.
    if interactive && key_file_target.is_none() {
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

    let _lock = crate::lock::acquire_for(&state_dir, crate::lock::wait_budget())?;
    ensure_clean_for_init(&config_dir, &state_dir)?;

    let mut key_file_guard = match key_file_target {
        Some((ref path, auto_saved)) => {
            if auto_saved {
                fs::create_dir_all(&state_dir).map_err(|e| {
                    MusterError::Operational(format!("{}: {e}", state_dir.display()))
                })?;
                crate::identity::restrict(&state_dir, 0o700)?;
            }
            write_recovery_key_file(path, &recovery)?;
            Some(CleanupOnDrop::new(path.clone()))
        }
        None => None,
    };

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
    // Once the manifest is written, the fleet records `recovery.recipient`, so
    // the key file must never be removed if sealing or the initial git commit fails.
    if let Some(guard) = key_file_guard.as_mut() {
        guard.disarm();
    }
    manifest.save(&config_dir)?;
    let _ = crate::fleet_state::seal(&config_dir, &state_dir, &manifest, &signer, true)?;
    let _ = crate::git::commit_if_configured(&config_dir, "chore(fleet): initialize fleet")?;

    if !agents.is_empty() {
        ctx.diag(Diagnostic::new(
            Severity::Info,
            "agents_detected",
            format!(
                "detected {}; their existing configuration can be imported",
                agents.join(", ")
            ),
        ));
    }

    let key_file_written = key_file_target
        .as_ref()
        .map(|(p, auto_saved)| (p.display().to_string(), *auto_saved));

    if let Some((ref path_str, true)) = key_file_written {
        ctx.diag(
            Diagnostic::new(
                Severity::Warning,
                "recovery_key_saved_to_file",
                format!(
                    "calling agent detected; wrote the recovery key to {path_str} instead of stdout"
                ),
            )
            .with_path(path_str.clone())
            .with_suggestion(RECOVERY_KEY_MOVE_SUGGESTION),
        );
    }

    // The key itself is never repeated here (interactive showed it once,
    // --yes returned it in the result or wrote it to a file); this is only how to use it later.
    if let Some((ref path_str, _)) = key_file_written {
        ctx.diag(
            Diagnostic::new(
                Severity::Info,
                "recovery_key_guide",
                format!(
                    "recovery key saved to {path_str}; keep it offline and delete the local file; \
                     to use it, pipe the saved key to a command with --recovery-key-stdin \
                     (e.g. `cat {path_str} | muster approve <machine> --member <you> --recovery-key-stdin`); \
                     it cannot be printed again"
                ),
            )
            .with_path(path_str.clone()),
        );
    } else {
        ctx.diag(Diagnostic::new(
            Severity::Info,
            "recovery_key_guide",
            "keep the recovery key offline; to use it, pipe the saved key to a command with \
             --recovery-key-stdin (e.g. `cat recovery.key | muster approve <machine> --member \
             <you> --recovery-key-stdin`); it cannot be printed again",
        ));
    }

    let (recovery_key, recovery_key_file) = match key_file_written {
        Some((path_str, _)) => (Value::Null, Value::from(path_str)),
        None if interactive => (Value::Null, Value::Null),
        None => (Value::from(recovery.secret_key().expose()), Value::Null),
    };
    Ok(json!({
        "config_path": config_dir,
        "machine": {
            "name": name,
            "recipient": identity.recipient(),
            "platform": machine::platform(),
        },
        "recovery_key": recovery_key,
        "recovery_key_file": recovery_key_file,
        "recovery_recipient": recovery.recipient(),
        "detected_agents": agents,
    }))
}

const STATE_ARTIFACTS: &[&str] = &[
    crate::fleet_state::TRUST_FILE,
    "machine-name",
    "identity.txt",
    "signing.key",
    "generations",
    "secret-leases.json",
    RECOVERY_KEY_FILE,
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

/// Returns `(absolute_path, auto_saved_for_agent)` when the recovery key should
/// be written to disk instead of emitted on stdout.
fn resolve_recovery_key_target(
    params: &Params,
    interactive: bool,
    state_dir: &Path,
) -> Result<Option<(PathBuf, bool)>, MusterError> {
    if let Some(raw) = params.get_string("recovery-key-file") {
        if raw.trim().is_empty() {
            return Err(MusterError::Usage(
                "--recovery-key-file must not be empty".into(),
            ));
        }
        if raw.ends_with('/') || (cfg!(windows) && raw.ends_with('\\')) {
            return Err(MusterError::Usage(format!(
                "--recovery-key-file must point to a file path, got {raw}"
            )));
        }
        let abs = absolutize(Path::new(raw))?;
        if abs.file_name().is_none() {
            return Err(MusterError::Usage(format!(
                "--recovery-key-file must point to a file path, got {}",
                abs.display()
            )));
        }
        return Ok(Some((abs, false)));
    }
    if !interactive && !crate::adapters::detect_calling_agents(|k| std::env::var(k).ok()).is_empty()
    {
        let abs = absolutize(&state_dir.join(RECOVERY_KEY_FILE))?;
        return Ok(Some((abs, true)));
    }
    Ok(None)
}

const RESERVED_STATE_ENTRIES: &[&str] = &[
    crate::fleet_state::TRUST_FILE,
    "machine-name",
    "identity.txt",
    "signing.key",
    "generations",
    "secret-leases.json",
    "mutation.lock",
    "history.jsonl",
];

fn validate_recovery_key_destination(
    target: &Path,
    config_dir: &Path,
    state_dir: &Path,
    auto_saved: bool,
) -> Result<(), MusterError> {
    let resolved_target = resolve_canonical_path(target)?;
    let resolved_config = resolve_canonical_path(config_dir)?;
    if resolved_target == resolved_config || resolved_target.starts_with(&resolved_config) {
        return Err(MusterError::Usage(format!(
            "refusing to write recovery key inside the config repository: {}",
            target.display()
        )));
    }
    if !auto_saved {
        let resolved_state = resolve_canonical_path(state_dir)?;
        if resolved_target == resolved_state {
            return Err(MusterError::Usage(format!(
                "--recovery-key-file must not be the state directory: {}",
                target.display()
            )));
        }
        if let Ok(rel) = resolved_target.strip_prefix(&resolved_state) {
            if let Some(Component::Normal(first)) = rel.components().next() {
                if RESERVED_STATE_ENTRIES
                    .iter()
                    .any(|entry| first == OsStr::new(entry))
                {
                    return Err(MusterError::Usage(format!(
                        "refusing to write recovery key to Muster state file: {}",
                        target.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn absolutize(path: &Path) -> Result<PathBuf, MusterError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| MusterError::Operational(format!("cannot read current directory: {e}")))?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn resolve_canonical_path(path: &Path) -> Result<PathBuf, MusterError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| MusterError::Operational(format!("cannot read current directory: {e}")))?
            .join(path)
    };
    if let Ok(canon) = fs::canonicalize(&joined) {
        return Ok(canon);
    }
    if let (Some(parent), Some(name)) = (joined.parent(), joined.file_name()) {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            return Ok(canon_parent.join(name));
        }
    }
    let abs = absolutize(&joined)?;
    let mut existing = abs.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let mut base = if existing.exists() {
        fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf())
    } else {
        existing.to_path_buf()
    };
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    Ok(base)
}

fn ensure_recovery_key_file_absent(path: &Path) -> Result<(), MusterError> {
    if path.symlink_metadata().is_ok() {
        return Err(MusterError::Usage(format!(
            "recovery key file already exists: {} (refusing to overwrite)",
            path.display()
        )));
    }
    Ok(())
}

fn write_recovery_key_file(path: &Path, recovery: &Identity) -> Result<(), MusterError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_dir(parent)?;
        }
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            MusterError::Usage(format!(
                "recovery key file already exists: {} (refusing to overwrite)",
                path.display()
            ))
        } else {
            MusterError::Operational(format!("{}: {e}", path.display()))
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                let _ = fs::remove_file(path);
                MusterError::Security(format!("cannot set permissions on {}: {e}", path.display()))
            })?;
    }
    if let Err(e) =
        writeln!(file, "{}", recovery.secret_key().expose()).and_then(|()| file.sync_all())
    {
        let _ = fs::remove_file(path);
        return Err(MusterError::Operational(format!("{}: {e}", path.display())));
    }
    Ok(())
}

struct CleanupOnDrop(Option<PathBuf>);

impl CleanupOnDrop {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CleanupOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}
