//! `muster schema`: export the manifest JSON Schema, command registry and config path.

use serde_json::json;

use crate::context::Context;
use crate::errors::MusterError;
use crate::manifest;
use crate::registry::{self, CommandSpec, ParamKind, ParamSpec, Params};

pub const SPEC: CommandSpec = CommandSpec {
    name: "schema",
    about: "Export the manifest JSON Schema and the command list",
    params: &[ParamSpec {
        name: "command",
        about: "Export one command by its dotted name",
        kind: ParamKind::String,
        required: false,
        positional: false,
    }],
    mutating: false,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<serde_json::Value, MusterError> {
    if let Some(name) = params.get_string("command") {
        let spec = registry::find(name).ok_or_else(|| {
            let mut nearby: Vec<_> = registry::COMMANDS
                .iter()
                .map(|spec| (strsim::damerau_levenshtein(name, spec.name), spec.name))
                .collect();
            nearby.sort_unstable();
            let names: Vec<_> = nearby.into_iter().take(3).map(|(_, name)| name).collect();
            MusterError::Usage(format!("unknown command {name:?}")).with_diagnostic(
                "usage",
                Some(format!("Closest command names: {}", names.join(", "))),
            )
        })?;
        return Ok(json!({
            "commands": [spec],
            "config_path": ctx.config_dir,
        }));
    }
    Ok(json!({
        "manifest_schema": manifest::json_schema(),
        "commands": registry::commands_json(),
        "config_path": ctx.config_dir,
    }))
}
