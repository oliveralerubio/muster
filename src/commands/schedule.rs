//! `muster schedule enable|disable|status`: periodic `muster sync` through a
//! systemd user timer (Linux/WSL) or a launchd agent (macOS), with manual
//! instructions when neither is available.
//!
//! The scheduled run never passes `--yes`: new hooks and MCP servers still
//! need a person to approve them, so an unattended sync refuses (exit 2)
//! instead of installing them.
//!
//! With `--self-update` (off by default, set on this machine only) each run
//! first runs `muster self update` and then starts the sync as a new process,
//! so the sync uses the new binary. A failed update never stops the sync; its
//! outcome is recorded for `muster status` and `muster schedule status`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::machine;
use crate::output::{Diagnostic, Severity};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

const SERVICE: &str = "muster-sync.service";
const TIMER: &str = "muster-sync.timer";
const LAUNCHD_LABEL: &str = "dev.muster.sync";
const DEFAULT_INTERVAL_MINUTES: i64 = 60;

pub const ENABLE: CommandSpec = CommandSpec {
    name: "schedule.enable",
    about: "Run `muster sync` periodically (systemd user timer, launchd agent or manual)",
    params: &[
        ParamSpec {
            name: "interval",
            about: "Minutes between syncs (default 60)",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "pull",
            about: "Only pull from the remote during scheduled sync (no push)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "backend",
            about: "auto (default), systemd, launchd or manual",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "self-update",
            about: "Before each sync, run `muster self update` on this machine (off by default)",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: enable,
};

pub const DISABLE: CommandSpec = CommandSpec {
    name: "schedule.disable",
    about: "Stop periodic sync and remove Muster's scheduler units",
    params: &[],
    mutating: true,
    handler: disable,
};

pub const STATUS: CommandSpec = CommandSpec {
    name: "schedule.status",
    about: "Show whether periodic sync is scheduled and by which backend",
    params: &[],
    mutating: false,
    handler: status,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Systemd,
    Launchd,
    Manual,
}

impl Backend {
    fn as_str(self) -> &'static str {
        match self {
            Backend::Systemd => "systemd",
            Backend::Launchd => "launchd",
            Backend::Manual => "manual",
        }
    }

    fn parse(raw: Option<&str>) -> Result<Self, MusterError> {
        match raw.unwrap_or("auto") {
            "auto" if cfg!(target_os = "macos") => Ok(Backend::Launchd),
            "auto" if machine::find_executable("systemctl").is_some() => Ok(Backend::Systemd),
            "auto" | "manual" => Ok(Backend::Manual),
            "systemd" => Ok(Backend::Systemd),
            "launchd" => Ok(Backend::Launchd),
            other => Err(MusterError::Usage(format!(
                "invalid backend '{other}': expected auto, systemd, launchd or manual"
            ))),
        }
    }
}

/// Where each backend keeps Muster's unit files.
struct Units {
    systemd_dir: PathBuf,
    plist: PathBuf,
}

impl Units {
    fn locate() -> Result<Self, MusterError> {
        let home = crate::platform::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| MusterError::Operational("HOME is not set".into()))?;
        let config = crate::platform::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(Self {
            systemd_dir: config.join("systemd/user"),
            plist: home.join(format!("Library/LaunchAgents/{LAUNCHD_LABEL}.plist")),
        })
    }

    fn systemd_files(&self) -> [PathBuf; 2] {
        [self.systemd_dir.join(SERVICE), self.systemd_dir.join(TIMER)]
    }

    /// Unit files that exist now, with their backend.
    fn installed(&self) -> Vec<(Backend, PathBuf)> {
        let systemd = self
            .systemd_files()
            .into_iter()
            .map(|p| (Backend::Systemd, p));
        let launchd = std::iter::once((Backend::Launchd, self.plist.clone()));
        systemd
            .chain(launchd)
            .filter(|(_, p)| crate::platform::is_file(&p))
            .collect()
    }
}

fn current_exe() -> Result<PathBuf, MusterError> {
    crate::platform::env::current_exe()
        .map_err(|e| MusterError::Operational(format!("cannot locate the muster binary: {e}")))
}

/// The optional first step of a scheduled run: this binary, `self update`.
fn self_update_command() -> Result<Vec<String>, MusterError> {
    Ok(vec![
        current_exe()?.display().to_string(),
        "self".into(),
        "update".into(),
        "--quiet".into(),
    ])
}

/// Whether an installed unit runs `muster self update` before the sync.
fn runs_self_update(text: &str) -> bool {
    text.contains("\"self\" \"update\"") || text.contains(" self update --quiet;")
}

/// The scheduled command line: this binary, this config repo, `sync`.
fn sync_command(ctx: &Context, params: &Params) -> Result<Vec<String>, MusterError> {
    let exe = current_exe()?;
    let config = crate::platform::absolute(&ctx.config_dir)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", ctx.config_dir.display())))?;
    let mut command = vec![
        exe.display().to_string(),
        "--config".into(),
        config.display().to_string(),
        "sync".into(),
    ];
    if params.get_bool("pull") {
        command.push("--pull".into());
    }
    command.push("--quiet".into());
    Ok(command)
}

fn enable(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let minutes = params
        .get_int("interval")
        .unwrap_or(DEFAULT_INTERVAL_MINUTES);
    if minutes < 1 {
        return Err(MusterError::Usage(
            "interval must be at least 1 minute".into(),
        ));
    }
    let backend = Backend::parse(params.get_string("backend"))?;
    let command = sync_command(ctx, params)?;
    let update = if params.get_bool("self-update") {
        Some(self_update_command()?)
    } else {
        None
    };
    let steps: Vec<&Vec<String>> = update.iter().chain(std::iter::once(&command)).collect();
    let units = Units::locate()?;

    // A dry run only previews the units; installing them needs `--yes`.
    if !ctx.dry_run {
        let what = if update.is_some() {
            "`muster self update` and `muster sync`"
        } else {
            "`muster sync`"
        };
        ctx.confirm(&format!("Schedule {what} every {minutes} minute(s)?"))?;
    }

    let files: Vec<(PathBuf, String)> = match backend {
        Backend::Manual => {
            ctx.diag(
                Diagnostic::new(
                    Severity::Warning,
                    "scheduler_manual",
                    "neither systemd nor launchd is available: run `muster sync` periodically yourself",
                )
                .with_suggestion(format!(
                    "e.g. a cron entry: `0 * * * * {}`",
                    scheduled_shell_line(update.as_deref(), &command)
                )),
            );
            return Ok(json!({
                "backend": backend.as_str(),
                "enabled": false,
                "interval_minutes": minutes,
                "command": command,
                "self_update": update.is_some(),
                "steps": steps,
            }));
        }
        Backend::Systemd => {
            let [service, timer] = units.systemd_files();
            vec![
                (
                    service,
                    with_state_env(
                        Backend::Systemd,
                        systemd_service(update.as_deref(), &command),
                    )?,
                ),
                (timer, systemd_timer(minutes)),
            ]
        }
        Backend::Launchd => vec![(
            units.plist.clone(),
            with_state_env(
                Backend::Launchd,
                launchd_plist(update.as_deref(), &command, minutes, &ctx.state_dir),
            )?,
        )],
    };
    let paths: Vec<&PathBuf> = files.iter().map(|(p, _)| p).collect();
    let result = |enabled: bool| {
        json!({
            "backend": backend.as_str(),
            "enabled": enabled,
            "interval_minutes": minutes,
            "command": command,
            "self_update": update.is_some(),
            "steps": steps,
            "files": paths,
        })
    };
    if ctx.dry_run {
        let mut preview = result(false);
        preview["units"] = files
            .iter()
            .map(|(path, contents)| json!({ "path": path, "contents": contents }))
            .collect();
        return Ok(preview);
    }

    for (path, text) in &files {
        write_file(path, text)?;
    }
    let active = match backend {
        Backend::Systemd => activate(
            ctx,
            "systemctl",
            &[
                &["--user", "daemon-reload"],
                &["--user", "enable", "--now", TIMER],
            ],
        ),
        Backend::Launchd => {
            let plist = units.plist.display().to_string();
            // `load` keeps an already loaded job as it was: unload the label
            // first (also when its old plist is gone) so the rewritten plist,
            // for example without self-update, applies. Not loaded is fine.
            if let Some(exe) = machine::find_executable("launchctl") {
                let _ = Command::new(exe)
                    .args(["unload", &plist])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            activate(ctx, "launchctl", &[&["load", "-w", &plist]])
        }
        Backend::Manual => unreachable!("handled above"),
    };
    let mut done = result(true);
    // The unit files are in place either way; `active` says whether the
    // scheduler accepted them (no user systemd session in a container, say).
    done["active"] = json!(active);
    Ok(done)
}

fn disable(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let removed = remove_units(ctx)?;
    Ok(json!({ "enabled": false, "removed": removed, "dry_run": ctx.dry_run }))
}

/// Whether any periodic sync scheduler unit is currently installed.
pub(crate) fn is_enabled() -> bool {
    Units::locate().is_ok_and(|units| !units.installed().is_empty())
}

fn status(ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    let installed = Units::locate()?.installed();
    let backend = installed.first().map(|(b, _)| b.as_str());
    let files: Vec<&PathBuf> = installed.iter().map(|(_, p)| p).collect();
    let pull = installed.iter().any(|(_, path)| {
        crate::platform::fs::read_to_string(path)
            .map(|s| s.contains("--pull"))
            .unwrap_or(false)
    });
    let self_update = installed.iter().any(|(_, path)| {
        crate::platform::fs::read_to_string(path)
            .map(|s| runs_self_update(&s))
            .unwrap_or(false)
    });
    let interval_minutes = installed.iter().find_map(|(b, path)| {
        let text = crate::platform::fs::read_to_string(path).ok()?;
        installed_interval(*b, path, &text)
    });
    let result = json!({
        "enabled": !installed.is_empty(),
        "backend": backend,
        "files": files,
        "pull": pull,
        "self_update": self_update,
        "last_self_update": crate::commands::self_update::last(&ctx.state_dir),
        "interval_minutes": interval_minutes,
    });
    Ok(super::text::human(
        ctx,
        result,
        super::text::schedule_status,
    ))
}

/// The interval an installed unit file runs at, in minutes.
fn installed_interval(backend: Backend, path: &Path, text: &str) -> Option<i64> {
    match backend {
        Backend::Systemd => {
            if path.file_name()? != TIMER {
                return None;
            }
            if text.contains("OnCalendar=hourly") {
                return Some(DEFAULT_INTERVAL_MINUTES);
            }
            let value = text
                .lines()
                .find_map(|l| l.strip_prefix("OnUnitActiveSec="))?;
            value.trim().strip_suffix("min")?.parse().ok()
        }
        Backend::Launchd => {
            let (_, rest) = text.split_once("<key>StartInterval</key>")?;
            let rest = rest.split_once("<integer>")?.1;
            let seconds: i64 = rest.split_once("</integer>")?.0.trim().parse().ok()?;
            Some(seconds / 60)
        }
        Backend::Manual => None,
    }
}

/// Stop and delete every Muster scheduler unit (all backends). Honours
/// `--dry-run`. Shared with `muster uninstall`.
pub fn remove_units(ctx: &mut Context) -> Result<Vec<PathBuf>, MusterError> {
    let units = Units::locate()?;
    let installed = units.installed();
    if ctx.dry_run {
        return Ok(installed.into_iter().map(|(_, p)| p).collect());
    }
    if installed.iter().any(|(b, _)| *b == Backend::Systemd) {
        activate(ctx, "systemctl", &[&["--user", "disable", "--now", TIMER]]);
    }
    if installed.iter().any(|(b, _)| *b == Backend::Launchd) {
        let plist = units.plist.display().to_string();
        activate(ctx, "launchctl", &[&["unload", "-w", &plist]]);
    }
    let mut removed = Vec::new();
    for (_, path) in installed {
        crate::platform::fs::remove_file(&path)
            .map_err(|e| MusterError::Operational(format!("{}: {e}", path.display())))?;
        removed.push(path);
    }
    if removed.iter().any(|p| p.starts_with(&units.systemd_dir)) {
        activate(ctx, "systemctl", &[&["--user", "daemon-reload"]]);
    }
    Ok(removed)
}

/// Run the backend's control tool if present. Failures are warnings: the
/// unit files are in place and the user can load them by hand.
/// Run the scheduler commands; false (with a diagnostic) when one fails.
fn activate(ctx: &mut Context, tool: &str, calls: &[&[&str]]) -> bool {
    let Some(exe) = machine::find_executable(tool) else {
        let commands: Vec<String> = calls
            .iter()
            .map(|c| format!("{tool} {}", c.join(" ")))
            .collect();
        ctx.diag(Diagnostic::new(
            Severity::Info,
            "scheduler_not_loaded",
            format!("`{tool}` is not on PATH; run: {}", commands.join(" && ")),
        ));
        return false;
    };
    for args in calls {
        let output = Command::new(&exe).args(*args).stdin(Stdio::null()).output();
        let failure = match output {
            Ok(o) if o.status.success() => continue,
            Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Err(e) => e.to_string(),
        };
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "scheduler_activation_failed",
            format!("`{tool} {}` failed: {failure}", args.join(" ")),
        ));
        return false;
    }
    true
}

fn write_file(path: &Path, text: &str) -> Result<(), MusterError> {
    let io = |e: std::io::Error| MusterError::Operational(format!("{}: {e}", path.display()));
    crate::platform::fs::create_dir_all(path.parent().expect("unit path has a parent"))
        .map_err(io)?;
    crate::platform::fs::write(path, text).map_err(io)
}

/// Scheduled runs must use the state directory this shell uses, or their
/// results (`sync-status.json`, `self-update-status.json`) land where
/// `muster status` never looks. A scheduler does not inherit
/// `XDG_STATE_HOME`, so a set value is written into the unit.
fn with_state_env(backend: Backend, unit: String) -> Result<String, MusterError> {
    let Some(state) = crate::platform::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty())
    else {
        return Ok(unit);
    };
    let state = crate::platform::absolute(&state)
        .map_err(|e| MusterError::Operational(format!("XDG_STATE_HOME: {e}")))?
        .display()
        .to_string();
    if state.chars().any(char::is_control) {
        return Err(MusterError::Usage(
            "XDG_STATE_HOME contains a control character; a scheduler unit cannot carry it".into(),
        ));
    }
    Ok(match backend {
        Backend::Systemd => {
            let escaped = format!("XDG_STATE_HOME={state}")
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%");
            unit.replacen(
                "Type=oneshot\n",
                &format!("Type=oneshot\nEnvironment=\"{escaped}\"\n"),
                1,
            )
        }
        Backend::Launchd => unit.replacen(
            "</dict>\n</plist>",
            &format!(
                "\x20 <key>EnvironmentVariables</key>\n\
                 \x20 <dict>\n\
                 \x20   <key>XDG_STATE_HOME</key>\n\
                 \x20   <string>{}</string>\n\
                 \x20 </dict>\n\
                 </dict>\n</plist>",
                xml_escape(&state)
            ),
            1,
        ),
        Backend::Manual => unit,
    })
}

/// systemd `ExecStart`: every argument double-quoted, `%` doubled. A oneshot
/// service runs its `ExecStart` lines in order; the `-` prefix on the
/// self-update line lets the sync run even when the update fails.
fn systemd_service(update: Option<&[String]>, command: &[String]) -> String {
    let exec = |command: &[String]| -> String {
        command
            .iter()
            .map(|a| {
                let escaped = a
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('%', "%%");
                format!("\"{escaped}\"")
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let first = update
        .map(|update| format!("ExecStart=-{}\n", exec(update)))
        .unwrap_or_default();
    format!(
        "# Managed by Muster (`muster schedule`). Removed by `muster schedule disable`.\n\
         [Unit]\n\
         Description=Muster periodic sync\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         {first}\
         ExecStart={}\n",
        exec(command)
    )
}

fn systemd_timer(minutes: i64) -> String {
    let cadence = if minutes == DEFAULT_INTERVAL_MINUTES {
        "OnCalendar=hourly".to_owned()
    } else {
        format!("OnBootSec=5min\nOnUnitActiveSec={minutes}min")
    };
    format!(
        "# Managed by Muster (`muster schedule`). Removed by `muster schedule disable`.\n\
         [Unit]\n\
         Description=Run Muster sync every {minutes} minutes\n\
         \n\
         [Timer]\n\
         {cadence}\n\
         Persistent=true\n\
         RandomizedDelaySec=300\n\
         Unit={SERVICE}\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

/// With `update`, launchd runs `/bin/sh -c "<update>; exec <sync>"`: the
/// sync starts after the update whatever its outcome.
fn launchd_plist(
    update: Option<&[String]>,
    command: &[String],
    minutes: i64,
    state_dir: &Path,
) -> String {
    let program: Vec<String> = match update {
        Some(_) => vec![
            "/bin/sh".into(),
            "-c".into(),
            scheduled_shell_line(update, command),
        ],
        None => command.to_vec(),
    };
    let args: String = program
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml_escape(a)))
        .collect();
    let log = xml_escape(&state_dir.join("schedule.log").display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <!-- Managed by Muster (`muster schedule`). Removed by `muster schedule disable`. -->\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20 <key>Label</key>\n\
         \x20 <string>{LAUNCHD_LABEL}</string>\n\
         \x20 <key>ProgramArguments</key>\n\
         \x20 <array>\n\
         {args}\
         \x20 </array>\n\
         \x20 <key>StartInterval</key>\n\
         \x20 <integer>{}</integer>\n\
         \x20 <key>RunAtLoad</key>\n\
         \x20 <false/>\n\
         \x20 <key>StandardOutPath</key>\n\
         \x20 <string>{log}</string>\n\
         \x20 <key>StandardErrorPath</key>\n\
         \x20 <string>{log}</string>\n\
         </dict>\n\
         </plist>\n",
        minutes * 60
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// One shell line for a scheduled run: the optional update, then the sync.
fn scheduled_shell_line(update: Option<&[String]>, command: &[String]) -> String {
    match update {
        Some(update) => format!("{}; exec {}", shell_line(update), shell_line(command)),
        None => shell_line(command),
    }
}

/// POSIX-shell rendering of `command` for the manual instructions.
fn shell_line(command: &[String]) -> String {
    command
        .iter()
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./=:@".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_timer_is_persistent_hourly_with_jitter() {
        let timer = systemd_timer(DEFAULT_INTERVAL_MINUTES);
        assert!(timer.contains("OnCalendar=hourly\n"));
        assert!(timer.contains("Persistent=true\n"));
        assert!(timer.contains("RandomizedDelaySec=300\n"));
    }

    #[test]
    fn systemd_service_preserves_pull_flag() {
        let service = systemd_service(
            None,
            &[
                "muster".into(),
                "sync".into(),
                "--pull".into(),
                "--quiet".into(),
            ],
        );
        assert!(service.contains("ExecStart=\"muster\" \"sync\" \"--pull\" \"--quiet\""));
        assert!(systemd_timer(15).contains("Unit=muster-sync.service"));
    }

    #[test]
    fn launchd_runs_hourly_and_escapes_arguments() {
        let plist = launchd_plist(
            None,
            &["/bin/muster&test".into(), "sync".into(), "--pull".into()],
            60,
            Path::new("/tmp/state"),
        );
        assert!(plist.contains("<integer>3600</integer>"));
        assert!(plist.contains("/bin/muster&amp;test"));
        assert!(plist.contains("<string>--pull</string>"));
    }

    #[test]
    fn self_update_runs_first_and_cannot_stop_the_sync() {
        let update: Vec<String> = ["/bin/muster", "self", "update", "--quiet"]
            .map(String::from)
            .to_vec();
        let sync: Vec<String> = ["/bin/muster", "sync", "--quiet"]
            .map(String::from)
            .to_vec();
        let service = systemd_service(Some(&update), &sync);
        let lines: Vec<&str> = service
            .lines()
            .filter(|l| l.starts_with("ExecStart="))
            .collect();
        assert_eq!(
            lines,
            [
                "ExecStart=-\"/bin/muster\" \"self\" \"update\" \"--quiet\"",
                "ExecStart=\"/bin/muster\" \"sync\" \"--quiet\"",
            ]
        );
        assert!(runs_self_update(&service));
        assert!(!runs_self_update(&systemd_service(None, &sync)));
        let plist = launchd_plist(Some(&update), &sync, 60, Path::new("/tmp/state"));
        assert!(plist.contains(
            "<string>/bin/muster self update --quiet; exec /bin/muster sync --quiet</string>"
        ));
        assert!(runs_self_update(&plist));
        assert!(!runs_self_update(&launchd_plist(
            None,
            &sync,
            60,
            Path::new("/tmp")
        )));
    }
}
