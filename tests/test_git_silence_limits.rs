//! A Git remote that accepts a connection and goes silent must not hang
//! `muster sync` for good. git's own ssh and http limits measure silence, not
//! duration, and whatever the user configured wins.
#![cfg(unix)]

use crate::support;

use std::path::{Path, PathBuf};
use std::process::Command;
use support::MusterEnv;

const UNSET: &str = "serveraliveinterval 0\nconnecttimeout none\n";

struct Machine {
    env: MusterEnv,
    log: PathBuf,
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output();
    let out = out.unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

impl Machine {
    /// A machine whose remote is reached with a fake `ssh`: it answers `-G`
    /// from the file `settings` and logs the arguments of each connection.
    fn new() -> Self {
        let env = MusterEnv::new();
        env.run(&["--yes", "init"]).assert().success();
        let bare = env.path().join("fleet.git");
        std::fs::create_dir(&bare).unwrap();
        git(
            &bare,
            &["init", "--quiet", "--bare", "--initial-branch=main"],
        );
        let url = format!("ssh://fakehost{}", bare.display());
        git(&env.config_dir(), &["remote", "add", "origin", &url]);
        let log = env.path().join("ssh.log");
        let script = format!(
            "dir='{}'\ncase \" $* \" in *\" -G \"*) cat \"$dir/settings\"; exit ;; esac\n\
             echo \"$*\" >> \"$dir/ssh.log\"\nfor a; do c=$a; done\nexec sh -c \"$c\"",
            env.path().display()
        );
        env.fake_exe("ssh", &script);
        env.fake_exe("own-ssh", &script);
        Self { env, log }
    }

    /// The ssh arguments of every connection of one successful sync.
    fn sync(&self, settings: &str, env: &[(&str, &str)]) -> Vec<String> {
        std::fs::write(self.env.path().join("settings"), settings).unwrap();
        std::fs::write(&self.log, "").unwrap();
        let mut cmd = self.env.run(&["--yes", "sync"]);
        for key in ["GIT_SSH_COMMAND", "GIT_SSH", "GIT_SSH_VARIANT"] {
            cmd.env_remove(key);
        }
        cmd.envs(env.iter().copied()).assert().success();
        let log = std::fs::read_to_string(&self.log).unwrap();
        assert!(!log.is_empty(), "the sync used the fake ssh");
        // git's own option on a fetch.
        let log = log.replace("-o SendEnv=GIT_PROTOCOL ", "");
        log.lines().map(str::to_owned).collect()
    }
}

#[test]
fn ssh_gets_only_the_limits_the_user_left_unset() {
    let machine = Machine::new();
    let all = |settings: &str, start: &str| {
        for args in machine.sync(settings, &[]) {
            assert!(args.starts_with(start), "{settings:?}: {args}");
        }
    };
    all(
        UNSET,
        "-o ConnectTimeout=30 -o ServerAliveInterval=15 fakehost ",
    );
    all(
        "serveraliveinterval 0\nconnecttimeout 5\n",
        "-o ServerAliveInterval=15 fakehost ",
    );
    all(
        "serveraliveinterval 300\nconnecttimeout none\n",
        "-o ConnectTimeout=30 fakehost ",
    );
    // `ConnectTimeout 0` is the user asking ssh to wait.
    all("serveraliveinterval 9\nconnecttimeout 0\n", "fakehost ");
    // An ssh that does not know `-G` is run as before.
    all("", "fakehost ");
    // A proxy's own handshake counts as connecting; `none` is no proxy.
    for (proxy, seconds) in [
        ("proxyjump relay", 60),
        ("proxycommand nc %h %p", 60),
        ("proxycommand none", 30),
        ("proxyusefdpass no", 30),
    ] {
        all(
            &format!("user me\n{proxy}\n{UNSET}"),
            &format!("-o ConnectTimeout={seconds} "),
        );
    }
}

#[test]
fn the_users_own_ssh_command_runs_as_it_is() {
    let machine = Machine::new();
    let own = machine.env.bin.join("own-ssh");
    let own = own.to_str().unwrap();
    let plain = |env: &[(&str, &str)]| {
        for args in machine.sync(UNSET, env) {
            assert!(args.starts_with("fakehost "), "{env:?}: {args}");
        }
    };
    // Without a variant git probes an unknown program with `-G` by itself.
    plain(&[("GIT_SSH_COMMAND", own)]);
    plain(&[("GIT_SSH", own)]);
    git(
        &machine.env.config_dir(),
        &["config", "core.sshCommand", own],
    );
    plain(&[]);
}

#[test]
fn network_commands_and_only_those_get_an_http_limit() {
    let machine = Machine::new();
    let log = machine.env.path().join("git.log");
    machine.env.fake_exe(
        "git",
        &format!(
            "kind=local; for a; do case $a in fetch | push) kind=$a; break ;; esac; done\n\
             echo \"$kind ${{GIT_HTTP_LOW_SPEED_LIMIT-unset}} ${{GIT_HTTP_LOW_SPEED_TIME-unset}}\" >> '{}'\n\
             PATH='{}' exec git \"$@\"",
            log.display(),
            // The fake ssh stays reachable for git.
            machine.env.path_var().replacen(
                machine.env.bin.to_str().unwrap(),
                &support::host_path(),
                1
            )
        ),
    );
    let limits = |env: &[(&str, &str)]| {
        std::fs::write(&log, "").unwrap();
        // Something to publish, so that every sync also pushes.
        let note = machine.env.config_dir().join("note");
        std::fs::write(note, format!("{env:?}{:?}", std::time::Instant::now())).unwrap();
        let own = machine.env.bin.join("own-ssh");
        let mut env = env.to_vec();
        env.push(("GIT_SSH_COMMAND", own.to_str().unwrap()));
        machine.sync(UNSET, &env);
        let text = std::fs::read_to_string(&log).unwrap();
        let (network, local): (Vec<&str>, Vec<&str>) =
            text.lines().partition(|l| !l.starts_with("local "));
        assert!(!local.is_empty() && !network.is_empty(), "{text}");
        if env.len() == 1 {
            assert!(local.iter().all(|l| l.ends_with(" unset unset")), "{text}");
        }
        let mut network: Vec<String> = network.into_iter().map(str::to_owned).collect();
        // How often a sync fetches or pushes is not what this is about.
        network.dedup();
        network
    };
    assert_eq!(limits(&[]), ["fetch 1 60", "push 1 60"]);
    let own = [("GIT_HTTP_LOW_SPEED_TIME", "900")];
    assert_eq!(limits(&own), ["fetch unset 900", "push unset 900"]);
    let config = machine.env.config_dir();
    let key = "http.https://example.com/.lowSpeedLimit";
    git(&config, &["config", key, "10"]);
    assert_eq!(limits(&[]), ["fetch unset unset", "push unset unset"]);
}

#[test]
fn a_silent_http_remote_ends_with_a_clear_error() {
    let machine = Machine::new();
    // Accepts connections (the kernel does) and never answers one.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/fleet.git", silent.local_addr().unwrap());
    let config = machine.env.config_dir();
    git(&config, &["remote", "set-url", "origin", &url]);
    git(&config, &["config", "http.lowSpeedLimit", "1000"]);
    git(&config, &["config", "http.lowSpeedTime", "1"]);
    let (out, envelope) = machine.env.run_json(&["--format", "json", "sync"]);
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    let error = envelope.raw.to_string();
    assert!(error.contains("git fetch failed"), "{error}");
    assert!(error.contains("1000 bytes/sec"), "{error}");
}
