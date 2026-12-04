//! `muster version`: print version and platform metadata.

use serde_json::json;

use crate::commands::text;
use crate::context::Context;
use crate::errors::MusterError;
use crate::machine;
use crate::registry::{CommandSpec, Params};

pub const SPEC: CommandSpec = CommandSpec {
    name: "version",
    about: "Print Muster version and platform information",
    params: &[],
    mutating: false,
    handler: run,
};

fn run(ctx: &mut Context, _params: &Params) -> Result<serde_json::Value, MusterError> {
    let version = env!("CARGO_PKG_VERSION");
    let platform = machine::platform();
    let data = json!({
        "name": "muster",
        "version": version,
        "platform": platform,
    });
    Ok(text::human(ctx, data, |_| {
        format!("muster {version} ({platform})")
    }))
}
