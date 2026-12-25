#![allow(dead_code)] // each test crate uses a different subset of the helpers

use assert_cmd::Command;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::TempDir;

/// Agent CLIs Muster runs `--version` on to detect agents.
pub fn agent_binaries() -> Vec<&'static str> {
    muster::adapters::ADAPTERS
        .iter()
        .map(|adapter| adapter.binary)
        .collect()
}

/// Fill `dest` with a symlink to the first executable of each name on `path`,
/// skipping the agent CLIs and anything that runs mise (its shims and command
/// wrappers are symlinks to the `mise` binary). A `git` script (a developer's
/// guard or signing wrapper) gives way to a real `git` later on `path`: Muster
/// runs git tens of thousands of times per test run, and a shell wrapper on
/// each call cost more CPU than git itself. Returns the linked names.
pub fn link_host_tools(path: &std::ffi::OsStr, dest: &Path) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    let agents = agent_binaries();
    let mut linked = std::collections::BTreeSet::new();
    let mut git_script = None;
    for dir in std::env::split_paths(path) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if linked.contains(&name) || agents.contains(&name.as_str()) {
                continue;
            }
            let source = entry.path();
            let Ok(meta) = std::fs::metadata(&source) else {
                continue;
            };
            if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
            let runs_mise = std::fs::canonicalize(&source)
                .ok()
                .and_then(|target| target.file_name().map(|n| n == "mise"))
                .unwrap_or(false);
            if runs_mise && name != "mise" {
                continue;
            }
            // A relative PATH entry would make a relative link, resolved
            // against `dest` instead of the runner's directory.
            let source = std::path::absolute(&source).expect("absolute host tool path");
            let script = std::fs::read(&source).is_ok_and(|bytes| bytes.starts_with(b"#!"));
            if name == "git" && script {
                git_script.get_or_insert(source);
                continue;
            }
            std::os::unix::fs::symlink(&source, dest.join(&name)).expect("link host tool");
            linked.insert(name);
        }
    }
    if let Some(source) = git_script.filter(|_| !linked.contains("git")) {
        std::os::unix::fs::symlink(&source, dest.join("git")).expect("link host tool");
        linked.insert("git".to_owned());
    }
    linked.into_iter().collect()
}

/// A directory with the test runner's tools but none of its agent CLIs, to put
/// on `PATH` after the temp bin dir. Muster runs `<agent> --version` to detect
/// agents; with the fake HOME, a developer's mise-managed agents would
/// otherwise bootstrap a fresh mise data dir under the temp HOME on every run
/// (hundreds of MB, often outliving the `TempDir`), and results would depend on
/// which agents the developer has installed. Tests that need an agent put a
/// fake one in the bin dir. Built fresh by each test process, so it always
/// matches the current `PATH`; directories of finished processes are removed.
pub fn host_path() -> String {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("host-path");
        std::fs::create_dir_all(&root).expect("host path root");
        // Without /proc (macOS) liveness is unknown: leave the directories.
        let entries = Path::new("/proc/self")
            .exists()
            .then(|| std::fs::read_dir(&root).ok())
            .flatten();
        for entry in entries.into_iter().flatten().flatten() {
            let pid = entry.file_name().to_string_lossy().into_owned();
            let alive = Path::new("/proc").join(&pid).exists();
            if pid.chars().all(|c| c.is_ascii_digit()) && !alive {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let dir = root.join(std::process::id().to_string());
        // A reused pid: whatever is there belongs to a finished process.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("host path dir");
        link_host_tools(&std::env::var_os("PATH").unwrap_or_default(), &dir);
        dir
    })
    .display()
    .to_string()
}

/// Isolated, simulated machine: fake HOME, XDG dirs, PATH with a bin dir.
pub struct MusterEnv {
    pub home: TempDir,
    pub bin: PathBuf,
}

impl MusterEnv {
    pub fn new() -> Self {
        let home = TempDir::new().expect("temp home");
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        for sub in [".config", ".local/state", ".local/share", ".cache"] {
            std::fs::create_dir_all(home.path().join(sub)).expect("xdg dir");
        }
        Self { home, bin }
    }

    pub fn path(&self) -> PathBuf {
        self.home.path().to_path_buf()
    }

    /// `PATH` for a simulated machine: the temp bin dir, then [`host_path`].
    pub fn path_var(&self) -> String {
        format!("{}:{}", self.bin.display(), host_path())
    }

    /// Default config repo path: `$XDG_CONFIG_HOME/muster`.
    pub fn config_dir(&self) -> PathBuf {
        self.home.path().join(".config").join("muster")
    }

    /// `muster <args>` with isolated HOME/XDG, temp bin dir first on PATH,
    /// no inherited `MUSTER_*` variables and an empty, non-TTY stdin.
    ///
    /// Stands in for an operator who checked the fleet signer out of band: when
    /// this machine has no trust pin yet and the config repo is signed, the
    /// signer is passed as `--expect-signer`. Use [`MusterEnv::run_strict`] to
    /// exercise the first-use gate itself.
    pub fn run(&self, args: &[&str]) -> Command {
        let config = args
            .iter()
            .position(|a| *a == "--config")
            .and_then(|i| args.get(i + 1))
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config_dir());
        let pinned = self.path().join(".local/state/muster/trust.json").exists();
        let signed = config.join("fleet.state.json").exists();
        if !pinned && signed && !args.contains(&"--expect-signer") {
            let signer = fleet_signer(&config);
            let mut full = vec!["--expect-signer", signer.as_str()];
            full.extend_from_slice(args);
            return self.run_strict(&full);
        }
        self.run_strict(args)
    }

    /// Like [`MusterEnv::run`] but never names a signer on its own.
    pub fn run_strict(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("muster").expect("muster binary");
        let path = self.path_var();
        cmd.args(args)
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            .env("XDG_DATA_HOME", self.home.path().join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.path().join(".cache"))
            .env("PATH", path)
            .write_stdin(b"");
        for (k, _) in std::env::vars() {
            if k.starts_with("MUSTER_") {
                cmd.env_remove(&k);
            }
        }
        // The suite may itself run inside an agent: never inherit its identity.
        for k in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "AI_AGENT",
            "CODEX_THREAD_ID",
            "CODEX_HOME",
            "OPENCODE_SESSION_ID",
            "ANTIGRAVITY_AGENT",
            "PI_CODING_AGENT",
            "CURSOR_AGENT",
            "COPILOT_CLI",
        ] {
            cmd.env_remove(k);
        }
        cmd
    }

    /// Run and parse stdout as a JSON envelope.
    pub fn run_json(&self, args: &[&str]) -> (Output, Envelope) {
        json(self.run(args))
    }

    pub fn run_json_strict(&self, args: &[&str]) -> (Output, Envelope) {
        json(self.run_strict(args))
    }
}

/// Run a prepared command and parse its stdout as exactly one JSON envelope.
pub fn json(mut cmd: Command) -> (Output, Envelope) {
    let output = cmd.output().expect("run muster");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let raw: Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid JSON {e}: {stdout}"));
    (output, Envelope { raw })
}

pub struct Envelope {
    pub raw: Value,
}

impl Envelope {
    pub fn schema_version(&self) -> i64 {
        self.raw["schema_version"]
            .as_i64()
            .expect("schema_version must be an integer")
    }
    pub fn command(&self) -> &str {
        self.raw["command"]
            .as_str()
            .expect("command must be a string")
    }
    pub fn ok(&self) -> bool {
        self.raw["ok"].as_bool().expect("ok must be a bool")
    }
    pub fn result(&self) -> &Value {
        &self.raw["result"]
    }
    pub fn diagnostics(&self) -> &Value {
        &self.raw["diagnostics"]
    }
}

impl MusterEnv {
    /// Put an executable `#!/bin/sh` script named `name` in the temp bin dir.
    pub fn fake_exe(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("write fake exe");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
}

impl MusterEnv {
    /// Put a `git` in the temp bin dir that holds every download of a skill
    /// source until `together` of them run at once, then runs the real one.
    /// Returns a directory where `counts` lists how many were running as each
    /// one started; `gave-up` appears there if they never ran together.
    pub fn hold_source_downloads(&self, together: usize) -> PathBuf {
        let dir = self.path().join("downloads");
        std::fs::create_dir_all(dir.join("running")).expect("downloads dir");
        let script = r#"dir='@DIR@'
case "$*" in
*protocol.allow=never*) ;;
*) exec '@GIT@' "$@" ;;
esac
: > "$dir/running/$$"
running=$(ls "$dir/running" | wc -l)
echo $running >> "$dir/counts"
[ $running -lt @TOGETHER@ ] || : > "$dir/open"
tries=0
until [ -e "$dir/open" ] || [ -e "$dir/gave-up" ]; do
  tries=$((tries + 1))
  [ $tries -lt 600 ] || : > "$dir/gave-up"
  sleep 0.1
done
# Leave time for one more than allowed to start and be counted.
sleep 0.2
'@GIT@' "$@"
code=$?
rm "$dir/running/$$"
exit $code"#;
        let git = Path::new(&host_path()).join("git");
        self.fake_exe(
            "git",
            &script
                .replace("@DIR@", &dir.display().to_string())
                .replace("@GIT@", &git.display().to_string())
                .replace("@TOGETHER@", &together.to_string()),
        );
        dir
    }
}

impl MusterEnv {
    /// Like [`MusterEnv::run`], but PATH is ONLY the temp bin dir, so the
    /// host's real agent CLIs never leak in. Link what the test needs with
    /// [`MusterEnv::link_system_exe`] (e.g. `git`).
    pub fn run_isolated(&self, args: &[&str]) -> Command {
        let mut cmd = self.run(args);
        cmd.env("PATH", &self.bin);
        cmd
    }

    /// Symlink the host's `name` executable (found on the real PATH) into the
    /// temp bin dir.
    pub fn link_system_exe(&self, name: &str) {
        let link = self.bin.join(name);
        if link.exists() {
            return;
        }
        let path = std::env::var_os("PATH").expect("PATH");
        let found: Vec<std::path::PathBuf> = std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .filter(|p| p.is_file())
            .collect();
        // A wrapper script (`#!/usr/bin/env bash`) cannot run on the isolated
        // PATH, which has no interpreter: prefer the real executable behind it.
        let script =
            |p: &std::path::PathBuf| std::fs::read(p).is_ok_and(|bytes| bytes.starts_with(b"#!"));
        let target = found
            .iter()
            .find(|p| !script(p))
            .or(found.first())
            .cloned()
            .unwrap_or_else(|| panic!("`{name}` not found on PATH"));
        // A wrapper script (`#!/usr/bin/env bash`, such as a git guard)
        // needs its interpreter on the isolated PATH too.
        let interpreter = std::fs::read(&target).ok().and_then(|bytes| {
            let first = bytes.split(|b| *b == b'\n').next()?.to_vec();
            let line = String::from_utf8(first).ok()?;
            let rest = line.strip_prefix("#!/usr/bin/env ")?;
            rest.split_whitespace().next().map(str::to_owned)
        });
        std::os::unix::fs::symlink(target, link).expect("symlink system exe");
        if let Some(interpreter) = interpreter.filter(|i| i != name) {
            self.link_system_exe(&interpreter);
        }
    }
}

/// The public key that signed the fleet state in `config_dir`: what a new
/// machine passes as `--expect-signer` on first use.
pub fn fleet_signer(config_dir: &std::path::Path) -> String {
    let text = std::fs::read_to_string(config_dir.join("fleet.state.json")).expect("fleet state");
    let state: Value = serde_json::from_str(&text).expect("fleet state json");
    state["payload"]["signer"]
        .as_str()
        .expect("signer")
        .to_string()
}
