//! Execution context handed to every command handler: resolved paths, global
//! flags, TTY detection, confirmation and the diagnostics sink.

use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use crate::errors::MusterError;
use crate::output::{Diagnostic, Format};
use crate::secrets::SecretValue;
use crate::signing::Signer;

/// Global options after CLI/`MUSTER_*` precedence has been applied.
#[derive(Debug, Clone, Default)]
pub struct Globals {
    pub config: Option<PathBuf>,
    pub format: Option<Format>,
    pub yes: bool,
    pub dry_run: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub audit_actor: Option<String>,
    pub web_approval: bool,
}

pub struct Context {
    /// Config repository (`--config` > `MUSTER_CONFIG` > `$XDG_CONFIG_HOME/muster`).
    pub config_dir: PathBuf,
    /// Local, per-machine state (never inside the config repo).
    pub state_dir: PathBuf,
    pub format: Format,
    pub yes: bool,
    pub dry_run: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub audit_actor: Option<String>,
    pub web_approval: bool,
    pub is_tty: bool,
    /// Break-glass signing key derived from the recovery key, set when the
    /// command received the recovery key (see `team::recovery_identity`).
    pub recovery_signer: Option<Signer>,
    /// The signed files as this mutating command found them; `trust::commit`
    /// restores them when the change cannot be signed.
    pub(crate) signed_snapshot: Option<crate::trust::Snapshot>,
    /// What `sync` downloaded before it took the mutation lock, or why the
    /// remote refused. Taken by the pull of the same run.
    #[cfg(feature = "native")]
    pub(crate) prefetched: Option<Result<crate::git::Prefetched, MusterError>>,
    /// `--expect-signer`: full 256-bit fingerprint or full public key the fleet state's first
    /// signer must have when this machine pins it for the first time.
    pub expect_signer: Option<String>,
    /// `sync --pull` through a Cloud link (no `--remote`): the `--expect-signer`
    /// confirmation names the REMOTE fleet being joined, not this machine's
    /// local scaffold, so the pre-transport guard must not apply it locally.
    /// Set by `cli::execute`; only the guard for `sync` reads it.
    pub sync_cloud_pull: bool,
    /// A command that only reads this run (`doctor` without `--fix`): trust
    /// verification still runs, but no pin is written. Set by `cli::execute`.
    pub read_only: bool,
    /// `--expect-state`: payload SHA-256 of the only state this machine may take as its
    /// origin when it pins a fleet for the first time.
    pub expect_state: Option<String>,
    /// Signed enrollment approvals the next fleet-state seal carries (set by
    /// `approve` when a quorum admitted a machine).
    pub enrollments: Vec<crate::fleet_state::EnrollmentEvidence>,
    /// The repo holds a governance change that is short of its admin
    /// co-signatures: this machine keeps using the last accepted state and
    /// commands that would consume the new one refuse (see `trust::guard`).
    pub governance_pending: bool,
    /// Fleet state is invalid (bad signature, forged vault, tampered governance).
    pub fleet_state_invalid: bool,
    /// Approvals another machine vouched for (a hub admitting this machine):
    /// the next apply needs no confirmation when everything it would ask
    /// about is exactly that code. Taken by the first `sync` apply.
    pub vouched: Option<crate::engine::ApprovalDigests>,
    /// The cached answer the last apply left true, for `sync` to save.
    #[cfg(feature = "native")]
    pub(crate) repeated: Option<crate::engine::repeat::Repeated>,
    diagnostics: Vec<Diagnostic>,
    failed: bool,
}

impl Context {
    pub fn new(globals: Globals) -> Result<Self, MusterError> {
        let home = env_path("HOME");
        let config_dir = match globals.config {
            Some(dir) => dir,
            None => xdg_dir("XDG_CONFIG_HOME", home.as_deref(), ".config")?,
        };
        let state_dir = state_dir(home.as_deref())?;
        crate::adapters::definitions::configure(&state_dir, &config_dir);
        Ok(Self {
            config_dir,
            state_dir,
            format: globals.format.unwrap_or(Format::Text),
            yes: globals.yes,
            dry_run: globals.dry_run,
            quiet: globals.quiet,
            verbose: globals.verbose,
            audit_actor: globals.audit_actor,
            web_approval: globals.web_approval,
            is_tty: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
            recovery_signer: None,
            expect_signer: None,
            vouched: None,
            #[cfg(feature = "native")]
            repeated: None,
            sync_cloud_pull: false,
            read_only: false,
            expect_state: None,
            enrollments: Vec::new(),
            governance_pending: false,
            fleet_state_invalid: false,
            signed_snapshot: None,
            #[cfg(feature = "native")]
            prefetched: None,
            diagnostics: Vec::new(),
            failed: false,
        })
    }

    pub fn diag(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }

    /// The command ran and has a result, but must report `ok: false` and exit 1
    /// (e.g. `doctor` found error diagnostics).
    pub fn mark_failed(&mut self) {
        self.failed = true;
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Progress line on stderr, silenced by `--quiet`.
    pub fn progress(&self, message: &str) {
        if !self.quiet {
            eprintln!("{message}");
        }
    }

    /// Extra detail on stderr, shown only with `--verbose`.
    pub fn detail(&self, message: &str) {
        if self.verbose {
            eprintln!("{message}");
        }
    }

    /// Ask before a destructive action. `--yes` approves; without a TTY there is
    /// never a prompt, so the action fails with a usage error (exit 2).
    pub fn confirm(&self, question: &str) -> Result<(), MusterError> {
        self.confirm_with(question, || {
            MusterError::Usage(format!(
                "{question}: confirmation required but no terminal is attached; re-run with --yes"
            ))
            .with_diagnostic("confirmation_required", None)
        })
    }

    pub(crate) fn confirm_approval(
        &self,
        question: &str,
        suggestion: &str,
    ) -> Result<(), MusterError> {
        self.confirm_with(question, || {
            MusterError::Usage(format!(
                "{question}: approval required but no terminal is attached"
            ))
            .with_diagnostic("approval_required", Some(suggestion.into()))
        })
    }

    fn confirm_with(
        &self,
        question: &str,
        without_terminal: impl FnOnce() -> MusterError,
    ) -> Result<(), MusterError> {
        if self.yes {
            return Ok(());
        }
        if !self.is_tty {
            return Err(without_terminal());
        }
        eprint!("{question} [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut answer)
            .map_err(|e| MusterError::Operational(format!("cannot read answer: {e}")))?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => Ok(()),
            _ => Err(MusterError::Operational("aborted by user".into())),
        }
    }
}

impl Context {
    /// A secret value piped on stdin (one trailing newline dropped). Refuses a
    /// terminal: typed input would echo, and argv would leak to `ps`/history.
    pub fn read_secret_stdin(&self) -> Result<SecretValue, MusterError> {
        use secrecy::zeroize::Zeroize;
        let mut stdin = std::io::stdin().lock();
        if stdin.is_terminal() {
            return Err(MusterError::Usage(
                "pipe the secret value on stdin (e.g. `pbpaste | muster secret add app/api --value-stdin`)".into(),
            ));
        }
        let mut bytes = Vec::new();
        if let Err(e) = stdin.read_to_end(&mut bytes) {
            bytes.zeroize();
            return Err(MusterError::Operational(format!("cannot read stdin: {e}")));
        }
        let mut text = String::from_utf8(bytes).map_err(|e| {
            e.into_bytes().zeroize();
            MusterError::Usage("the secret value must be UTF-8 text".into())
        })?;
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        if text.is_empty() {
            return Err(MusterError::Usage(
                "the secret value on stdin is empty".into(),
            ));
        }
        Ok(SecretValue::new(text))
    }
}

fn env_path(var: &str) -> Option<PathBuf> {
    crate::platform::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `$VAR/muster`, else `$HOME/<fallback>/muster`.
fn xdg_dir(var: &str, home: Option<&Path>, fallback: &str) -> Result<PathBuf, MusterError> {
    match env_path(var) {
        Some(base) => Ok(base.join("muster")),
        None => Ok(require_home(home)?.join(fallback).join("muster")),
    }
}

/// This machine's state dir as every command resolves it from the environment.
pub fn default_state_dir() -> Result<PathBuf, MusterError> {
    state_dir(env_path("HOME").as_deref())
}

fn state_dir(home: Option<&Path>) -> Result<PathBuf, MusterError> {
    if cfg!(target_os = "macos") && env_path("XDG_STATE_HOME").is_none() {
        return Ok(require_home(home)?.join("Library/Application Support/muster"));
    }
    xdg_dir("XDG_STATE_HOME", home, ".local/state")
}

fn require_home(home: Option<&Path>) -> Result<&Path, MusterError> {
    home.ok_or_else(|| MusterError::Operational("HOME is not set".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(yes: bool) -> Context {
        Context {
            config_dir: PathBuf::new(),
            state_dir: PathBuf::new(),
            format: Format::Text,
            yes,
            dry_run: false,
            quiet: false,
            verbose: false,
            audit_actor: None,
            web_approval: false,
            is_tty: false,
            recovery_signer: None,
            expect_signer: None,
            vouched: None,
            #[cfg(feature = "native")]
            repeated: None,
            sync_cloud_pull: false,
            read_only: false,
            expect_state: None,
            enrollments: Vec::new(),
            governance_pending: false,
            fleet_state_invalid: false,
            signed_snapshot: None,
            #[cfg(feature = "native")]
            prefetched: None,
            diagnostics: Vec::new(),
            failed: false,
        }
    }

    #[test]
    fn confirm_without_tty_or_yes_is_a_usage_error() {
        let err = ctx(false).confirm("delete everything").unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--yes"));
    }

    #[test]
    fn confirm_with_yes_never_prompts() {
        assert!(ctx(true).confirm("delete everything").is_ok());
    }
}
