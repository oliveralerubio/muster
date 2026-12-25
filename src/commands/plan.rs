//! `muster plan` (show the exact diff, never write) and `muster rollback <n>`.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::context::Context;
use crate::engine::{self, Options, Target};
use crate::errors::MusterError;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

/// `--project DIR`, shared by `plan` and `sync`.
pub const PROJECT_PARAM: ParamSpec = ParamSpec {
    name: "project",
    about: "Apply the project layer in DIR/.muster/muster.toml to DIR's project files",
    kind: ParamKind::String,
    required: false,
    positional: false,
};

pub const SPEC: CommandSpec = CommandSpec {
    name: "plan",
    about: "Show what sync would change (exact diff, secrets redacted) without writing",
    params: &[
        PROJECT_PARAM,
        ParamSpec {
            name: "explain",
            about: "Also report the layer precedence and the layers that apply",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "unchanged",
            about: "List at most this many unchanged files per agent, and add `unchanged` with \
                    how many there are (default: list them all). Changed and drifted files are \
                    always listed",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
    ],
    mutating: false,
    handler: plan,
};

pub const ROLLBACK_SPEC: CommandSpec = CommandSpec {
    name: "rollback",
    about: "Restore the managed files of a previous generation",
    params: &[ParamSpec {
        name: "generation",
        about: "Generation number to restore",
        kind: ParamKind::Int,
        required: true,
        positional: true,
    }],
    mutating: true,
    handler: rollback,
};

/// Target from `--project`.
pub fn target(params: &Params) -> Result<Target, MusterError> {
    match params.get_string("project") {
        None => Ok(Target::Global),
        Some(dir) => {
            let dir = PathBuf::from(dir);
            let dir = crate::platform::canonicalize(&dir).map_err(|e| {
                MusterError::Usage(format!("project directory {}: {e}", dir.display()))
            })?;
            Ok(Target::Project(dir))
        }
    }
}

fn plan(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let options = Options {
        target: target(params)?,
        agent: None,
    };
    let explain = params.get_bool("explain");
    let keep = params
        .get_int("unchanged")
        .map(|n| {
            usize::try_from(n)
                .map_err(|_| MusterError::Usage("--unchanged must not be negative".into()))
        })
        .transpose()?;
    let mut result = if !explain {
        if let Some(cached) = engine::try_converged_fast_path(ctx, &options, true) {
            cached
        } else {
            let plan = engine::plan(ctx, &options)?;
            let out = plan.to_json(true, false, plan.base_generation());
            plan.maybe_save_stat_cache(ctx, &out, false);
            out
        }
    } else {
        let plan = engine::plan(ctx, &options)?;
        let mut out = plan.to_json(true, false, plan.base_generation());
        out["explain"] = plan.explain();
        out
    };
    if let Some(keep) = keep {
        fold_unchanged(&mut result, keep);
    }
    Ok(super::text::human(ctx, result, super::text::plan))
}

/// Keep at most `keep` of the files each agent's plan leaves as they are, and
/// count them all in `unchanged`: an account has thousands, next to a handful
/// of changes. Changed and drifted files always stay.
fn fold_unchanged(plan: &mut Value, keep: usize) {
    let fold = |owner: &mut Value| {
        let mut unchanged = 0;
        if let Some(files) = owner["files"].as_array_mut() {
            files.retain(|file| {
                if file["changed"] == true || file["drift"] == true {
                    return true;
                }
                unchanged += 1;
                unchanged <= keep
            });
            owner["unchanged"] = json!(unchanged);
        }
    };
    if let Some(agents) = plan.get_mut("agents").and_then(Value::as_array_mut) {
        agents.iter_mut().for_each(fold);
        fold(plan);
    }
}

fn rollback(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let n = params
        .get_int("generation")
        .filter(|n| *n > 0)
        .ok_or_else(|| MusterError::Usage("generation must be a positive number".into()))?;
    engine::rollback(ctx, n as u64)
}
