//! `muster history`: restorable generations and the local audit events.

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::output::Format;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

/// Items of each list the text output shows without `--limit`.
const TEXT_LIMIT: usize = 10;
/// Config repo commits are never listed beyond the newest 50.
const COMMITS: usize = 50;

pub const SPEC: CommandSpec = CommandSpec {
    name: "history",
    about: "List generations (see `muster rollback`), local events, and config repo commits",
    params: &[
        ParamSpec {
            name: "limit",
            about: "Newest items to show of each list (default: 10 as text, everything as JSON). \
                    Limited JSON adds `total` and `older`, and gives each generation's \
                    `file_count` instead of `files`",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "before",
            about: "Return only the items older than this cursor, taken from `older` in the \
                    previous page (needs --format json and --limit)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
    ],
    mutating: false,
    handler: run,
};

/// Where a page ends: before a generation number, or before a byte of the
/// event log.
enum Cursor {
    Generations(u64),
    Events(u64),
}

impl Cursor {
    fn parse(text: &str) -> Option<Self> {
        let (list, position) = text.split_once(':')?;
        let position = position.parse().ok()?;
        match list {
            "generations" => Some(Self::Generations(position)),
            "events" => Some(Self::Events(position)),
            _ => None,
        }
    }
}

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let limit = params
        .get_int("limit")
        .map(|n| {
            usize::try_from(n)
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| MusterError::Usage("--limit must be a positive number".into()))
        })
        .transpose()?;
    let text = ctx.format == Format::Text;
    if let Some(before) = params.get_string("before") {
        let cursor = Cursor::parse(before).ok_or_else(|| {
            MusterError::Usage(format!(
                "'{before}' is not a history cursor; pass a value of `older` from the previous page"
            ))
        })?;
        return match limit {
            Some(limit) if !text => older_page(ctx, limit, cursor),
            _ => Err(MusterError::Usage(
                "--before needs --format json and --limit".into(),
            )),
        };
    }
    let limit = match limit {
        Some(limit) => limit,
        None if text => TEXT_LIMIT,
        None => {
            return Ok(json!({
                "generations": crate::engine::generations(&ctx.state_dir)?,
                "events": crate::audit::events(&ctx.state_dir)?,
                "commits": crate::git::recent_commits(&ctx.config_dir, COMMITS),
            }))
        }
    };

    let (generations, older_generations, next) =
        crate::engine::generation_page(&ctx.state_dir, limit, None)?;
    let (events, start) = crate::audit::page(&ctx.state_dir, limit, None)?;
    let older_events = crate::audit::count_before(&ctx.state_dir, start)?;
    if text {
        let commits = crate::git::recent_commits(&ctx.config_dir, COMMITS);
        let hidden = older_generations + older_events + commits.len().saturating_sub(limit);
        let shown = json!({
            "generations": generations,
            "events": events,
            "commits": commits.into_iter().take(limit).collect::<Vec<_>>(),
        });
        return Ok(Value::String(super::text::history(&shown, hidden)));
    }
    Ok(json!({
        "total": {
            "generations": generations.len() + older_generations,
            "events": events.len() + older_events,
        },
        "older": {
            "generations": next.map(|n| format!("generations:{n}")),
            "events": (older_events > 0).then(|| format!("events:{start}")),
        },
        "generations": generations,
        "events": events,
        "commits": crate::git::recent_commits(&ctx.config_dir, limit.min(COMMITS)),
    }))
}

/// The page before `cursor`, of the one list it names. It carries no total:
/// counting events reads the whole log, and the first page already did.
fn older_page(ctx: &Context, limit: usize, cursor: Cursor) -> Result<Value, MusterError> {
    match cursor {
        Cursor::Generations(before) => {
            let (generations, _, next) =
                crate::engine::generation_page(&ctx.state_dir, limit, Some(before))?;
            Ok(json!({
                "older": { "generations": next.map(|n| format!("generations:{n}")) },
                "generations": generations,
            }))
        }
        Cursor::Events(before) => {
            let (events, start) = crate::audit::page(&ctx.state_dir, limit, Some(before))?;
            Ok(json!({
                "older": { "events": (start > 0).then(|| format!("events:{start}")) },
                "events": events,
            }))
        }
    }
}
