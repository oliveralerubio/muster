//! Error-path suggestion engine («did you mean...?»): transposed verb-noun
//! recovery, nested command discovery, cross-CLI flag habits, shell aliases,
//! and fuzzy matching for subcommands, flags, and enum values.
//!
//! Only invoked when clap rejects user input — zero cost on valid runs.

use std::ffi::OsString;

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, Command};

use crate::registry;

/// Produce up to a few helpful `tip: ...` lines beyond what clap already emitted.
pub fn extra_tips(
    err: &clap::Error,
    args: &[OsString],
    resolved: &Command,
    path: &str,
    rendered: &str,
) -> Vec<String> {
    let existing: Vec<String> = rendered
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("tip:"))
        .map(str::to_ascii_lowercase)
        .collect();
    let has_clap_tip = !existing.is_empty();
    let mut tips = Vec::new();

    match err.kind() {
        ErrorKind::InvalidSubcommand => {
            if let Some(ContextValue::String(invalid)) = err.get(ContextKind::InvalidSubcommand) {
                if path.is_empty() {
                    if let Some(tip) = transposed_verb_noun_tip(args, resolved) {
                        push_unique(&mut tips, &existing, tip);
                    } else if let Some(tip) = nested_subcommand_tip(invalid) {
                        push_unique(&mut tips, &existing, tip);
                    }
                }
                if !has_clap_tip && tips.is_empty() {
                    if let Some(best) = best_subcommand_match(invalid, resolved) {
                        push_unique(&mut tips, &existing, format!("tip: did you mean '{best}'?"));
                    }
                }
            }
        }
        ErrorKind::UnknownArgument => {
            if let Some(ContextValue::String(invalid)) = err.get(ContextKind::InvalidArg) {
                if invalid.starts_with('-') {
                    if let Some(tip) = cross_cli_flag_tip(invalid, resolved) {
                        push_unique(&mut tips, &existing, tip);
                    }
                    if !has_clap_tip && tips.is_empty() {
                        if let Some(raw_flag) = invalid.strip_prefix("--") {
                            let flag_name = raw_flag.split('=').next().unwrap_or(raw_flag);
                            if let Some(best) = best_flag_match(flag_name, resolved) {
                                push_unique(
                                    &mut tips,
                                    &existing,
                                    format!("tip: did you mean '--{best}'?"),
                                );
                            }
                        }
                    }
                }
            }
        }
        ErrorKind::InvalidValue => {
            if let Some(ContextValue::String(invalid)) = err.get(ContextKind::InvalidValue) {
                let valid = match err.get(ContextKind::ValidValue) {
                    Some(ContextValue::Strings(vals)) => vals.as_slice(),
                    _ => &[],
                };
                if path == "completion" {
                    match invalid.trim().to_ascii_lowercase().as_str() {
                        "pwsh" => push_unique(
                            &mut tips,
                            &existing,
                            "tip: did you mean 'powershell'?".into(),
                        ),
                        "nu" => {
                            push_unique(&mut tips, &existing, "tip: did you mean 'nushell'?".into())
                        }
                        _ => {}
                    }
                }
                if !has_clap_tip && tips.is_empty() && !valid.is_empty() {
                    let cand_refs: Vec<&str> = valid.iter().map(String::as_str).collect();
                    if let Some(best) = best_string_match(invalid, &cand_refs) {
                        push_unique(&mut tips, &existing, format!("tip: did you mean '{best}'?"));
                    }
                }
            }
        }
        _ => {}
    }

    tips
}

fn push_unique(tips: &mut Vec<String>, existing: &[String], tip: String) {
    let lower = tip.to_ascii_lowercase();
    if !existing.contains(&lower) && !tips.iter().any(|t| t.to_ascii_lowercase() == lower) {
        tips.push(tip);
    }
}

/// Detect `muster <verb> <group>` (e.g. `muster add secret`, `muster list skills`)
/// and suggest `muster <group> <verb>`.
fn transposed_verb_noun_tip(args: &[OsString], root: &Command) -> Option<String> {
    let tokens = positional_like_tokens(args);
    let (tok0, tok1) = (tokens.first()?.as_str(), tokens.get(1)?.as_str());
    let group_cmd = find_subcommand_or_alias(root, tok1)?;
    let leaf_cmd = find_subcommand_or_alias(group_cmd, tok0)?;
    Some(format!(
        "tip: did you mean 'muster {} {}'?",
        group_cmd.get_name(),
        leaf_cmd.get_name()
    ))
}

fn find_subcommand_or_alias<'a>(cmd: &'a Command, name: &str) -> Option<&'a Command> {
    let lower = name.to_ascii_lowercase();
    cmd.get_subcommands()
        .find(|sub| sub.get_name() == lower || sub.get_all_aliases().any(|a| a == lower))
}

/// Extract non-flag tokens after argv[0] before `--`, skipping values of known
/// value-taking global flags.
fn positional_like_tokens(args: &[OsString]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for arg in args.iter().skip(1) {
        let s = arg.to_string_lossy();
        if s == "--" {
            break;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            s.as_ref(),
            "--config" | "--format" | "--expect-signer" | "--expect-state"
        ) {
            skip_next = true;
            continue;
        }
        if s.starts_with('-') {
            continue;
        }
        out.push(s.into_owned());
    }
    out
}

/// When the user runs a nested verb directly at root (e.g. `muster login`,
/// `muster rotate`, `muster update`), point to the parent group(s).
fn nested_subcommand_tip(invalid: &str) -> Option<String> {
    let query = invalid.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut near = Vec::new();

    for spec in registry::COMMANDS {
        if !spec.name.contains('.') {
            continue;
        }
        let leaf = spec.name.rsplit('.').next().unwrap_or(spec.name);
        let typed = format!("muster {}", spec.name.replace('.', " "));
        if leaf == query {
            if !exact.contains(&typed) {
                exact.push(typed);
            }
        } else if query.len() >= 4
            && strsim::damerau_levenshtein(&query, leaf) <= 1
            && !near.contains(&typed)
        {
            near.push(typed);
        }
    }

    let matches = if !exact.is_empty() { exact } else { near };
    match matches.len() {
        0 => None,
        1 => Some(format!("tip: did you mean '{}'?", matches[0])),
        _ => {
            let shown: Vec<String> = matches
                .into_iter()
                .take(4)
                .map(|c| format!("'{c}'"))
                .collect();
            Some(format!(
                "tip: '{invalid}' is a subcommand under: {}",
                shown.join(", ")
            ))
        }
    }
}

/// Translate muscle-memory flags from `gh`, `cargo`, `uv`, and `vercel`.
fn cross_cli_flag_tip(flag: &str, resolved: &Command) -> Option<String> {
    let has_long = |name: &str| resolved.get_arguments().any(|a| a.get_long() == Some(name));
    match flag {
        "--json" => Some("tip: use '--format json' for structured JSON output".into()),
        "--output-format" => Some("tip: use '--format <FORMAT>' (text or json)".into()),
        "--output" | "-o" if !has_long("output") => {
            Some("tip: use '--format <FORMAT>' (text or json)".into())
        }
        "--force" | "--confirm" | "-f" if !has_long("force") => {
            Some("tip: use '--yes' (-y) to confirm without prompting".into())
        }
        "--dry" | "--simulate" | "--noop" if !has_long("dry") => {
            Some("tip: use '--dry-run' (-n) to preview changes without writing".into())
        }
        "--silent" if !has_long("silent") => {
            Some("tip: use '--quiet' (-q) to silence progress output".into())
        }
        "--debug" if !has_long("debug") => {
            Some("tip: use '--verbose' (-v) for detailed progress output".into())
        }
        "--no-color" => Some("tip: set NO_COLOR=1 to disable colored output".into()),
        _ => None,
    }
}

fn best_subcommand_match<'a>(input: &str, cmd: &'a Command) -> Option<&'a str> {
    let pairs: Vec<(&str, &'a str)> = cmd
        .get_subcommands()
        .flat_map(|sub| {
            let canonical = sub.get_name();
            std::iter::once((canonical, canonical))
                .chain(sub.get_all_aliases().map(move |alias| (alias, canonical)))
        })
        .collect();
    best_pair_match(input, &pairs)
}

fn best_flag_match<'a>(input: &str, cmd: &'a Command) -> Option<&'a str> {
    let candidates: Vec<&'a str> = cmd
        .get_arguments()
        .filter_map(Arg::get_long)
        .filter(|name| *name != "help" && *name != "version")
        .collect();
    best_string_match(input, &candidates)
}

fn best_string_match<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let pairs: Vec<(&str, &'a str)> = candidates.iter().map(|&c| (c, c)).collect();
    best_pair_match(input, &pairs)
}

fn best_pair_match<'a>(input: &str, pairs: &[(&str, &'a str)]) -> Option<&'a str> {
    let query = input.to_ascii_lowercase();
    let mut best: Option<(usize, f64, &'a str)> = None;
    for &(probe, canonical) in pairs {
        let lower = probe.to_ascii_lowercase();
        let dist = strsim::damerau_levenshtein(&query, &lower);
        let jw = strsim::jaro_winkler(&query, &lower);
        let max_dist = 2.max(lower.len() / 3);
        if dist <= max_dist || jw >= 0.72 {
            let replace = match best {
                None => true,
                Some((b_dist, b_jw, _)) => dist < b_dist || (dist == b_dist && jw > b_jw),
            };
            if replace {
                best = Some((dist, jw, canonical));
            }
        }
    }
    best.map(|(_, _, c)| c)
}
