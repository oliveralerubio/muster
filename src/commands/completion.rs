//! `muster completion`: generate shell completion scripts for every major shell.

use std::collections::HashSet;
use std::fmt::Write as _;

use clap::{Arg, ArgAction, Command, ValueHint};
use clap_complete::{generate, Shell as ClapShell};
use serde_json::{json, Value};

use crate::commands::text;
use crate::context::Context;
use crate::errors::MusterError;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

/// Canonical shell names accepted by `muster completion <shell>`.
pub const SUPPORTED_SHELLS: &[&str] = &["bash", "zsh", "fish", "powershell", "elvish", "nushell"];

pub const SPEC: CommandSpec = CommandSpec {
    name: "completion",
    about: "Generate shell completion scripts (bash, zsh, fish, powershell, elvish, nushell)",
    params: &[ParamSpec {
        name: "shell",
        about: "Target shell (bash, zsh, fish, powershell, elvish, nushell)",
        kind: ParamKind::String,
        required: true,
        positional: true,
    }],
    mutating: false,
    handler: run,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Elvish,
    Nushell,
}

impl TargetShell {
    fn parse(raw: &str) -> Result<Self, MusterError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "powershell" | "pwsh" => Ok(Self::PowerShell),
            "elvish" => Ok(Self::Elvish),
            "nushell" | "nu" => Ok(Self::Nushell),
            other => Err(MusterError::Usage(format!(
                "unsupported shell '{other}'; expected one of: {}",
                SUPPORTED_SHELLS.join(", ")
            ))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShell => "powershell",
            Self::Elvish => "elvish",
            Self::Nushell => "nushell",
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Self::Bash => r#"eval "$(muster completion bash)""#,
            Self::Zsh => r#"muster completion zsh > "${fpath[1]}/_muster""#,
            Self::Fish => "muster completion fish | source",
            Self::PowerShell => "muster completion powershell | Out-String | Invoke-Expression",
            Self::Elvish => "eval (muster completion elvish | slurp)",
            Self::Nushell => "muster completion nushell | save -f ~/.cache/muster/completions.nu",
        }
    }
}

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let raw_shell = params
        .get_string("shell")
        .ok_or_else(|| MusterError::Usage("shell is required".into()))?;
    let target = TargetShell::parse(raw_shell)?;
    let mut cmd = crate::cli::command();
    let script = match target {
        TargetShell::Bash => clap_script(ClapShell::Bash, &mut cmd),
        TargetShell::Zsh => clap_script(ClapShell::Zsh, &mut cmd),
        TargetShell::Fish => clap_script(ClapShell::Fish, &mut cmd),
        TargetShell::PowerShell => clap_script(ClapShell::PowerShell, &mut cmd),
        TargetShell::Elvish => clap_script(ClapShell::Elvish, &mut cmd),
        TargetShell::Nushell => {
            cmd.build();
            generate_nushell(&cmd)
        }
    };
    let trimmed = script.trim_end_matches('\n').to_owned();
    let data = json!({
        "shell": target.name(),
        "script": script,
        "install_hint": target.install_hint(),
    });
    Ok(text::human(ctx, data, |_| trimmed))
}

fn clap_script(shell: ClapShell, cmd: &mut Command) -> String {
    let mut buf = Vec::new();
    generate(shell, cmd, "muster", &mut buf);
    String::from_utf8(buf).expect("clap_complete generates valid UTF-8")
}

/// Generate a self-contained Nushell completion module for `cmd` and all of its
/// nested subcommands.
fn generate_nushell(cmd: &Command) -> String {
    let mut helpers = String::new();
    let mut externs = String::new();
    let mut emitted_helpers = HashSet::new();
    append_nu_command(cmd, &[], &mut emitted_helpers, &mut helpers, &mut externs);
    let mut out = String::from("module completions {\n\n");
    out.push_str(&helpers);
    out.push_str(&externs);
    out.push_str("}\n\nexport use completions *\n");
    out
}

fn append_nu_command(
    cmd: &Command,
    parents: &[&str],
    emitted_helpers: &mut HashSet<String>,
    helpers: &mut String,
    externs: &mut String,
) {
    let mut path = parents.to_vec();
    path.push(cmd.get_name());
    let full_name = path.join(" ");

    if let Some(about) = cmd.get_about() {
        let about = nu_single_line(&about.to_string());
        if !about.is_empty() {
            let _ = writeln!(externs, "  # {about}");
        }
    }
    let _ = writeln!(externs, "  export extern \"{full_name}\" [");

    for arg in cmd.get_arguments() {
        if arg.get_id() == "version" && path.len() > 1 {
            continue;
        }
        let completer = nu_completer_for(&full_name, arg, emitted_helpers, helpers);
        if arg.is_positional() {
            let name = arg.get_id().as_str();
            let variadic = matches!(
                arg.get_action(),
                ArgAction::Append | ArgAction::Count | ArgAction::Set
            ) && arg.get_num_args().is_some_and(|r| r.max_values() > 1);
            let prefix = if variadic { "..." } else { "" };
            let opt = if !arg.is_required_set() && !variadic {
                "?"
            } else {
                ""
            };
            let ty = nu_value_type(arg, completer.as_deref());
            let comment = nu_arg_comment(arg);
            let _ = writeln!(externs, "    {prefix}{name}{opt}: {ty}{comment}");
        } else {
            let sig = nu_flag_signature(arg, completer.as_deref());
            let comment = nu_arg_comment(arg);
            let _ = writeln!(externs, "    {sig}{comment}");
        }
    }
    let _ = writeln!(externs, "  ]\n");

    for sub in cmd.get_subcommands() {
        append_nu_command(sub, &path, emitted_helpers, helpers, externs);
    }
}

fn nu_completer_for(
    full_name: &str,
    arg: &Arg,
    emitted_helpers: &mut HashSet<String>,
    helpers: &mut String,
) -> Option<String> {
    let values = arg.get_possible_values();
    if values.is_empty() {
        return None;
    }
    let arg_id = arg.get_id().as_str().replace('_', "-");
    let fn_name = if arg.is_global_set() {
        format!("nu-complete muster {arg_id}")
    } else {
        format!("nu-complete {full_name} {arg_id}")
    };
    if emitted_helpers.insert(fn_name.clone()) {
        let _ = writeln!(helpers, "  def \"{fn_name}\" [] {{");
        let _ = writeln!(helpers, "    [");
        for v in &values {
            let escaped = v.get_name().replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(helpers, "      \"{escaped}\"");
        }
        let _ = writeln!(helpers, "    ]");
        let _ = writeln!(helpers, "  }}\n");
    }
    Some(fn_name)
}

fn nu_value_type(arg: &Arg, completer: Option<&str>) -> String {
    let base = match arg.get_value_hint() {
        ValueHint::AnyPath
        | ValueHint::FilePath
        | ValueHint::DirPath
        | ValueHint::ExecutablePath => "path",
        _ => "string",
    };
    match completer {
        Some(name) => format!("{base}@\"{name}\""),
        None => base.to_string(),
    }
}

fn nu_flag_signature(arg: &Arg, completer: Option<&str>) -> String {
    let mut name = String::new();
    if let Some(long) = arg.get_long() {
        let _ = write!(name, "--{long}");
        if let Some(short) = arg.get_short() {
            let _ = write!(name, "(-{short})");
        }
    } else if let Some(short) = arg.get_short() {
        let _ = write!(name, "-{short}");
    } else {
        name.push_str(arg.get_id().as_str());
    }
    if arg.get_action().takes_values() {
        let ty = nu_value_type(arg, completer);
        format!("{name}: {ty}")
    } else {
        name
    }
}

fn nu_arg_comment(arg: &Arg) -> String {
    arg.get_help()
        .map(|h| nu_single_line(&h.to_string()))
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |s| format!("  # {s}"))
}

fn nu_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
