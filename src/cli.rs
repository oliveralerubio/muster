//! Thin CLI adapter: the clap parser is built from `registry::COMMANDS`, so the
//! CLI, MCP, web API and `muster schema` all describe the same commands.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::builder::PossibleValuesParser;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, ArgMatches, Command, ValueHint};
use serde_json::Value;

use crate::cli_help;
use crate::cli_suggest;
use crate::commands::mcp_server;
use crate::context::{Context, Globals};
use crate::errors::MusterError;
use crate::output::{self, Envelope, Format};
use crate::registry::{self, CommandSpec, ParamKind, Params};

/// Command name used in the envelope when no command could be resolved.
const ROOT: &str = "muster";

/// Parse `args` (including argv[0]), run the command, print the result and
/// return the process exit code.
pub fn main<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    // Git runs this binary as `git-remote-muster` for `muster://` remotes.
    if args
        .first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .is_some_and(|n| n == crate::hub::HELPER_NAME)
    {
        return crate::hub::remote_helper(&args);
    }
    crate::hub::activate_helper();
    let matches = match parse_args(&args) {
        Ok(matches) => matches,
        Err(err) => return clap_failure(&err, &args),
    };
    let (name, sub) = leaf(&matches);
    let spec = registry::find(&name).expect("parser is built from the registry");
    let globals = globals(&matches);
    if spec.name == crate::mcp::SPEC.name {
        let p = params(spec, sub);
        if p.get_string("http").is_some() {
            return crate::mcp::http::serve(globals, &p);
        }
        let http_only = ["allow-origin", "fetch-timeout", "max-response-bytes"]
            .into_iter()
            .find(|flag| p.get_int(flag).is_some() || !p.get_list(flag).is_empty());
        if let Some(flag) = http_only {
            let err = MusterError::Usage(format!("--{flag} needs --http <addr>"));
            if globals.format == Some(Format::Json) {
                let envelope =
                    Envelope::new(spec.name, false, Value::Null, vec![err.to_diagnostic()]);
                output::render(&envelope, Format::Json, globals.quiet);
            } else {
                eprintln!("muster mcp: error[usage]: {err}");
            }
            return err.exit_code();
        }
        let pinned = p.get_string("agent").map(str::to_owned);
        return crate::mcp::serve(globals, pinned);
    }
    let (format, quiet) = (globals.format.unwrap_or(Format::Text), globals.quiet);
    let mut p = params(spec, sub);
    // Global flags that also appear in some command `ParamSpec`s are lifted
    // from root/globals so subcommands never shadow `-y` or `--expect-*`.
    if globals.yes && spec.params.iter().any(|param| param.name == "yes") {
        p.set("yes", Value::Bool(true));
    }
    if p.get_string("expect-state").is_none() {
        if let Some(state) = matches.get_one::<String>("expect-state") {
            p.set("expect-state", Value::from(state.as_str()));
        }
    }
    if p.get_string("expect-signer").is_none() {
        if let Some(signer) = matches.get_one::<String>("expect-signer") {
            p.set("expect-signer", Value::from(signer.as_str()));
        }
    }
    if spec.name == crate::commands::secret::EXEC.name {
        return secret_exec(globals, &p);
    }
    let (mut envelope, code) = execute(spec, globals, &p, true);
    // The exact line to repeat; when it cannot be shown (a credential in the
    // arguments) the suggestion says to repeat the command with --yes.
    let line = repeat_with_yes(&args);
    for d in envelope
        .diagnostics
        .iter_mut()
        .filter(|d| d.code == "confirmation_required")
    {
        d.fix = line.clone();
    }
    if spec.name == crate::commands::ui::SPEC.name && envelope.ok && envelope.result.is_null() {
        if format == Format::Text {
            output::render_stderr(&envelope.diagnostics, quiet);
        }
        return code;
    }
    output::render(&envelope, format, quiet);
    code
}

/// The command line the user ran, with `--yes` added (before a `--`): the
/// exact fix for a confirmation no terminal could answer. `None` when an
/// argument is not text or may carry a credential (a header, environment
/// value, token or URL with a user part), which must never be echoed.
fn repeat_with_yes(args: &[OsString]) -> Option<String> {
    const SECRET_HINTS: [&str; 8] = [
        "header", "env", "token", "secret", "password", "auth", "key", "bearer",
    ];
    let mut words = vec!["muster".to_string()];
    let mut yes_added = false;
    for arg in args.iter().skip(1) {
        let arg = arg.to_str()?;
        let lower = arg.to_ascii_lowercase();
        let flag = lower.trim_start_matches('-');
        let credential_url =
            arg.contains("://") && arg.split("://").nth(1)?.split('/').next()?.contains('@');
        // Any `NAME=value` may be a credential, whatever its name.
        let named_value = arg.contains('=') && !arg.starts_with("--format=");
        if credential_url
            || named_value
            || (lower.starts_with('-') && SECRET_HINTS.iter().any(|h| flag.contains(h)))
            || arg.starts_with("-e")
            || arg.starts_with("-H")
            || lower.contains("authorization")
            || lower.contains("bearer ")
        {
            return None;
        }
        if arg == "--" && !yes_added {
            words.push("--yes".into());
            yes_added = true;
        }
        if arg != "--yes" || yes_added {
            words.push(shell_quote(arg));
        }
    }
    if !yes_added {
        words.push("--yes".into());
    }
    Some(words.join(" "))
}

fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:=@%+,-".contains(c));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn parse_args(args: &[OsString]) -> Result<ArgMatches, clap::Error> {
    let mut parser = command();
    let error = match parser.try_get_matches_from_mut(args) {
        Ok(matches) => return Ok(matches),
        Err(error) => error,
    };
    if error.kind() == ErrorKind::UnknownArgument && args.iter().any(|arg| arg == "mcp-server") {
        // Support --args '-c,SCRIPT' without consuming Muster flags or splitting
        // any argument the normal parser already accepts.
        let mut rest = args.iter().peekable();
        let mut expanded = Vec::new();
        while let Some(arg) = rest.next() {
            let pair = rest
                .peek()
                .and_then(|arg| arg.to_str())
                .filter(|arg| arg.starts_with('-'))
                .and_then(|arg| arg.split_once(','));
            if let Some((flag, value)) = pair.filter(|_| arg == "--args") {
                expanded.push(OsString::from(format!("--args={flag}")));
                expanded.push(OsString::from(format!("--args={value}")));
                rest.next();
            } else {
                expanded.push(arg.clone());
                if arg == "--" {
                    expanded.extend(rest.cloned());
                    break;
                }
            }
        }
        return parser
            .try_get_matches_from(expanded)
            .ok()
            .filter(|matches| leaf(matches).0 == crate::commands::mcp_server::ADD.name)
            .ok_or(error);
    }
    if error.kind() == ErrorKind::UnknownArgument && is_completion_invocation(args) {
        if let Some(expanded) = normalize_completion_shell_flag(args) {
            return parser.try_get_matches_from(expanded);
        }
    }
    Err(error)
}

fn is_completion_invocation(args: &[OsString]) -> bool {
    args.iter().skip(1).take_while(|a| *a != "--").any(|a| {
        matches!(
            a.to_str(),
            Some("completion" | "completions" | "generate-shell-completion")
        )
    })
}

/// Accept `gh`-style `muster completion -s <shell>` / `--shell <shell>` by
/// rewriting the flag to the positional `<shell>` argument.
fn normalize_completion_shell_flag(args: &[OsString]) -> Option<Vec<OsString>> {
    let mut out = Vec::with_capacity(args.len());
    let mut changed = false;
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.push(arg.clone());
            out.extend(iter.cloned());
            break;
        }
        let s = arg.to_string_lossy();
        if s == "-s" || s == "--shell" {
            let val = iter.next()?;
            out.push(val.clone());
            changed = true;
        } else if let Some(val) = s.strip_prefix("--shell=") {
            out.push(OsString::from(val));
            changed = true;
        } else {
            out.push(arg.clone());
        }
    }
    changed.then_some(out)
}

fn secret_exec(globals: Globals, params: &Params) -> i32 {
    let quiet = globals.quiet;
    let mut diagnostics = Vec::new();
    let result = Context::new(globals).and_then(|mut ctx| {
        let name = crate::commands::secret::EXEC.name;
        ctx.expect_signer = params.get_string("expect-signer").map(str::to_owned);
        ctx.expect_state = params.get_string("expect-state").map(str::to_owned);
        let result = crate::trust::guard(&mut ctx, name, false)
            .and_then(|()| crate::commands::secret::exec_with_secrets(&mut ctx, params));
        diagnostics = ctx.take_diagnostics();
        result
    });
    let code = result.unwrap_or_else(|error| {
        diagnostics.push(error.to_diagnostic());
        error.exit_code()
    });
    let diagnostics: Vec<_> = diagnostics
        .into_iter()
        .map(|d| crate::remedy::explain(d, crate::commands::secret::EXEC.name))
        .collect();
    output::render_stderr(&diagnostics, quiet);
    code
}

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
    execute_with(
        spec,
        globals,
        interactive,
        (
            expect_signer,
            expect_state,
            sync_cloud_pull,
            read_only_override,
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
    (expect_signer, expect_state, sync_cloud_pull, read_only_override): (
        Option<String>,
        Option<String>,
        bool,
        bool,
    ),
    read_only: bool,
    handler: impl FnOnce(&mut Context) -> Result<Value, MusterError>,
) -> (Envelope, i32) {
    let mutating = spec.mutating && !read_only_override;
    let (result, mut diagnostics, failed) = match Context::new(globals) {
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
            let deferred = spec.name == crate::commands::connection::ADD.name;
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
                crate::lock::acquire_for(&ctx.state_dir, wait).map(Some)
            } else {
                Ok(None)
            };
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
                    guard.and_then(|()| handler(&mut ctx))
                }
            };
            (result, ctx.take_diagnostics(), ctx.failed())
        }
        Err(err) => (Err(err), Vec::new(), false),
    };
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

/// The full clap parser: global options plus one (nested) subcommand per spec.
pub fn command() -> Command {
    let flag = |name: &'static str, short: char, help: &'static str| {
        Arg::new(name)
            .short(short)
            .long(name)
            .help(help)
            .action(ArgAction::SetTrue)
            .global(true)
            .help_heading("Global options")
    };
    let root = Command::new(ROOT)
        .about("Sync machines, AI agent configuration and secrets")
        .version(env!("CARGO_PKG_VERSION"))
        .styles(cli_help::styles())
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .value_hint(ValueHint::DirPath)
                .env("MUSTER_CONFIG")
                .help("Config repository [default: $XDG_CONFIG_HOME/muster]")
                .global(true)
                .help_heading("Global options"),
        )
        .arg(
            Arg::new("format")
                .long("format")
                .value_name("FORMAT")
                .env("MUSTER_FORMAT")
                .value_parser(["text", "json"])
                .default_value("text")
                .help("Output format")
                .global(true)
                .help_heading("Global options"),
        )
        .arg(
            Arg::new("expect-signer")
                .long("expect-signer")
                .value_name("KEY")
                .env("MUSTER_EXPECT_SIGNER")
                .help(
                    "Full public key (musterpk1...) or full SHA256 fingerprint the fleet \
                     signer must have when this machine pins a fleet for the first time",
                )
                .global(true)
                .help_heading("Global options"),
        )
        .arg(
            Arg::new("expect-state")
                .long("expect-state")
                .value_name("SHA256")
                .env("MUSTER_EXPECT_STATE")
                .help(
                    "Payload SHA-256 (from `muster trust show` on a trusted machine) of the \
                     one fleet state this machine may take as its origin when it pins a fleet \
                     for the first time",
                )
                .global(true)
                .help_heading("Global options"),
        )
        .arg(flag(
            "yes",
            'y',
            "Assume yes for confirmations (required without a TTY)",
        ))
        .arg(flag(
            "dry-run",
            'n',
            "Show what would change without writing anything",
        ))
        .arg(flag("quiet", 'q', "Silence progress output").conflicts_with("verbose"))
        .arg(flag("verbose", 'v', "Show detailed progress output"));

    let built = registry::COMMANDS.iter().fold(root, |root, spec| {
        let path: Vec<&'static str> = spec.name.split('.').collect();
        insert(root, &path, spec)
    });
    let aliased = apply_aliases(built, &[]);
    let help_template = cli_help::render_root_help_template(&aliased);
    aliased
        .help_template(help_template)
        .after_help(cli_help::ROOT_EXAMPLES)
}

/// Help text of each command group that has no spec of its own, by dotted
/// path. `tests/test_cli_base.rs` and `tests/test_onboarding_join.rs` rely on
/// every group having a non-empty description.
const GROUPS: &[(&str, &str)] = &[
    (
        "connection",
        "Connect accounts through OAuth so agents use them without copying API keys",
    ),
    (
        "cloud",
        "Link this fleet to Muster Cloud and manage the link",
    ),
    (
        "provider",
        "Manage AI providers and agent subscription sign-in",
    ),
    (
        "machine",
        "List, add, assign, sync and remove fleet machines",
    ),
    (
        "secret",
        "Store, share, inject and audit secrets in the vault",
    ),
    ("skill", "Add, import, update and customize agent skills"),
    ("skill.file", "Read, write or list files inside a skill"),
    ("member", "Manage team members, their roles and profiles"),
    ("group", "Manage secret groups and who can read them"),
    (
        "profile",
        "Manage configuration profiles for machines, members and groups",
    ),
    (
        "mcp-server",
        "Manage the MCP servers rendered into every agent",
    ),
    (
        "remote-agent",
        "Issue and revoke tokens for agents that reach `muster mcp --http`",
    ),
    (
        "hub",
        "Serve this fleet to invited machines over an encrypted peer channel",
    ),
    ("schedule", "Run `muster sync` on a timer"),
    ("self", "Update this Muster installation"),
    (
        "import",
        "Import secrets, dotfiles or config from other tools",
    ),
    ("proposal", "Propose, list and accept configuration changes"),
    (
        "trust",
        "Inspect and maintain the signed fleet state (trust pin)",
    ),
];

fn group_about(path: &str) -> &'static str {
    GROUPS
        .iter()
        .find(|(name, _)| *name == path)
        .map_or("", |(_, about)| about)
}

/// Insert `spec` under `parent` following its dotted path, creating group
/// commands (`secret` for `secret.add`) on the way. A spec named like an
/// existing group (`agents` next to `agents.apply`) makes the group runnable.
fn insert(parent: Command, path: &[&'static str], spec: &'static CommandSpec) -> Command {
    match path {
        [] => parent,
        [name] if parent.find_subcommand(name).is_some() => parent.mut_subcommand(name, |group| {
            with_params(
                group
                    .about(spec.about)
                    .subcommand_required(false)
                    .arg_required_else_help(false),
                spec,
            )
        }),
        [name] => parent.subcommand(leaf_command(name, spec)),
        [group, rest @ ..] => {
            let parent = if parent.find_subcommand(group).is_some() {
                parent
            } else {
                let dotted = spec
                    .name
                    .split('.')
                    .take(spec.name.split('.').count() - rest.len())
                    .collect::<Vec<_>>()
                    .join(".");
                let mut cmd = Command::new(*group)
                    .about(group_about(&dotted))
                    .subcommand_required(true)
                    .arg_required_else_help(true);
                let examples = cli_help::group_examples(&dotted);
                if !examples.is_empty() {
                    cmd = cmd.after_help(examples);
                }
                parent.subcommand(cmd)
            };
            parent.mut_subcommand(group, |sub| insert(sub, rest, spec))
        }
    }
}

fn leaf_command(name: &'static str, spec: &'static CommandSpec) -> Command {
    with_params(Command::new(name).about(spec.about), spec)
}

fn with_params(cmd: Command, spec: &'static CommandSpec) -> Command {
    // Secret params get no flag: values never travel in argv (see `--value-stdin`).
    // Global flags (`yes`, `expect-signer`, `expect-state`) are lifted from the
    // root parser in `main()` so subcommands do not shadow `-y` or `Global options`.
    let cmd = spec
        .params
        .iter()
        .filter(|p| {
            p.kind != ParamKind::Secret
                && !matches!(p.name, "yes" | "expect-signer" | "expect-state")
        })
        .fold(cmd, |cmd, p| {
            let mut arg = Arg::new(p.name).help(p.about).required(p.required);
            if p.positional {
                if spec.name == crate::commands::completion::SPEC.name && p.name == "shell" {
                    arg = arg.value_parser(PossibleValuesParser::new(
                        crate::commands::completion::SUPPORTED_SHELLS,
                    ));
                } else if spec.name.starts_with("import.") && p.name == "source" {
                    arg = arg.value_hint(ValueHint::DirPath);
                }
            } else {
                arg = arg.long(p.name);
                if p.kind != ParamKind::Bool {
                    arg = arg.value_name(value_name_for(p.name));
                    if let Some(hint) = value_hint_for(p.name) {
                        arg = arg.value_hint(hint);
                    }
                }
                for alias in flag_aliases(spec.name, p.name) {
                    arg = arg.alias(alias);
                }
            }
            cmd.arg(match p.kind {
                ParamKind::String => arg,
                ParamKind::Bool => arg.action(ArgAction::SetTrue),
                ParamKind::Int => arg.value_parser(clap::value_parser!(i64)),
                ParamKind::List
                    if spec.name == crate::commands::secret::EXEC.name && p.positional =>
                {
                    arg.action(ArgAction::Append).num_args(1..).last(true)
                }
                ParamKind::List if p.positional => arg
                    .action(ArgAction::Append)
                    .num_args(1..)
                    .trailing_var_arg(true),
                ParamKind::List => arg.action(ArgAction::Append),
                ParamKind::Secret => unreachable!("filtered above"),
            })
        });
    let examples = cli_help::command_examples(spec.name);
    if examples.is_empty() {
        cmd
    } else {
        cmd.after_help(examples)
    }
}

fn value_name_for(param: &str) -> &'static str {
    match param {
        "project" | "source" => "DIR",
        "from-file" | "recovery-key-file" | "output" => "FILE",
        "url" | "endpoint" | "redirect-uri" | "remote" | "base-url" => "URL",
        "command" => "COMMAND",
        "env" => "KEY=VALUE",
        "header" => "HEADER",
        "ttl" | "since" | "expires" => "DURATION",
        "interval" => "MINUTES",
        "port" => "PORT",
        "timeout" | "fetch-timeout" | "wait" => "SECONDS",
        "max-response-bytes" | "max-file-bytes" => "BYTES",
        "method" => "METHOD",
        "args" => "ARG",
        "agent" | "adapter" => "AGENT",
        "role" => "ROLE",
        "profile" => "PROFILE",
        "member" => "MEMBER",
        "host" => "HOST",
        "name" | "machine" | "source-name" => "NAME",
        "id" => "ID",
        "path" => "PATH",
        "group" => "GROUP",
        "reader" => "READER",
        "allow" => "AGENT[@PROJECT]",
        "allow-origin" => "ORIGIN",
        "entry" => "ENTRY",
        "reason" => "REASON",
        "description" => "TEXT",
        "message" => "MESSAGE",
        "content" | "contents" => "TEXT",
        "toml" => "TOML",
        "append" => "TEXT",
        "stdin" => "REF",
        "key" => "REF",
        "kind" => "KIND",
        "default-model" => "MODEL",
        "ref" => "REF",
        "include" => "SKILL",
        "scope" => "SCOPE",
        "approval" => "POLICY",
        "label" => "LABEL",
        "enabled" => "BOOL",
        "backend" => "BACKEND",
        "version" => "VERSION",
        "workspace" => "WORKSPACE",
        "http" => "ADDR",
        "recovery-key" => "KEY",
        "body" => "BODY",
        _ => "VALUE",
    }
}

fn value_hint_for(param: &str) -> Option<ValueHint> {
    match param {
        "project" | "source" => Some(ValueHint::DirPath),
        "from-file" | "recovery-key-file" | "output" => Some(ValueHint::FilePath),
        "url" | "endpoint" | "redirect-uri" | "remote" | "base-url" => Some(ValueHint::Url),
        _ => None,
    }
}

fn flag_aliases(command: &str, param: &str) -> &'static [&'static str] {
    match (command, param) {
        ("skill.import", "adapter") => &["agent"],
        ("skill.file.set", "content") => &["contents"],
        ("proposal.create", "contents") => &["content"],
        ("ui", "no-open") => &["no-browser"],
        ("cloud.login" | "connection.add", "no-browser") => &["no-open"],
        _ => &[],
    }
}

fn root_group_aliases(name: &str) -> &'static [&'static str] {
    match name {
        "agents" => &["agent"],
        "provider" => &["providers"],
        "machine" => &["machines"],
        "secret" => &["secrets"],
        "connection" => &["connections"],
        "remote-agent" => &["remote-agents"],
        "skill" => &["skills"],
        "member" => &["members"],
        "group" => &["groups"],
        "profile" => &["profiles"],
        "mcp-server" => &["mcp-servers"],
        "proposal" => &["proposals"],
        "completion" => &["completions", "generate-shell-completion"],
        _ => &[],
    }
}

fn subcommand_verb_aliases(parent_path: &[String], name: &str) -> &'static [&'static str] {
    if parent_path.len() == 1 && parent_path[0] == "cloud" && name == "proposals" {
        return &["proposal"];
    }
    if parent_path.len() == 1 && parent_path[0] == "trust" && name == "show" {
        return &["view", "get", "inspect", "status"];
    }
    match name {
        "list" => &["ls"],
        "rm" => &["remove", "delete", "del"],
        "create" => &["add", "new"],
        "add" => &["new", "create"],
        "revoke" => &["rm", "remove", "delete"],
        "show" => &["view", "get", "inspect"],
        "get" => &["show", "view"],
        "status" => &["show"],
        "update" => &["upgrade"],
        "accept" => &["approve"],
        "deny" => &["reject"],
        _ => &[],
    }
}

/// Attach collision-free aliases to every group and subcommand recursively.
fn apply_aliases(mut cmd: Command, path: &[String]) -> Command {
    let is_root = path.is_empty();
    let sub_names: Vec<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_owned())
        .collect();
    let mut reserved: HashSet<String> = sub_names.iter().cloned().collect();
    reserved.insert("help".to_owned());

    for name in sub_names {
        let candidates = if is_root {
            root_group_aliases(&name)
        } else {
            subcommand_verb_aliases(path, &name)
        };
        let mut chosen: Vec<&'static str> = Vec::new();
        for &alias in candidates {
            if reserved.insert(alias.to_owned()) {
                chosen.push(alias);
            }
        }
        let mut child_path = path.to_vec();
        child_path.push(name.clone());
        cmd = cmd.mut_subcommand(&name, |mut sub| {
            for alias in chosen {
                sub = sub.alias(alias);
            }
            apply_aliases(sub, &child_path)
        });
    }
    cmd
}

/// Walk to the innermost subcommand; returns its dotted name and matches.
fn leaf(matches: &ArgMatches) -> (String, &ArgMatches) {
    let mut names = Vec::new();
    let mut current = matches;
    while let Some((name, sub)) = current.subcommand() {
        names.push(name);
        current = sub;
    }
    (names.join("."), current)
}

fn globals(m: &ArgMatches) -> Globals {
    Globals {
        config: m.get_one::<String>("config").map(PathBuf::from),
        format: m.get_one::<String>("format").map(|f| parse_format(f)),
        yes: m.get_flag("yes"),
        dry_run: m.get_flag("dry-run"),
        quiet: m.get_flag("quiet"),
        verbose: m.get_flag("verbose"),
        audit_actor: None,
        web_approval: false,
    }
}

fn params(spec: &CommandSpec, m: &ArgMatches) -> Params {
    let mut params = Params::default();
    for p in spec.params {
        let value = match p.kind {
            ParamKind::String => m.get_one::<String>(p.name).map(|s| Value::from(s.as_str())),
            ParamKind::Secret => None,
            ParamKind::Bool if matches!(p.name, "yes") => None,
            ParamKind::Bool => Some(Value::Bool(m.get_flag(p.name))),
            ParamKind::Int => m.get_one::<i64>(p.name).map(|i| Value::from(*i)),
            ParamKind::List => m
                .get_many::<String>(p.name)
                .map(|vs| vs.map(|s| Value::from(s.as_str())).collect()),
        };
        if let Some(value) = value {
            params.set(p.name, value);
        }
    }
    params
}

fn parse_format(s: &str) -> Format {
    if s == "json" {
        Format::Json
    } else {
        Format::Text
    }
}

/// Help/version print normally (exit 0). Any other parse failure is a usage
/// error (exit 2), wrapped in the JSON envelope when JSON output was asked for.
fn clap_failure(err: &clap::Error, args: &[OsString]) -> i32 {
    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        let _ = err.print();
        return 0;
    }
    let secret_exec = args
        .windows(2)
        .take_while(|pair| pair[0] != "--")
        .any(|pair| pair[0] == "secret" && pair[1] == "exec");
    if secret_exec || requested_format(args) == Format::Text {
        let (path, mut parser) = resolve_partial(args);
        let resolved = resolve_subcommand(&mut parser, &path);
        let rendered = err.render().to_string();
        let extras = cli_suggest::extra_tips(err, args, resolved, &path, &rendered);
        if extras.is_empty() {
            let _ = err.print();
        } else {
            use std::io::IsTerminal;
            let use_color =
                std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
            let text = if use_color {
                err.render().ansi().to_string()
            } else {
                rendered
            };
            let tips_block = extras
                .iter()
                .map(|t| format!("  {t}"))
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(pos) = text.find("Usage:").and_then(|u| text[..u].rfind("\n\n")) {
                let sep = if text[..pos].contains("tip:") {
                    "\n"
                } else {
                    "\n\n"
                };
                eprint!("{}{sep}{tips_block}{}", &text[..pos], &text[pos..]);
            } else {
                eprint!("{text}");
                eprintln!("{tips_block}");
            }
        }
        return 2;
    }
    let rendered = err.render().to_string();
    let (command, message, suggestion) = clap_recovery(err, args, &rendered);
    let usage = MusterError::Usage(message);
    let diagnostic = usage.to_diagnostic().with_suggestion(suggestion);
    let envelope = Envelope::new(&command, false, Value::Null, vec![diagnostic]);
    output::render(&envelope, Format::Json, false);
    usage.exit_code()
}

fn resolve_partial(args: &[OsString]) -> (String, Command) {
    let mut parser = command().ignore_errors(true);
    let path = parser
        .try_get_matches_from_mut(args)
        .map(|matches| leaf(&matches).0)
        .unwrap_or_default();
    (path, parser)
}

fn resolve_subcommand<'a>(parser: &'a mut Command, path: &str) -> &'a mut Command {
    path.split('.')
        .filter(|name| !name.is_empty())
        .fold(parser, |cmd, name| {
            cmd.find_subcommand_mut(name)
                .expect("clap resolved the subcommand")
        })
}

fn extract_error_message(rendered: &str) -> String {
    let mut parts = Vec::new();
    for line in rendered.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !parts.is_empty() {
                break;
            }
            continue;
        }
        if parts.is_empty() {
            parts.push(
                trimmed
                    .strip_prefix("error: ")
                    .unwrap_or(trimmed)
                    .to_owned(),
            );
        } else {
            parts.push(trimmed.to_owned());
        }
    }
    if parts.is_empty() {
        "invalid usage".to_owned()
    } else {
        parts.join(" ")
    }
}

fn clap_recovery(err: &clap::Error, args: &[OsString], rendered: &str) -> (String, String, String) {
    let (path, mut parser) = resolve_partial(args);
    let resolved = resolve_subcommand(&mut parser, &path);

    let message = if err.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        if path.is_empty() {
            format!("'{ROOT}' requires a subcommand but one was not provided")
        } else {
            format!(
                "'{ROOT} {}' requires a subcommand but one was not provided",
                path.replace('.', " ")
            )
        }
    } else {
        extract_error_message(rendered)
    };

    let mut hints = rendered
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("tip:"))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    hints.extend(cli_suggest::extra_tips(
        err, args, resolved, &path, rendered,
    ));

    if err.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        let subs: Vec<&str> = resolved
            .get_subcommands()
            .filter(|s| !s.is_hide_set() && s.get_name() != "help")
            .map(Command::get_name)
            .collect();
        if !subs.is_empty() {
            hints.push(format!("Subcommands: {}", subs.join(", ")));
        }
    }

    let usage = rendered
        .lines()
        .find(|line| line.starts_with("Usage:"))
        .map_or_else(|| resolved.render_usage().to_string(), str::to_owned);
    hints.push(usage);

    // Clap can print only [OPTIONS] for an unexpected positional argument.
    if err.kind() == ErrorKind::UnknownArgument
        && matches!(err.get(ContextKind::InvalidArg), Some(ContextValue::String(arg)) if !arg.starts_with('-'))
    {
        let flags: Vec<_> = resolved
            .get_arguments()
            .filter(|arg| !arg.is_global_set())
            .filter_map(Arg::get_long)
            .filter(|flag| *flag != "help" && *flag != "version")
            .map(|flag| format!("--{flag}"))
            .collect();
        if !flags.is_empty() {
            hints.push(format!("Options: {}", flags.join(", ")));
        }
    }

    if path.is_empty() {
        hints.push(format!("{ROOT} --help"));
        (ROOT.into(), message, hints.join("\n"))
    } else {
        hints.push(format!("{ROOT} {} --help", path.replace('.', " ")));
        (path, message, hints.join("\n"))
    }
}

/// Best-effort `--format` lookup when clap could not parse the arguments.
fn requested_format(args: &[OsString]) -> Format {
    let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    let flag = args
        .iter()
        .take_while(|a| *a != "--")
        .enumerate()
        .find_map(|(i, a)| {
            if a == "--format" {
                args.get(i + 1).map(|v| v.to_string())
            } else {
                a.strip_prefix("--format=").map(str::to_string)
            }
        });
    let value = flag
        .filter(|v| matches!(v.as_str(), "text" | "json"))
        .or_else(|| std::env::var("MUSTER_FORMAT").ok());
    value.map_or(Format::Text, |v| parse_format(&v))
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeat_with_yes_keeps_the_arguments() {
        let args = |a: &[&str]| a.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert_eq!(
            super::repeat_with_yes(&args(&["muster", "secret", "rm", "db/password"])).as_deref(),
            Some("muster secret rm db/password --yes")
        );
        assert_eq!(
            super::repeat_with_yes(&args(&[
                "/usr/bin/muster",
                "doctor",
                "--fix",
                "--yes",
                "a b"
            ]))
            .as_deref(),
            Some("muster doctor --fix 'a b' --yes")
        );
        assert_eq!(
            super::repeat_with_yes(&args(&["muster", "sync", "--remote", "https://t:x@h/r"])),
            None
        );
        assert_eq!(
            super::repeat_with_yes(&args(&["muster", "mcp-server", "rm", "--", "sample"]))
                .as_deref(),
            Some("muster mcp-server rm --yes -- sample")
        );
        for leaky in [
            &[
                "muster",
                "mcp-server",
                "add",
                "x",
                "--header",
                "Authorization: Bearer t",
            ][..],
            &["muster", "mcp-server", "add", "x", "--env", "API_KEY=t"],
            &["muster", "mcp-server", "add", "x", "--env=TOKEN=t"],
            &["muster", "mcp-server", "add", "x", "-H", "x"],
            &["muster", "mcp-server", "add", "x", "--args", "API_TOKEN=t"],
            &["muster", "mcp-server", "add", "x", "--args", "SESSION=t"],
        ] {
            assert_eq!(super::repeat_with_yes(&args(leaky)), None, "{leaky:?}");
        }
        assert!(
            super::repeat_with_yes(&args(&["muster", "secret", "rm", "native://db/password"]))
                .is_some()
        );
    }
}
