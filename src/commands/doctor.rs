//! `muster doctor`: check machine health, agent configurations, permissions,
//! repository and vault state.

use serde_json::Value;

use crate::context::Context;
use crate::doctor;
use crate::errors::MusterError;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

pub const SPEC: CommandSpec = CommandSpec {
    name: "doctor",
    about: "Diagnose system health, agent configurations, permissions, repository and vault state",
    params: &[ParamSpec {
        name: "fix",
        about:
            "Apply each diagnostic's repair: safe ones right away, ones that overwrite, move or cancel something after confirmation (backups kept)",
        kind: ParamKind::Bool,
        required: false,
        positional: false,
    }, ParamSpec {
        name: "check-keys",
        about: "Opt in to checking OPENROUTER_API_KEY validity, expiry and spending limit with OpenRouter",
        kind: ParamKind::Bool,
        required: false,
        positional: false,
    }, ParamSpec {
        name: "offline",
        about: "Skip optional API key network checks",
        kind: ParamKind::Bool,
        required: false,
        positional: false,
    }],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let fix = params.get_bool("fix");
    let result = doctor::run(
        ctx,
        fix,
        params.get_bool("check-keys"),
        params.get_bool("offline"),
    )?;
    let ran = fix && !ctx.dry_run;
    Ok(super::text::human(ctx, result, |r| {
        super::text::doctor(r, ran)
    }))
}
