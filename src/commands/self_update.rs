//! `muster self update`: replace this machine's `muster` executable with a
//! published release.
//!
//! Runs only when invoked: by a person, or by a schedule that person enabled
//! on this machine (`muster schedule enable --self-update`). Muster never
//! checks for updates on its own (see `docs/adr/0006-self-update.md`).
//!
//! Trust is the same as `install.sh`: HTTPS to the release origin and the
//! `SHA256SUMS` file of that release. One request for `SHA256SUMS` gives the
//! version (asset names carry the tag), the targets and the checksums.

use crate::platform::time::Instant;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

use crate::context::Context;
use crate::errors::MusterError;
use crate::hash::sha256_hex;
use crate::installer::{fetch_with, is_newer, FetchPolicy};
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

/// Where releases are published.
pub const DEFAULT_ORIGIN: &str = "https://github.com/oliveralerubio/muster";
/// Test-only override of [`DEFAULT_ORIGIN`]: a `file://` directory or a
/// numeric-loopback `http://` URL. Anything else is rejected.
pub const ORIGIN_ENV: &str = "MUSTER_RELEASE_BASE_URL";
/// Last self-update outcome on this machine, in the state directory.
pub const STATUS_FILE: &str = "self-update-status.json";

pub const UPDATE: CommandSpec = CommandSpec {
    name: "self.update",
    about: "Install the latest Muster release for this machine (or the one given by --version)",
    params: &[
        ParamSpec {
            name: "check",
            about: "Only report the current and latest version; change nothing",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "version",
            about:
                "Install this exact release (e.g. 0.3.0 or v0.3.0), also to go back to an older one",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: run,
};

fn run(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let check = params.get_bool("check");
    let result = update(ctx, params);
    if !check && !ctx.dry_run {
        record(&ctx.state_dir, &result);
    }
    let result = result?;
    if ctx.format == crate::output::Format::Text {
        return Ok(Value::String(format_text(&result)));
    }
    Ok(result)
}

fn update(ctx: &mut Context, params: &Params) -> Result<Value, MusterError> {
    let check = params.get_bool("check");
    let requested = params.get_string("version").map(parse_tag).transpose()?;
    let (origin, policy) = origin()?;
    let exe = current_exe()?;
    if !check {
        install_location(&exe, ctx.dry_run)?;
    }
    // One update of this file at a time, whatever state directory each
    // caller uses. Held until the new file is in place.
    let _lock = if check || ctx.dry_run {
        None
    } else {
        Some(lock_exe(&exe)?)
    };
    // Compare against the file on disk, not this process: another update may
    // have replaced it since this process started.
    let installed = run_version(&exe).ok();
    let current = installed.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));

    let release = match &requested {
        Some(tag) => format!("{origin}/releases/download/{tag}"),
        None => format!("{origin}/releases/latest/download"),
    };
    let sums_url = format!("{release}/SHA256SUMS");
    ctx.detail(&format!("reading {sums_url}"));
    let sums = String::from_utf8(fetch_with(&sums_url, policy)?).map_err(|_| {
        MusterError::Operational(format!("{sums_url} is not a text SHA256SUMS file"))
    })?;
    let asset = pick_asset(&sums, &targets()?, requested.as_deref())?;
    let latest = asset.tag.trim_start_matches('v').to_string();
    let wanted = match &requested {
        Some(_) => latest != current,
        None => is_newer(&latest, current),
    };
    let result = |updated: bool| {
        json!({
            "current": current,
            "latest": latest,
            "target_version": latest,
            "update_available": wanted,
            "updated": updated,
            "asset": asset.name,
            "sha256": asset.sha256,
            "path": exe,
            "check": check,
            "dry_run": ctx.dry_run,
        })
    };
    if check || !wanted {
        return Ok(result(false));
    }

    // Download the exact release the sums came from, never `latest` again:
    // a release published in between must not mix with these checksums.
    let url = format!("{origin}/releases/download/{}/{}", asset.tag, asset.name);
    ctx.progress(&format!("Downloading {} ...", asset.name));
    let tarball = fetch_with(&url, policy)?;
    let actual = sha256_hex(&tarball);
    if actual != asset.sha256 {
        return Err(MusterError::Security(format!(
            "checksum mismatch for {}: SHA256SUMS lists {}, the download has {actual}; nothing was installed",
            asset.name, asset.sha256
        )));
    }
    let scratch = Scratch::new()?;
    let binary = extract(&scratch.0, &asset.name, &tarball)?;
    if ctx.dry_run {
        return Ok(result(false));
    }
    replace(&exe, &binary, &latest)?;
    Ok(result(true))
}

/// `0.3.0` or `v0.3.0` as the release tag `v0.3.0`.
fn parse_tag(raw: &str) -> Result<String, MusterError> {
    let version = raw.strip_prefix('v').unwrap_or(raw);
    let valid = version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
    if !valid {
        return Err(MusterError::Usage(format!(
            "invalid version '{raw}': expected a release such as 0.3.0 or v0.3.0"
        )));
    }
    Ok(format!("v{version}"))
}

/// The release origin and how to reach it. The override is checked before
/// any download, so a typo never sends a request anywhere.
pub(crate) fn origin() -> Result<(String, FetchPolicy), MusterError> {
    parse_origin(crate::platform::env::var_os(ORIGIN_ENV))
}

fn parse_origin(raw: Option<std::ffi::OsString>) -> Result<(String, FetchPolicy), MusterError> {
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return Ok((DEFAULT_ORIGIN.to_owned(), FetchPolicy::Release));
    };
    let raw = raw.to_string_lossy().trim_end_matches('/').to_owned();
    if raw.starts_with("file:///") {
        return Ok((raw, FetchPolicy::Release));
    }
    let loopback = raw
        .strip_prefix("http://")
        .map(|rest| {
            rest.split_once('/')
                .map_or(rest, |(authority, _)| authority)
        })
        .and_then(|authority| {
            authority
                .parse::<std::net::SocketAddr>()
                .map(|address| address.ip())
                .or_else(|_| {
                    authority
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .parse::<std::net::IpAddr>()
                })
                .ok()
        })
        .is_some_and(|ip| ip.is_loopback());
    if loopback {
        return Ok((raw, FetchPolicy::Loopback));
    }
    Err(MusterError::Usage(format!(
        "{ORIGIN_ENV} must be a file:// directory or a numeric loopback http:// URL (tests only); unset it to use {DEFAULT_ORIGIN}"
    )))
}

fn current_exe() -> Result<PathBuf, MusterError> {
    let exe = std::env::current_exe()
        .map_err(|e| MusterError::Operational(format!("cannot locate the muster binary: {e}")))?;
    crate::platform::fs::canonicalize(&exe)
        .map_err(|e| MusterError::Operational(format!("{}: {e}", exe.display())))
}

/// Refuse paths Muster must not replace: package-manager stores and
/// directories this user cannot write.
fn install_location(exe: &Path, dry_run: bool) -> Result<(), MusterError> {
    let shown = exe.display().to_string();
    if ["/Cellar/", "/homebrew/", "/nix/store/"]
        .iter()
        .any(|marker| shown.contains(marker))
    {
        return Err(MusterError::Usage(format!(
            "{shown} is managed by a package manager; update Muster with that package manager (for example `brew upgrade muster` or your Nix configuration) instead of `muster self update`"
        )));
    }
    let dir = exe.parent().expect("an executable path has a parent");
    let read_only = crate::platform::fs::metadata(dir)
        .map(|m| m.permissions().readonly())
        .unwrap_or(true);
    let writable = !read_only && (dry_run || probe_writable(dir));
    if !writable {
        return Err(MusterError::Operational(format!(
            "cannot write to {}, so {shown} cannot be replaced; reinstall with install.sh into a directory you own (MUSTER_INSTALL_DIR, default ~/.local/bin) or ask whoever installed it there to update it",
            dir.display()
        )));
    }
    Ok(())
}

fn probe_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".muster.update-probe-{}",
        crate::platform::process::id()
    ));
    let created = crate::platform::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    if created {
        let _ = crate::platform::fs::remove_file(&probe);
    }
    created
}

/// Rust target triples this machine runs, most preferred first.
fn targets() -> Result<Vec<String>, MusterError> {
    let arch = match std::env::consts::ARCH {
        arch @ ("x86_64" | "aarch64") => arch,
        other => {
            return Err(MusterError::Unavailable(format!(
                "no Muster release is built for CPU architecture {other}"
            )))
        }
    };
    match std::env::consts::OS {
        "linux" => Ok(vec![
            format!("{arch}-unknown-linux-musl"),
            format!("{arch}-unknown-linux-gnu"),
        ]),
        "macos" => Ok(vec![format!("{arch}-apple-darwin")]),
        other => Err(MusterError::Unavailable(format!(
            "no Muster release is built for {other}"
        ))),
    }
}

#[derive(Debug, PartialEq)]
struct Asset {
    tag: String,
    name: String,
    sha256: String,
}

/// The tarball for the first of `targets` that `sums` lists.
fn pick_asset(sums: &str, targets: &[String], tag: Option<&str>) -> Result<Asset, MusterError> {
    let entries: Vec<(String, String)> = sums
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let sha256 = words.next()?.to_ascii_lowercase();
            let name = words.next()?.trim_start_matches('*');
            let valid = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit());
            valid.then(|| (sha256, name.to_owned()))
        })
        .collect();
    for target in targets {
        let suffix = format!("-{target}.tar.gz");
        let found = entries.iter().find_map(|(sha256, name)| {
            let found_tag = name.strip_prefix("muster-")?.strip_suffix(&suffix)?;
            let ok = found_tag.starts_with('v') && tag.is_none_or(|t| t == found_tag);
            ok.then(|| Asset {
                tag: found_tag.to_owned(),
                name: name.clone(),
                sha256: sha256.clone(),
            })
        });
        if let Some(asset) = found {
            parse_tag(&asset.tag)?;
            return Ok(asset);
        }
    }
    let listed: Vec<&str> = entries
        .iter()
        .map(|(_, n)| n.as_str())
        .filter(|n| n.ends_with(".tar.gz"))
        .collect();
    Err(MusterError::Unavailable(format!(
        "the release{} has no build for this machine ({}); it lists: {}",
        tag.map(|t| format!(" {t}")).unwrap_or_default(),
        targets.join(" or "),
        if listed.is_empty() {
            "no tarballs".to_owned()
        } else {
            listed.join(", ")
        }
    )))
}

/// A private (0700) temporary directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, MusterError> {
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random)
            .map_err(|e| MusterError::Operational(format!("no randomness for a temp dir: {e}")))?;
        let name: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("muster-self-update-{name}"));
        let mut builder = crate::platform::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&dir)
            .map_err(|e| MusterError::Operational(format!("{}: {e}", dir.display())))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = crate::platform::fs::remove_dir_all(&self.0);
    }
}

/// The `muster` entry of the tarball, extracted alone with `tar` into `dir`.
fn extract(dir: &Path, name: &str, tarball: &[u8]) -> Result<Vec<u8>, MusterError> {
    let io = |e: std::io::Error| MusterError::Operational(format!("{}: {e}", dir.display()));
    let archive = dir.join("release.tar.gz");
    crate::platform::fs::write(&archive, tarball).map_err(io)?;
    let out = dir.join("extract");
    crate::platform::fs::create_dir(&out).map_err(io)?;
    let tar = crate::machine::find_executable("tar").ok_or_else(|| {
        MusterError::Unavailable("unpacking the release needs `tar` on PATH".into())
    })?;
    let status = Command::new(tar)
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&out)
        .args(["--no-same-owner", "muster"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| MusterError::Unavailable(format!("cannot run tar: {e}")))?;
    let binary = out.join("muster");
    let regular =
        crate::platform::fs::symlink_metadata(&binary).is_ok_and(|m| m.file_type().is_file());
    if !status.success() || !regular {
        return Err(MusterError::Operational(format!(
            "{name} does not contain a `muster` executable; nothing was installed"
        )));
    }
    crate::platform::fs::read(&binary).map_err(io)
}

/// Write `bytes` next to `exe`, check it starts and reports `version`, then
/// rename it over `exe`. A rename works while other `muster` processes run.
fn replace(exe: &Path, bytes: &[u8], version: &str) -> Result<(), MusterError> {
    use std::io::Write;
    let io = |path: &Path, e: std::io::Error| {
        MusterError::Operational(format!("{}: {e}", path.display()))
    };
    let dir = exe.parent().expect("an executable path has a parent");
    let staged = Staged(dir.join(format!(".muster.update-{}", crate::platform::process::id())));
    let _ = crate::platform::fs::remove_file(&staged.0);
    let mut file = crate::platform::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged.0)
        .map_err(|e| io(&staged.0, e))?;
    file.write_all(bytes).map_err(|e| io(&staged.0, e))?;
    file.sync_all().map_err(|e| io(&staged.0, e))?;
    drop(file);
    let mode = crate::platform::fs::metadata(exe)
        .map_err(|e| io(exe, e))?
        .permissions();
    crate::platform::fs::set_permissions(&staged.0, mode).map_err(|e| io(&staged.0, e))?;
    smoke_test(&staged.0, version)?;
    crate::platform::fs::rename(&staged.0, exe).map_err(|e| io(exe, e))?;
    std::mem::forget(staged);
    Ok(())
}

/// Removes a staged binary that was never renamed into place.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = crate::platform::fs::remove_file(&self.0);
    }
}

/// The version `<binary> --version` reports as `muster <version>`. It must
/// exit 0 within a few seconds.
fn run_version(binary: &Path) -> Result<String, String> {
    let mut child = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("`--version` timed out".into());
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("`--version` exited with {status}"));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text.lines().next().unwrap_or("").trim();
    match first.split_whitespace().collect::<Vec<_>>()[..] {
        ["muster", version] => Ok(version.to_owned()),
        _ => Err(format!("`--version` printed {first:?}")),
    }
}

/// The new binary must report exactly `version`; anything else means it
/// cannot run on this machine.
fn smoke_test(binary: &Path, version: &str) -> Result<(), MusterError> {
    let refuse = |why: String| {
        MusterError::Operational(format!(
            "the downloaded muster {version} does not run on this machine ({why}); nothing was installed"
        ))
    };
    match run_version(binary) {
        Ok(found) if found == version => Ok(()),
        Ok(found) => Err(refuse(format!(
            "`--version` printed \"muster {found}\", expected \"muster {version}\""
        ))),
        Err(why) => Err(refuse(why)),
    }
}

/// An exclusive lock on the file now at `exe`. A lock taken on a file that
/// another update renamed away is dropped and taken again on the new one.
fn lock_exe(exe: &Path) -> Result<crate::platform::fs::File, MusterError> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let io = |e: std::io::Error| MusterError::Operational(format!("{}: {e}", exe.display()));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let file = crate::platform::fs::File::open(exe).map_err(io)?;
        match file.try_lock() {
            Ok(()) => {
                let locked = file.metadata().map_err(io)?;
                let now = crate::platform::fs::metadata(exe).map_err(io)?;
                #[cfg(unix)]
                let same = (locked.dev(), locked.ino()) == (now.dev(), now.ino());
                // No inode identity without Unix (the WebAssembly build has no
                // executable to replace anyway).
                #[cfg(not(unix))]
                let same = {
                    let _ = (&locked, &now);
                    true
                };
                if same {
                    return Ok(file);
                }
            }
            Err(crate::platform::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {}
            Err(crate::platform::fs::TryLockError::WouldBlock) => {
                return Err(MusterError::Operational(format!(
                    "another `muster self update` is replacing {}; try again when it finishes",
                    exe.display()
                )))
            }
            Err(crate::platform::fs::TryLockError::Error(e)) => return Err(io(e)),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Save the outcome of a real run for `muster status` and `schedule status`.
/// Best effort: a full disk must not turn a finished update into a failure.
fn record(state_dir: &Path, result: &Result<Value, MusterError>) {
    let ts = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let status = match result {
        Ok(r) => json!({
            "ts": ts,
            "result": if r["updated"] == true { "updated" } else { "current" },
            "from": r["current"],
            "version": r["latest"],
            "error": null,
        }),
        Err(e) => json!({
            "ts": ts,
            "result": "error",
            "from": env!("CARGO_PKG_VERSION"),
            "version": null,
            "error": e.to_string(),
        }),
    };
    let _ = crate::platform::fs::create_dir_all(state_dir);
    // A per-process name: two updates writing at once never share the file.
    let pending = state_dir.join(format!(
        "{STATUS_FILE}.{}.partial",
        crate::platform::process::id()
    ));
    if crate::platform::fs::write(&pending, status.to_string()).is_ok() {
        let _ = crate::platform::fs::rename(&pending, state_dir.join(STATUS_FILE));
    }
}

/// The last recorded self-update on this machine, or `null`.
pub fn last(state_dir: &Path) -> Value {
    crate::platform::fs::read(state_dir.join(STATUS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null)
}

fn format_text(result: &Value) -> String {
    let current = result["current"].as_str().unwrap_or("?");
    let latest = result["latest"].as_str().unwrap_or("?");
    let path = result["path"].as_str().unwrap_or("muster");
    if result["updated"] == true {
        return format!("Updated muster {current} -> {latest} at {path}");
    }
    if result["update_available"] != true {
        return format!("muster {current} is up to date (latest release {latest})");
    }
    if result["dry_run"] == true {
        return format!(
            "Would update muster {current} -> {latest} at {path} ({} verified)",
            result["asset"].as_str().unwrap_or("release")
        );
    }
    format!("Update available: muster {current} -> {latest}; run `muster self update`")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sums(names: &[&str]) -> String {
        names.iter().map(|n| format!("{SUM}  {n}\n")).collect()
    }

    fn linux() -> Vec<String> {
        vec![
            "x86_64-unknown-linux-musl".into(),
            "x86_64-unknown-linux-gnu".into(),
        ]
    }

    #[test]
    fn prefers_musl_and_falls_back_to_gnu() {
        let both = sums(&[
            "muster-v1.2.0-x86_64-unknown-linux-gnu.tar.gz",
            "muster-v1.2.0-x86_64-unknown-linux-musl.tar.gz",
            "DEPENDENCY-INVENTORY.txt",
        ]);
        let asset = pick_asset(&both, &linux(), None).unwrap();
        assert_eq!(asset.name, "muster-v1.2.0-x86_64-unknown-linux-musl.tar.gz");
        assert_eq!(asset.tag, "v1.2.0");
        let gnu = sums(&["muster-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"]);
        let asset = pick_asset(&gnu, &linux(), None).unwrap();
        assert_eq!(asset.name, "muster-v0.1.0-x86_64-unknown-linux-gnu.tar.gz");
    }

    #[test]
    fn missing_build_or_wrong_tag_is_unavailable() {
        let mac = sums(&["muster-v1.0.0-aarch64-apple-darwin.tar.gz"]);
        let err = pick_asset(&mac, &linux(), None).unwrap_err();
        assert_eq!(err.exit_code(), 4, "{err}");
        assert!(err.to_string().contains("aarch64-apple-darwin"), "{err}");
        let gnu = sums(&["muster-v1.0.0-x86_64-unknown-linux-gnu.tar.gz"]);
        assert!(pick_asset(&gnu, &linux(), Some("v2.0.0")).is_err());
        assert!(pick_asset(&gnu, &linux(), Some("v1.0.0")).is_ok());
    }

    #[test]
    fn prerelease_tags_and_star_names_parse() {
        let text = format!("{SUM} *muster-v1.0.0-rc.1-x86_64-unknown-linux-gnu.tar.gz\n");
        let asset = pick_asset(&text, &linux(), None).unwrap();
        assert_eq!(asset.tag, "v1.0.0-rc.1");
    }

    #[test]
    fn tags_accept_an_optional_v_and_reject_paths() {
        assert_eq!(parse_tag("0.3.0").unwrap(), "v0.3.0");
        assert_eq!(parse_tag("v0.3.0").unwrap(), "v0.3.0");
        for bad in ["", "v", "latest", "../v1", "1.0/../x", "1.0 2"] {
            assert!(parse_tag(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_file_and_numeric_loopback_origins_are_accepted() {
        let parse = |raw: &str| {
            parse_origin(Some(raw.into()))
                .map(|(_, policy)| policy)
                .ok()
        };
        for ok in [
            "http://127.0.0.1",
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/releases",
            "http://[::1]",
            "http://[::1]:9/x",
        ] {
            assert!(parse(ok) == Some(FetchPolicy::Loopback), "{ok}");
        }
        assert!(parse("file:///tmp/fixture") == Some(FetchPolicy::Release));
        assert!(parse_origin(None).unwrap().0 == DEFAULT_ORIGIN);
        for bad in [
            "https://example.com",
            "http://localhost",
            "http://10.0.0.1",
            "http://127.0.0.1.example.com",
            "file://host/x",
            "ftp://127.0.0.1",
        ] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn package_manager_paths_are_refused() {
        for path in [
            "/opt/homebrew/bin/muster",
            "/usr/local/Cellar/muster/1.0/bin/muster",
            "/nix/store/abc-muster/bin/muster",
        ] {
            let err = install_location(Path::new(path), true).unwrap_err();
            assert!(err.to_string().contains("package manager"), "{err}");
        }
    }
}
