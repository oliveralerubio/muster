//! Runs one registry command the way every frontend does: the CLI, the MCP
//! server, the web panel and the WebAssembly build all go through
//! [`execute`], so they share the context set-up, the mutation lock, the
//! trust guard and the result envelope. No argument parsing here: callers
//! hand over typed [`Params`].

use serde_json::Value;

use crate::commands::mcp_server;
use crate::context::{Context, Globals};
use crate::errors::MusterError;
use crate::output::Envelope;
use crate::registry::{self, CommandSpec, Params};

/// Run one registry command and build its envelope and exit code. Shared by
/// the CLI and the MCP server so both report exactly the same result. With
/// `interactive = false` confirmations never prompt (`--yes` or exit 2).
pub fn execute(
    spec: &'static CommandSpec,
    globals: Globals,
    params: &Params,
    interactive: bool,
) -> (Envelope, i32) {
    let spec = if spec.name == mcp_server::BUILTIN.name
        && !params.get_bool("on")
        && !params.get_bool("off")
    {
        &mcp_server::BUILTIN_STATUS
    } else {
        spec
    };
    let expect_signer = params.get_string("expect-signer").map(str::to_owned);
    let expect_state = params.get_string("expect-state").map(str::to_owned);
    // A Cloud pull joins a possibly different history: the signer the user
    // expects is the REMOTE fleet's, never the local scaffold's own key.
    let sync_cloud_pull =
        spec.name == "sync" && params.get_bool("pull") && params.get_string("remote").is_none();
    // A plain `doctor` only reads: it must not create `state_dir` or
    // `mutation.lock` on a machine that was never initialized.
    let read_only = spec.name == "doctor" && !params.get_bool("fix");
    let read_only_override = spec.name == "skill.add" && params.get_bool("list");
    // A sync that pulls downloads before it takes the mutation lock. Not when
    // it also sets the remote: that is a change, made under the lock.
    let prefetch = spec.name == "sync"
        && params.get_string("remote").is_none()
        && (params.get_bool("pull") || !params.get_bool("push"));
    execute_with(
        spec,
        globals,
        interactive,
        (
            expect_signer,
            expect_state,
            sync_cloud_pull,
            read_only_override,
            prefetch,
        ),
        read_only,
        |ctx| (spec.handler)(ctx, params),
    )
}

/// Shared envelope handling for web-only input that must never enter Params.
pub(crate) fn execute_with(
    spec: &'static CommandSpec,
    globals: Globals,
    interactive: bool,
    (expect_signer, expect_state, sync_cloud_pull, read_only_override, prefetch): (
        Option<String>,
        Option<String>,
        bool,
        bool,
        bool,
    ),
    read_only: bool,
    handler: impl FnOnce(&mut Context) -> Result<Value, MusterError>,
) -> (Envelope, i32) {
    let mutating = spec.mutating && !read_only_override;
    let (result, diagnostics, failed) = match Context::new(globals) {
        Ok(mut ctx) => {
            ctx.is_tty &= interactive;
            ctx.expect_signer = expect_signer;
            ctx.expect_state = expect_state;
            ctx.sync_cloud_pull = sync_cloud_pull;
            ctx.read_only = read_only;
            // One mutation at a time per machine, so a concurrent command can
            // never clobber a live revocation stage or a half-written commit.
            // `init` acquires the lock after its preflight checks so a refused
            // init never creates `state_dir` or `mutation.lock`.
            // `self update` changes no state under `state_dir`: it serializes
            // on a lock next to the executable instead (`self_update.rs`).
            // `connection.add` takes it only to store the result, never while
            // the person is in the browser (see `connection::finish`).
            #[cfg(feature = "native")]
            let deferred = spec.name == crate::commands::connection::ADD.name;
            // `connection add` exists only with the network (`native`).
            #[cfg(not(feature = "native"))]
            let deferred = false;
            let lock = if mutating
                && !read_only
                && !ctx.dry_run
                && spec.name != "init"
                && spec.name != crate::commands::self_update::UPDATE.name
                && !deferred
            {
                let wait = if spec.name == "sync" {
                    std::time::Duration::ZERO
                } else {
                    crate::lock::wait_budget()
                };
                // The WebAssembly build has no network to wait for.
                #[cfg(feature = "native")]
                let lock = if prefetch {
                    crate::commands::sync::lock_after_prefetch(&mut ctx)
                } else {
                    crate::lock::acquire_for(&ctx.state_dir, wait)
                };
                #[cfg(not(feature = "native"))]
                let lock = {
                    let _ = prefetch;
                    crate::lock::acquire_for(&ctx.state_dir, wait)
                };
                lock.map(Some)
            } else {
                Ok(None)
            };
            #[cfg(feature = "native")]
            let mut observer = None;
            let result = match lock {
                // A scheduled sync yields to a running command instead of failing.
                Err(err)
                    if spec.name == "sync"
                        && matches!(err.unreported(), MusterError::Operational(_)) =>
                {
                    ctx.diag(crate::output::Diagnostic::new(
                        crate::output::Severity::Info,
                        "sync_skipped_locked",
                        "another muster command is running",
                    ));
                    Ok(serde_json::json!({"skipped": "locked", "applied": false}))
                }
                Err(e) => Err(e),
                Ok(_held) => {
                    #[cfg(feature = "native")]
                    if _held.is_some()
                        && spec.scope() == registry::CommandScope::Fleet
                        && spec.name != "uninstall"
                    {
                        observer = crate::security_alerts::Observer::start(&mut ctx);
                    }
                    let guard = if read_only_override {
                        Ok(())
                    } else {
                        match spec.scope() {
                            registry::CommandScope::Fleet => {
                                crate::trust::guard(&mut ctx, spec.name, mutating && !deferred)
                            }
                            registry::CommandScope::LocalAccount => Ok(()),
                        }
                    };
                    let result = guard.and_then(|()| handler(&mut ctx));
                    // Unsigned leftovers of a failed change are undone
                    // before the lock is released.
                    let result = match crate::trust::settle(&mut ctx) {
                        Ok(()) => result,
                        Err(e) => result.and(Err(e)),
                    };
                    #[cfg(feature = "native")]
                    if let Some(observer) = &observer {
                        observer.record(&mut ctx);
                    }
                    result
                }
            };
            #[cfg(feature = "native")]
            if let Some(observer) = observer {
                observer.deliver(&mut ctx);
            }
            (result, ctx.take_diagnostics(), ctx.failed())
        }
        Err(err) => (Err(err), Vec::new(), false),
    };
    finish(spec, result, diagnostics, failed)
}

/// Run a read while another command of this process is running: the result of
/// [`execute`] without the guard's crash recovery. A journal found now can be
/// the live one of that command (a plain `doctor` writes one without the
/// mutation lock), never debris to undo. Only for commands the guard does not
/// verify (absent from `trust::SECURITY_CONSUMING`): recovery is then all it
/// does. Not even the migration of a legacy repo is left out, since only a
/// command that changes something runs it.
#[cfg(feature = "native")]
pub(crate) fn execute_beside(
    spec: &'static CommandSpec,
    globals: Globals,
    params: &Params,
) -> (Envelope, i32) {
    let (result, diagnostics, failed) = match Context::new(globals) {
        Ok(mut ctx) => {
            ctx.is_tty = false;
            let result = (spec.handler)(&mut ctx, params);
            (result, ctx.take_diagnostics(), ctx.failed())
        }
        Err(err) => (Err(err), Vec::new(), false),
    };
    finish(spec, result, diagnostics, failed)
}

/// [`execute_beside`] for a read that the guard verifies: the answer when the
/// signed state verifies and the command succeeds, else `None`. A failure next
/// to a running command proves nothing, so it is never reported: the caller
/// runs the command in its turn, behind the full guard.
#[cfg(feature = "native")]
pub(crate) fn execute_verified_beside(
    spec: &'static CommandSpec,
    globals: Globals,
    params: &Params,
) -> Option<(Envelope, i32)> {
    let mut ctx = Context::new(globals).ok()?;
    ctx.is_tty = false;
    if !crate::trust::guard_beside(&mut ctx, spec.name).ok()? {
        return None;
    }
    let value = (spec.handler)(&mut ctx, params).ok()?;
    (!ctx.failed()).then(|| finish(spec, Ok(value), ctx.take_diagnostics(), false))
}

/// The envelope and exit code of a command that ended.
fn finish(
    spec: &CommandSpec,
    result: Result<Value, MusterError>,
    mut diagnostics: Vec<crate::output::Diagnostic>,
    failed: bool,
) -> (Envelope, i32) {
    let (ok, result, code) = match result {
        Ok(value) if failed => (false, value, 1),
        Ok(value) => (true, value, 0),
        Err(err) => {
            let mut diagnostic = err.to_diagnostic();
            if err.code() == "confirmation_required" && diagnostic.suggestion.is_none() {
                let command = spec.name.replace('.', " ");
                diagnostic = diagnostic.with_suggestion(format!(
                    "Repeat `muster {command}` with the same arguments and add --yes."
                ));
            }
            diagnostics.push(diagnostic);
            (false, Value::Null, err.exit_code())
        }
    };
    (Envelope::new(spec.name, ok, result, diagnostics), code)
}
