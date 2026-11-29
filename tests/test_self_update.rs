//! `muster self update` and `muster schedule enable --self-update`.
//!
//! Every test runs a copy of the built binary from a temp directory, so no
//! test ever replaces `target/*/muster`. Releases are local fixtures: a
//! tarball named like a real asset holding a tiny `muster` script, plus its
//! `SHA256SUMS`, laid out like GitHub's download URLs.

mod support;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use support::MusterEnv;

fn target() -> String {
    if cfg!(target_os = "macos") {
        format!("{}-apple-darwin", std::env::consts::ARCH)
    } else {
        format!("{}-unknown-linux-gnu", std::env::consts::ARCH)
    }
}

/// A fixture release origin at `<home>/<name>` for `version`, whose `muster`
/// runs `script`. Returns the origin directory.
fn release(env: &MusterEnv, name: &str, version: &str, script: &str) -> PathBuf {
    let origin = env.path().join(name);
    let stage = origin.join("stage");
    let tagged = origin.join(format!("releases/download/v{version}"));
    let latest = origin.join("releases/latest/download");
    for dir in [&stage, &tagged, &latest] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let exe = stage.join("muster");
    std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let asset = format!("muster-v{version}-{}.tar.gz", target());
    let status = Command::new("tar")
        .arg("-czf")
        .arg(tagged.join(&asset))
        .arg("-C")
        .arg(&stage)
        .arg("muster")
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = std::fs::read(tagged.join(&asset)).unwrap();
    let sums = format!("{}  {asset}\n", sha256(&bytes));
    std::fs::write(tagged.join("SHA256SUMS"), &sums).unwrap();
    std::fs::write(latest.join("SHA256SUMS"), &sums).unwrap();
    std::fs::copy(tagged.join(&asset), latest.join(&asset)).unwrap();
    origin
}

fn sha256(bytes: &[u8]) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout).unwrap()[..64].to_owned()
}

fn url(origin: &Path) -> String {
    format!("file://{}", origin.display())
}

/// A copy of the built binary in `<home>/inst/muster`.
fn installed(env: &MusterEnv) -> PathBuf {
    let dir = env.path().join("inst");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("muster");
    std::fs::copy(env!("CARGO_BIN_EXE_muster"), &exe).unwrap();
    // A process another test thread forks while the copy is open for writing
    // briefly holds it, and exec then fails with "Text file busy".
    for _ in 0..100 {
        match Command::new(&exe).arg("--version").output() {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => break,
        }
    }
    exe
}

/// `exe <args>` with the isolation `MusterEnv::run` uses.
fn command(env: &MusterEnv, exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("HOME", env.path())
        .env("XDG_CONFIG_HOME", env.path().join(".config"))
        .env("XDG_STATE_HOME", env.path().join(".local/state"))
        .env("XDG_DATA_HOME", env.path().join(".local/share"))
        .env("XDG_CACHE_HOME", env.path().join(".cache"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                env.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .stdin(Stdio::null());
    for (k, _) in std::env::vars() {
        if k.starts_with("MUSTER_") {
            cmd.env_remove(&k);
        }
    }
    cmd
}

fn run(env: &MusterEnv, exe: &Path, origin: &str, args: &[&str]) -> (Output, Value) {
    let output = command(env, exe)
        .env("MUSTER_RELEASE_BASE_URL", origin)
        .args(["--format", "json"])
        .args(args)
        .output()
        .unwrap();
    let envelope = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON {e}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    (output, envelope)
}

fn digest(path: &Path) -> String {
    sha256(&std::fs::read(path).unwrap())
}

fn version_of(env: &MusterEnv, exe: &Path) -> String {
    let out = command(env, exe).arg("--version").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn message(envelope: &Value) -> String {
    envelope["diagnostics"].to_string()
}

fn self_update_status(env: &MusterEnv) -> Value {
    let path = env
        .path()
        .join(".local/state/muster/self-update-status.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn check_and_dry_run_report_without_changing_the_binary() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    let before = digest(&exe);

    let (out, envelope) = run(&env, &exe, &origin, &["self", "update", "--check"]);
    assert!(out.status.success(), "{envelope}");
    let result = &envelope["result"];
    assert_eq!(result["latest"], "9.9.9");
    assert_eq!(result["current"], env!("CARGO_PKG_VERSION"));
    assert_eq!(result["update_available"], true);
    assert_eq!(result["updated"], false);
    assert_eq!(
        result["asset"],
        format!("muster-v9.9.9-{}.tar.gz", target())
    );
    assert_eq!(digest(&exe), before);

    let (out, envelope) = run(&env, &exe, &origin, &["--dry-run", "self", "update"]);
    assert!(out.status.success(), "{envelope}");
    assert_eq!(envelope["result"]["dry_run"], true);
    assert_eq!(envelope["result"]["updated"], false);
    assert_eq!(digest(&exe), before);
    assert_eq!(std::fs::read_dir(exe.parent().unwrap()).unwrap().count(), 1);
    // Neither a check nor a dry run is a self-update worth recording.
    assert!(!env
        .path()
        .join(".local/state/muster/self-update-status.json")
        .exists());
}

#[test]
fn update_replaces_the_binary_and_records_the_result() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o750)).unwrap();

    let (out, envelope) = run(&env, &exe, &origin, &["self", "update"]);
    assert!(out.status.success(), "{envelope}");
    assert_eq!(envelope["result"]["updated"], true);
    assert_eq!(envelope["result"]["path"], exe.display().to_string());
    assert_eq!(version_of(&env, &exe), "muster 9.9.9");
    let mode = std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o750, "the file mode is preserved");
    assert_eq!(std::fs::read_dir(exe.parent().unwrap()).unwrap().count(), 1);
    let status = self_update_status(&env);
    assert_eq!(status["result"], "updated");
    assert_eq!(status["version"], "9.9.9");
    assert!(status["ts"].is_string());
}

#[test]
fn update_works_while_muster_mcp_runs_from_the_same_file() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    let mut mcp = command(&env, &exe)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(mcp.try_wait().unwrap().is_none(), "muster mcp is running");

    let (out, envelope) = run(&env, &exe, &origin, &["self", "update"]);
    let _ = mcp.kill();
    let _ = mcp.wait();
    assert!(out.status.success(), "{envelope}");
    assert!(!message(&envelope).contains("Text file busy"));
    assert_eq!(version_of(&env, &exe), "muster 9.9.9");
}

#[test]
fn checksum_mismatch_installs_nothing() {
    let env = MusterEnv::new();
    let origin = release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'");
    let asset = origin.join(format!(
        "releases/download/v9.9.9/muster-v9.9.9-{}.tar.gz",
        target()
    ));
    let mut bytes = std::fs::read(&asset).unwrap();
    bytes[20] ^= 0xff;
    std::fs::write(&asset, bytes).unwrap();
    let exe = installed(&env);
    let before = digest(&exe);

    let (out, envelope) = run(&env, &exe, &url(&origin), &["self", "update"]);
    assert_eq!(out.status.code(), Some(5), "{envelope}");
    assert!(
        message(&envelope).contains("checksum mismatch"),
        "{envelope}"
    );
    assert_eq!(digest(&exe), before);
    assert_eq!(std::fs::read_dir(exe.parent().unwrap()).unwrap().count(), 1);
    let status = self_update_status(&env);
    assert_eq!(status["result"], "error");
    assert!(status["error"]
        .as_str()
        .unwrap()
        .contains("checksum mismatch"));
}

#[test]
fn a_binary_that_cannot_start_is_never_installed() {
    let env = MusterEnv::new();
    let exe = installed(&env);
    let before = digest(&exe);
    for (name, script) in [
        ("exits", "exit 1"),
        ("wrong", "echo 'muster 1.0.0'"),
        ("lies", "echo 'muster 9.9.9'; exit 3"),
    ] {
        let origin = url(&release(&env, name, "9.9.9", script));
        let (out, envelope) = run(&env, &exe, &origin, &["self", "update"]);
        assert!(!out.status.success(), "{name}: {envelope}");
        assert!(
            message(&envelope).contains("does not run on this machine"),
            "{name}: {envelope}"
        );
        assert_eq!(digest(&exe), before, "{name}");
        assert_eq!(
            std::fs::read_dir(exe.parent().unwrap()).unwrap().count(),
            1,
            "{name}: the staged file is removed"
        );
    }
}

#[test]
fn older_releases_install_only_when_named() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "0.0.1", "echo 'muster 0.0.1'"));
    let exe = installed(&env);
    let before = digest(&exe);

    let (out, envelope) = run(&env, &exe, &origin, &["self", "update"]);
    assert!(out.status.success(), "{envelope}");
    assert_eq!(envelope["result"]["updated"], false);
    assert_eq!(envelope["result"]["update_available"], false);
    assert_eq!(digest(&exe), before);
    assert_eq!(self_update_status(&env)["result"], "current");

    let (out, envelope) = run(
        &env,
        &exe,
        &origin,
        &["self", "update", "--version", "v0.0.1"],
    );
    assert!(out.status.success(), "{envelope}");
    assert_eq!(envelope["result"]["updated"], true);
    assert_eq!(version_of(&env, &exe), "muster 0.0.1");
}

#[test]
fn version_without_v_selects_that_release() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    let (out, envelope) = run(
        &env,
        &exe,
        &origin,
        &["self", "update", "--version", "9.9.9"],
    );
    assert!(out.status.success(), "{envelope}");
    assert_eq!(version_of(&env, &exe), "muster 9.9.9");

    let exe = installed(&env);
    let (out, envelope) = run(
        &env,
        &exe,
        &origin,
        &["self", "update", "--version", "1.2.3"],
    );
    assert!(!out.status.success(), "a missing release fails: {envelope}");
}

#[test]
fn other_origins_are_rejected_before_starting_curl() {
    let env = MusterEnv::new();
    env.fake_exe("curl", ": > \"$HOME/curl-called\"\nexit 99");
    let exe = installed(&env);
    for origin in [
        "https://example.com",
        "http://example.com",
        "http://localhost:8080",
        "ftp://127.0.0.1/x",
    ] {
        let (out, envelope) = run(&env, &exe, origin, &["self", "update", "--check"]);
        assert_eq!(out.status.code(), Some(2), "{origin}: {envelope}");
        assert!(
            message(&envelope).contains("MUSTER_RELEASE_BASE_URL"),
            "{envelope}"
        );
    }
    assert!(!env.path().join("curl-called").exists());
}

#[test]
fn a_read_only_directory_is_refused_with_instructions() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    let before = digest(&exe);
    let dir = exe.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let (out, envelope) = run(&env, &exe, &origin, &["self", "update"]);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success(), "{envelope}");
    assert!(message(&envelope).contains("install.sh"), "{envelope}");
    assert_eq!(digest(&exe), before);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

/// Serve `root` over HTTP on 127.0.0.1 for `requests` requests.
fn serve(root: PathBuf, requests: usize) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(requests) {
            let mut stream = stream.unwrap();
            let mut buffer = [0u8; 4096];
            let n = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..n]);
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let reply = match std::fs::read(root.join(path.trim_start_matches('/'))) {
                Ok(body) => {
                    let mut reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    reply.extend(body);
                    reply
                }
                Err(_) => {
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                }
            };
            let _ = stream.write_all(&reply);
        }
    });
    format!("http://{address}")
}

#[test]
fn a_loopback_http_origin_is_downloaded_with_curl() {
    let env = MusterEnv::new();
    let origin = release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'");
    let exe = installed(&env);
    let base = serve(origin, 2);
    let (out, envelope) = run(&env, &exe, &base, &["self", "update"]);
    assert!(out.status.success(), "{envelope}");
    assert_eq!(version_of(&env, &exe), "muster 9.9.9");
}

#[test]
fn schedule_self_update_runs_before_sync_on_both_backends() {
    let env = MusterEnv::new();
    env.fake_exe("systemctl", "exit 0");
    env.fake_exe("launchctl", "exit 0");
    let exe = installed(&env);
    let exe_s = exe.display().to_string();
    for backend in ["systemd", "launchd"] {
        let (out, envelope) = run(
            &env,
            &exe,
            "",
            &[
                "--dry-run",
                "schedule",
                "enable",
                "--self-update",
                "--backend",
                backend,
            ],
        );
        assert!(out.status.success(), "{envelope}");
        let result = &envelope["result"];
        assert_eq!(result["self_update"], true);
        assert_eq!(
            result["steps"][0],
            serde_json::json!([exe_s, "self", "update", "--quiet"])
        );
        assert_eq!(result["steps"][1], result["command"]);
        let unit = result["units"][0]["contents"].as_str().unwrap();
        // The scheduler gets the state directory this shell uses.
        let state = env.path().join(".local/state").display().to_string();
        let carried = if backend == "systemd" {
            unit.contains(&format!("Environment=\"XDG_STATE_HOME={state}\""))
        } else {
            unit.contains(&format!(
                "<key>EnvironmentVariables</key>\n  <dict>\n    <key>XDG_STATE_HOME</key>\n    <string>{state}</string>"
            ))
        };
        assert!(carried, "{unit}");
        let update = unit.find("update").expect("unit runs the update");
        let sync = unit.find("sync --quiet").or_else(|| unit.find("\"sync\""));
        assert!(update < sync.expect("unit runs the sync"), "{unit}");
    }

    // Without the flag, nothing changes from the plain schedule.
    let (_, plain) = run(
        &env,
        &exe,
        "",
        &["--dry-run", "schedule", "enable", "--backend", "systemd"],
    );
    assert_eq!(plain["result"]["self_update"], false);
    assert_eq!(plain["result"]["steps"].as_array().unwrap().len(), 1);
    assert!(!plain["result"]["units"].to_string().contains("update"));

    for backend in ["systemd", "launchd"] {
        let (out, envelope) = run(
            &env,
            &exe,
            "",
            &[
                "--yes",
                "schedule",
                "enable",
                "--self-update",
                "--backend",
                backend,
            ],
        );
        assert!(out.status.success(), "{envelope}");
        let (_, status) = run(&env, &exe, "", &["schedule", "status"]);
        assert_eq!(status["result"]["self_update"], true, "{backend}: {status}");
        run(&env, &exe, "", &["--yes", "schedule", "disable"]);
        let (out, envelope) = run(
            &env,
            &exe,
            "",
            &["--yes", "schedule", "enable", "--backend", backend],
        );
        assert!(out.status.success(), "{envelope}");
        let (_, status) = run(&env, &exe, "", &["schedule", "status"]);
        assert_eq!(
            status["result"]["self_update"], false,
            "{backend}: {status}"
        );
        run(&env, &exe, "", &["--yes", "schedule", "disable"]);
    }
}

/// The `ExecStart` lines of a systemd service, unquoted, with whether a
/// failure is ignored (`-` prefix).
fn exec_lines(service: &str) -> Vec<(bool, Vec<String>)> {
    service
        .lines()
        .filter_map(|l| l.strip_prefix("ExecStart="))
        .map(|line| {
            let (ignore, line) = match line.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let mut args = Vec::new();
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                if c != '"' {
                    continue;
                }
                let mut arg = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => arg.extend(chars.next()),
                        '"' => break,
                        c => arg.push(c),
                    }
                }
                args.push(arg.replace("%%", "%"));
            }
            (ignore, args)
        })
        .collect()
}

/// The `ProgramArguments` strings of a launchd plist.
fn program_arguments(plist: &str) -> Vec<String> {
    let array = plist
        .split_once("<key>ProgramArguments</key>")
        .unwrap()
        .1
        .split_once("</array>")
        .unwrap()
        .0;
    array
        .split("<string>")
        .skip(1)
        .map(|s| {
            s.split_once("</string>")
                .unwrap()
                .0
                .replace("&quot;", "\"")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&")
        })
        .collect()
}

#[test]
fn scheduled_job_syncs_and_records_the_error_when_releases_are_unreachable() {
    for backend in ["systemd", "launchd"] {
        let env = MusterEnv::new();
        env.fake_exe("systemctl", "exit 0");
        env.fake_exe("launchctl", "exit 0");
        env.run(&["--yes", "init"]).assert().success();
        let exe = installed(&env);
        let (out, envelope) = run(
            &env,
            &exe,
            "",
            &[
                "--yes",
                "schedule",
                "enable",
                "--self-update",
                "--backend",
                backend,
            ],
        );
        assert!(out.status.success(), "{envelope}");
        let before = digest(&exe);

        // Port 1 on loopback refuses connections: the release origin is down.
        let unreachable = "http://127.0.0.1:1";
        if backend == "systemd" {
            let service = std::fs::read_to_string(
                env.path().join(".config/systemd/user/muster-sync.service"),
            )
            .unwrap();
            let lines = exec_lines(&service);
            assert_eq!(lines.len(), 2, "{service}");
            assert!(lines[0].0, "the update line ignores failure: {service}");
            assert!(!lines[1].0);
            // Run the lines as systemd does: in order, stopping only on a
            // failure that is not ignored.
            for (ignore, args) in lines {
                let status = command(&env, Path::new(&args[0]))
                    .env("MUSTER_RELEASE_BASE_URL", unreachable)
                    .args(&args[1..])
                    .status()
                    .unwrap();
                assert!(ignore || status.success(), "{args:?} failed: {status}");
            }
        } else {
            let plist = std::fs::read_to_string(
                env.path()
                    .join("Library/LaunchAgents/dev.muster.sync.plist"),
            )
            .unwrap();
            let args = program_arguments(&plist);
            assert_eq!(args[..2], ["/bin/sh", "-c"], "{plist}");
            let status = command(&env, Path::new("/bin/sh"))
                .env("MUSTER_RELEASE_BASE_URL", unreachable)
                .args(&args[1..])
                .status()
                .unwrap();
            assert!(status.success(), "the job exits with the sync's status");
        }

        let state = env.path().join(".local/state/muster");
        let sync: Value =
            serde_json::from_slice(&std::fs::read(state.join("sync-status.json")).unwrap())
                .unwrap();
        assert_eq!(sync["result"], "ok", "{backend}: the sync still ran");
        let update = self_update_status(&env);
        assert_eq!(update["result"], "error", "{backend}: {update}");
        assert!(update["error"].as_str().unwrap().contains("127.0.0.1:1"));
        assert_eq!(digest(&exe), before);

        let (_, status) = run(&env, &exe, "", &["schedule", "status"]);
        assert_eq!(status["result"]["last_self_update"], update);
        let (_, status) = env.run_json(&["--format", "json", "status"]);
        assert_eq!(status.result()["self_update"], update);
    }
}

#[test]
fn scheduled_job_syncs_with_the_new_binary_after_an_update() {
    let env = MusterEnv::new();
    env.fake_exe("launchctl", "exit 0");
    env.run(&["--yes", "init"]).assert().success();
    // The new release records that it ran, then does what `sync` would.
    let marker = env.path().join("new-binary-ran");
    let script = format!(
        "case \"$1\" in --version) echo 'muster 9.9.9' ;; *) echo \"$@\" > '{}' ;; esac",
        marker.display()
    );
    let origin = url(&release(&env, "fixture", "9.9.9", &script));
    let exe = installed(&env);
    let (out, envelope) = run(
        &env,
        &exe,
        "",
        &[
            "--yes",
            "schedule",
            "enable",
            "--self-update",
            "--backend",
            "launchd",
        ],
    );
    assert!(out.status.success(), "{envelope}");
    let plist = std::fs::read_to_string(
        env.path()
            .join("Library/LaunchAgents/dev.muster.sync.plist"),
    )
    .unwrap();
    let args = program_arguments(&plist);
    let status = command(&env, Path::new("/bin/sh"))
        .env("MUSTER_RELEASE_BASE_URL", &origin)
        .args(&args[1..])
        .status()
        .unwrap();
    assert!(status.success());
    let ran = std::fs::read_to_string(&marker).expect("the sync ran with the new binary");
    assert!(ran.contains("sync --quiet"), "{ran}");
    assert_eq!(self_update_status(&env)["result"], "updated");
}

#[test]
fn reenabling_launchd_reloads_the_job() {
    let env = MusterEnv::new();
    let log = env.path().join("launchctl.log");
    env.fake_exe("launchctl", &format!("echo \"$@\" >> '{}'", log.display()));
    let exe = installed(&env);
    for flags in [&["--self-update"][..], &[][..]] {
        let mut args = vec!["--yes", "schedule", "enable", "--backend", "launchd"];
        args.extend_from_slice(flags);
        let (out, envelope) = run(&env, &exe, "", &args);
        assert!(out.status.success(), "{envelope}");
    }
    let calls: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| l.split_whitespace().next().unwrap_or("").to_owned())
        .collect();
    assert_eq!(calls, ["unload", "load", "unload", "load"]);
    let (_, status) = run(&env, &exe, "", &["schedule", "status"]);
    assert_eq!(status["result"]["self_update"], false);
}

#[test]
fn a_waiting_update_compares_against_the_file_another_update_installed() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    // Stand in for another `self update` that holds the executable.
    let held = std::fs::File::open(&exe).unwrap();
    held.lock().unwrap();
    let waiting = command(&env, &exe)
        .env("MUSTER_RELEASE_BASE_URL", &origin)
        .args(["--format", "json", "self", "update"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    // The other update installs 9.9.9 (a rename, like `replace`) and finishes.
    let other = exe.with_file_name(".other");
    std::fs::write(&other, "#!/bin/sh\necho 'muster 9.9.9'\n").unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&other, &exe).unwrap();
    let installed_by_other = digest(&exe);
    drop(held);

    let out = waiting.wait_with_output().unwrap();
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{envelope}");
    assert_eq!(envelope["result"]["current"], "9.9.9", "{envelope}");
    assert_eq!(envelope["result"]["updated"], false, "{envelope}");
    assert_eq!(digest(&exe), installed_by_other);
}

#[test]
fn check_takes_no_lock_and_writes_no_state() {
    let env = MusterEnv::new();
    let origin = url(&release(&env, "fixture", "9.9.9", "echo 'muster 9.9.9'"));
    let exe = installed(&env);
    let (out, envelope) = run(&env, &exe, &origin, &["self", "update", "--check"]);
    assert!(out.status.success(), "{envelope}");
    assert!(!env.path().join(".local/state/muster").exists());
}

#[test]
fn a_state_directory_with_a_newline_is_refused_for_the_schedule() {
    let env = MusterEnv::new();
    let exe = installed(&env);
    let output = command(&env, &exe)
        .env(
            "XDG_STATE_HOME",
            env.path().join("state\nExecStart=/bin/false"),
        )
        .args([
            "--format",
            "json",
            "--dry-run",
            "schedule",
            "enable",
            "--backend",
            "systemd",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stdout).contains("control character"));
}
