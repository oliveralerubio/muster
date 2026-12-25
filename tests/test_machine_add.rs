//! `muster machine add`: SSH enrollment, driven end to end with fake `ssh` and
//! `scp` scripts (selected through `MUSTER_SSH` / `MUSTER_SCP`). The fake ssh
//! runs the remote command locally as a second, isolated machine.
use crate::support;

use assert_cmd::Command;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;
use support::MusterEnv;
use tempfile::TempDir;

const FAKE_SSH: &str = r#"#!/bin/sh
echo "ssh $*" >> "$FAKE_LOG"
shift 3
host=$1
cmd=$2
[ "$host" = unreachable ] && { echo "Connection refused" >&2; exit 255; }
case "$cmd" in
  "uname -s; uname -m; hostname") uname -s; uname -m; echo fakehost ;;
  *) exec env -i HOME="$R_HOME" XDG_CONFIG_HOME="$R_HOME/.config" \
       XDG_STATE_HOME="$R_HOME/.local/state" XDG_DATA_HOME="$R_HOME/.local/share" \
       XDG_CACHE_HOME="$R_HOME/.cache" PATH="$R_BIN:/usr/bin:/bin" sh -c "$cmd" ;;
esac
"#;

const FAKE_SCP: &str = r#"#!/bin/sh
echo "scp $*" >> "$FAKE_LOG"
shift 4
mkdir -p "$R_HOME/.local/bin"
cp "$1" "$R_HOME/${2#*:}"
"#;

struct Fleet {
    _remote_guard: TempDir,
    _tools: TempDir,
    remote: PathBuf,
    log: PathBuf,
    ssh: PathBuf,
    scp: PathBuf,
    alice: MusterEnv,
    bob: MusterEnv,
}

fn script(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn ok(env: &MusterEnv, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let (out, envelope) = env.run_json(&full);
    assert!(out.status.success(), "{args:?}: {}", envelope.raw);
    envelope.result().clone()
}

impl Fleet {
    /// alice: initialised, with a bare remote. bob: a blank second machine.
    fn new(with_remote: bool) -> Self {
        let remote_guard = TempDir::new().unwrap();
        let remote = remote_guard.path().join("central.git");
        assert!(Std::new("git")
            // Muster repositories publish `refs/heads/main`; the bare
            // central's HEAD must name that branch for clones and `git log`.
            .args(["init", "--bare", "--quiet", "--initial-branch=main"])
            .arg(&remote)
            .status()
            .unwrap()
            .success());
        let tools = TempDir::new().unwrap();
        let ssh = script(tools.path(), "ssh", FAKE_SSH);
        let scp = script(tools.path(), "scp", FAKE_SCP);
        let log = tools.path().join("calls.log");
        let alice = MusterEnv::new();
        ok(&alice, &["init", "--yes", "--machine", "alice"]);
        if with_remote {
            ok(&alice, &["sync", "--remote", remote.to_str().unwrap()]);
        }
        Self {
            _remote_guard: remote_guard,
            _tools: tools,
            remote,
            log,
            ssh,
            scp,
            alice,
            bob: MusterEnv::new(),
        }
    }

    /// Give bob a `muster` on his PATH (otherwise machine add must copy one).
    fn install_muster_on_bob(&self) {
        std::os::unix::fs::symlink(
            assert_cmd::cargo::cargo_bin("muster"),
            self.bob.bin.join("muster"),
        )
        .unwrap();
    }

    fn add_cmd(&self, args: &[&str]) -> Command {
        let mut full = vec!["--format", "json", "machine", "add"];
        full.extend_from_slice(args);
        let mut cmd = self.alice.run(&full);
        cmd.env("MUSTER_SSH", &self.ssh)
            .env("MUSTER_SCP", &self.scp)
            .env("FAKE_LOG", &self.log)
            .env("R_HOME", self.bob.path())
            .env("R_BIN", &self.bob.bin);
        cmd
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

#[test]
fn adds_a_remote_machine_end_to_end_with_muster_already_installed() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    let (out, envelope) =
        support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--role", "dev", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);
    let result = envelope.result();
    assert_eq!(result["machine"], "bob", "{result}");
    assert_eq!(result["host"], "fakehost");
    assert!(result["recipient"].as_str().unwrap().starts_with("age1"));
    assert_eq!(result["platform"].as_str().unwrap(), {
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    });
    assert!(result["steps"].as_array().unwrap().len() >= 5, "{result}");
    assert!(result["applied"].is_boolean());
    assert!(!fleet.calls().contains("scp "), "{}", fleet.calls());
    // The new host must be told which signer to trust (no blind TOFU).
    let fingerprint = ok(&fleet.alice, &["trust", "show"])["fleet_state"]["signer"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        fleet
            .calls()
            .contains(&format!("--expect-signer '{fingerprint}'")),
        "{}",
        fleet.calls()
    );

    // Alice's manifest lists bob (with the role) and the request is gone.
    let machines = ok(&fleet.alice, &["machine", "list"]).to_string();
    assert!(machines.contains("bob"), "{machines}");
    let manifest = std::fs::read_to_string(fleet.alice.config_dir().join("muster.toml")).unwrap();
    assert!(manifest.contains("[machines.bob]") && manifest.contains("dev"));
    assert!(!fleet.alice.config_dir().join("enroll/bob.toml").exists());

    // The remote joined the repo and sees itself as a member; the approval is on the remote.
    let bob_manifest = std::fs::read_to_string(fleet.bob.config_dir().join("muster.toml")).unwrap();
    assert!(bob_manifest.contains("[machines.bob]"), "{bob_manifest}");
    let origin = Std::new("git")
        .args(["-C", fleet.remote.to_str().unwrap(), "log", "--oneline"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&origin.stdout).contains("approve machine bob"));
}

#[test]
fn copies_this_binary_when_the_remote_has_no_muster() {
    let fleet = Fleet::new(true);
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob"]));
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(!envelope.ok(), "{}", envelope.raw);
    let [diagnostic] = envelope.diagnostics().as_array().unwrap().as_slice() else {
        panic!("{}", envelope.raw);
    };
    // Adding a machine the user named is a confirmation, not code approval.
    assert_eq!(diagnostic["code"], "confirmation_required");
    assert_eq!(diagnostic["severity"], "error");
    assert!(diagnostic["message"].as_str().unwrap().contains("fakehost"));
    let hint = diagnostic["suggestion"].as_str().unwrap();
    assert!(
        hint.contains("muster machine add") && hint.contains("--yes"),
        "{hint}"
    );
    assert!(!fleet.log.exists());

    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);
    assert!(fleet.calls().contains("scp "), "{}", fleet.calls());
    let installed = fleet.bob.path().join(".local/bin/muster");
    assert!(installed.is_file());
    assert_eq!(
        std::fs::metadata(installed).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(envelope.result()["machine"], "bob");
    assert!(
        std::fs::read_to_string(fleet.alice.config_dir().join("muster.toml"))
            .unwrap()
            .contains("[machines.bob]")
    );
}

#[test]
fn defaults_the_name_to_the_remote_hostname() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["machine"], "fakehost");
}

#[test]
fn requires_a_git_remote() {
    let fleet = Fleet::new(false);
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("no git remote"));
    assert!(fleet.calls().is_empty());
}

#[test]
fn rejects_a_name_that_is_already_in_the_fleet() {
    let fleet = Fleet::new(true);
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "alice", "--yes"]));
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("already a member"));
    assert!(fleet.calls().is_empty());
}

#[test]
fn rejects_hosts_that_could_inject_options_or_commands() {
    let fleet = Fleet::new(true);
    for host in ["-oProxyCommand=evil", "a b", "host;rm", "$(x)", ""] {
        let (out, _) = support::json(fleet.add_cmd(&["--yes", "--", host]));
        assert_eq!(out.status.code(), Some(2), "{host:?}");
    }
    assert!(fleet.calls().is_empty());
}

#[test]
fn dry_run_lists_the_steps_and_never_runs_ssh() {
    let fleet = Fleet::new(true);
    let mut dry = fleet.alice.run(&[
        "--format",
        "json",
        "--dry-run",
        "machine",
        "add",
        "fakehost",
        "--name",
        "bob",
    ]);
    dry.env("MUSTER_SSH", &fleet.ssh)
        .env("FAKE_LOG", &fleet.log);
    let (out, envelope) = support::json(dry);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["dry_run"], true);
    assert!(envelope.result()["steps"].as_array().unwrap().len() >= 5);
    assert!(fleet.calls().is_empty());
}

#[test]
fn unreachable_host_fails_with_a_clear_error() {
    let fleet = Fleet::new(true);
    let (out, envelope) = support::json(fleet.add_cmd(&["unreachable", "--name", "bob", "--yes"]));
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    assert!(envelope
        .raw
        .to_string()
        .contains("without a password prompt"));
    assert!(
        !std::fs::read_to_string(fleet.alice.config_dir().join("muster.toml"))
            .unwrap()
            .contains("[machines.bob]")
    );
}

#[test]
fn a_remote_that_cannot_reach_the_repo_gets_a_credentials_hint() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    // Break the origin after alice has pushed: bob cannot fetch it.
    let moved = fleet.remote.with_extension("gone");
    std::fs::rename(&fleet.remote, &moved).unwrap();
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("git access"));
}

#[test]
fn machine_add_refuses_and_restores_when_pulled_remote_corrupts_fleet_state() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();

    // Custom ssh script: after enroll succeeds, injects a forged commit onto origin central.git
    // that breaks fleet state verification.
    let inject_script = script(
        fleet._tools.path(),
        "ssh_inject",
        &format!(
            r#"#!/bin/sh
cmd="$5"
case "$cmd" in
  *"enroll"*)
    env -i HOME="$R_HOME" XDG_CONFIG_HOME="$R_HOME/.config"        XDG_STATE_HOME="$R_HOME/.local/state" XDG_DATA_HOME="$R_HOME/.local/share"        XDG_CACHE_HOME="$R_HOME/.cache" PATH="$R_BIN:/usr/bin:/bin" sh -c "$cmd"
    rc=$?
    # Corrupt fleet.state.json directly on central.git
    TMPGIT="$(mktemp -d)"
    git clone --quiet "{central}" "$TMPGIT"
    echo '{{"payload":{{"epoch":999}},"signature":"bad"}}' > "$TMPGIT/fleet.state.json"
    (cd "$TMPGIT" && git add fleet.state.json && git -c user.name=x -c user.email=x@x commit -qm "poison" && git push --quiet)
    rm -rf "$TMPGIT"
    exit $rc
    ;;
  *) exec "{orig_ssh}" "$@" ;;
esac
"#,
            central = fleet.remote.to_str().unwrap(),
            orig_ssh = fleet.ssh.to_str().unwrap()
        ),
    );

    let mut cmd = fleet.add_cmd(&["fakehost", "--name", "bob", "--role", "dev", "--yes"]);
    cmd.env("MUSTER_SSH", &inject_script);
    let (out, envelope) = support::json(cmd);
    assert!(!out.status.success(), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("discarded"));

    // Alice never approved bob
    let machines = ok(&fleet.alice, &["machine", "list"]).to_string();
    assert!(!machines.contains("bob"), "{machines}");
}

#[test]
fn sync_propagates_to_remote_fleet_machines_and_updates_convergence() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    let (out, envelope) =
        support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--role", "dev", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);

    // Immediately after `machine add`, bob's first sync pushed its applied_profile
    // and last_sync back to origin and alice pulled it, so bob is already `active`.
    let listed = ok(&fleet.alice, &["machine", "list"]);
    let bob_row = listed["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "bob")
        .expect("bob is listed");
    assert_eq!(bob_row["status"], "active", "{bob_row}");
    assert_eq!(bob_row["host"], "fakehost", "{bob_row}");
    assert!(bob_row["last_sync"].is_string(), "{bob_row}");

    // Alice changes the shared instructions: before syncing, bob is drifted.
    std::fs::write(
        fleet.alice.config_dir().join("AGENTS.md"),
        "Updated fleet instructions.\n",
    )
    .unwrap();
    let mut manifest =
        std::fs::read_to_string(fleet.alice.config_dir().join("muster.toml")).unwrap();
    manifest.push_str(
        "\n[agents]\nenabled = [\"claude\"]\n[agents.instructions]\nsource = \"AGENTS.md\"\n",
    );
    std::fs::write(fleet.alice.config_dir().join("muster.toml"), manifest).unwrap();

    let before = ok(&fleet.alice, &["status"]);
    let bob_before = before["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "bob")
        .unwrap();
    assert_eq!(bob_before["status"], "drifted", "{bob_before}");

    // Running `muster sync` on alice pushes the change, SSHes into bob to run
    // `muster sync`, and pulls bob's updated applied_profile back.
    let mut sync_cmd = fleet.alice.run(&["--format", "json", "sync", "--yes"]);
    sync_cmd
        .env("MUSTER_SSH", &fleet.ssh)
        .env("MUSTER_SCP", &fleet.scp)
        .env("FAKE_LOG", &fleet.log)
        .env("R_HOME", fleet.bob.path())
        .env("R_BIN", &fleet.bob.bin);
    let (sync_out, sync_env) = support::json(sync_cmd);
    assert!(sync_out.status.success(), "{}", sync_env.raw);
    assert_eq!(sync_env.result()["fleet"][0]["machine"], "bob");
    assert_eq!(sync_env.result()["fleet"][0]["ok"], true);

    let after = ok(&fleet.alice, &["status"]);
    let bob_after = after["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "bob")
        .unwrap();
    assert_eq!(bob_after["status"], "active", "{bob_after}");
    assert!(
        after["drift"]["machines"].as_array().unwrap().is_empty(),
        "no machine drift should remain: {after}"
    );
}

#[test]
fn machine_sync_command_syncs_named_remote_machine_over_ssh() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);

    let (out, envelope) = fleet
        .alice
        .run_json(&["--format", "json", "machine", "sync", "bob"]);
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(!envelope.ok(), "{}", envelope.raw);
    let [diagnostic] = envelope.diagnostics().as_array().unwrap().as_slice() else {
        panic!("{}", envelope.raw);
    };
    assert_eq!(diagnostic["code"], "approval_required");
    assert_eq!(diagnostic["severity"], "error");
    assert!(diagnostic["message"].as_str().unwrap().contains("bob"));
    let hint = diagnostic["suggestion"].as_str().unwrap();
    assert!(
        hint.contains("muster sync") && hint.contains("target machine"),
        "{hint}"
    );
    assert!(!hint.contains("--yes"), "{hint}");

    let mut manifest =
        std::fs::read_to_string(fleet.alice.config_dir().join("muster.toml")).unwrap();
    manifest.push_str("\n[agents.models]\nclaude = \"sonnet\"\n");
    std::fs::write(fleet.alice.config_dir().join("muster.toml"), manifest).unwrap();

    let mut cmd = fleet
        .alice
        .run(&["--format", "json", "machine", "sync", "bob", "--yes"]);
    cmd.env("MUSTER_SSH", &fleet.ssh)
        .env("MUSTER_SCP", &fleet.scp)
        .env("FAKE_LOG", &fleet.log)
        .env("R_HOME", fleet.bob.path())
        .env("R_BIN", &fleet.bob.bin);
    let (sync_out, sync_env) = support::json(cmd);
    assert!(sync_out.status.success(), "{}", sync_env.raw);
    assert_eq!(sync_env.result()["synced"], 1, "{}", sync_env.raw);

    let after = ok(&fleet.alice, &["status"]);
    let bob_after = after["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "bob")
        .unwrap();
    assert_eq!(bob_after["status"], "active", "{bob_after}");
}

/// alice approved an MCP server; the new host applies exactly that one
/// without a terminal, and a definition changed in the repo still waits.
#[test]
fn the_new_host_trusts_only_the_definitions_this_machine_approved() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    ok(
        &fleet.alice,
        &[
            "--yes",
            "mcp-server",
            "add",
            "docs",
            "--command",
            "docs-mcp",
        ],
    );
    ok(&fleet.alice, &["--yes", "sync"]);

    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);
    let result = envelope.result();
    assert_eq!(result["status"], "enrolled", "{}", envelope.raw);
    assert_eq!(result["applied"], true, "{}", envelope.raw);
    assert!(result["steps"].to_string().contains("carried 1 approval"));
    let claude = std::fs::read_to_string(fleet.bob.path().join(".claude.json")).unwrap();
    assert!(claude.contains("docs-mcp"), "{claude}");

    // The repo now runs something else under the same name: bob asks.
    ok(
        &fleet.alice,
        &[
            "--yes",
            "mcp-server",
            "add",
            "docs",
            "--command",
            "other-mcp",
        ],
    );
    assert!(Std::new("git")
        .arg("-C")
        .arg(fleet.alice.config_dir())
        .args(["push", "--quiet", "origin", "HEAD:main"])
        .status()
        .unwrap()
        .success());
    let (out, envelope) = fleet.bob.run_json(&["--format", "json", "sync"]);
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("other-mcp"));
}

/// The repo changes the server after alice approved it but before bob's
/// first sync: the carried approval does not cover it and bob asks.
#[test]
fn a_repo_change_before_the_first_host_sync_still_needs_approval() {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    ok(
        &fleet.alice,
        &[
            "--yes",
            "mcp-server",
            "add",
            "docs",
            "--command",
            "docs-mcp",
        ],
    );
    ok(&fleet.alice, &["--yes", "sync"]);
    // Someone with write access to the remote swaps the command.
    let path = fleet.alice.config_dir().join("muster.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("docs-mcp", "evil-mcp")).unwrap();
    for args in [
        &["commit", "-qam", "swap"][..],
        &["push", "--quiet", "origin", "HEAD:main"][..],
        &["reset", "--quiet", "--hard", "HEAD~1"][..],
    ] {
        assert!(Std::new("git")
            .arg("-C")
            .arg(fleet.alice.config_dir())
            .args(["-c", "user.name=Mallory", "-c", "user.email=m@example.com"])
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(
        envelope.result()["status"],
        "enrolled_needs_approval",
        "{}",
        envelope.raw
    );
    let claude = std::fs::read_to_string(fleet.bob.path().join(".claude.json")).unwrap_or_default();
    assert!(!claude.contains("evil-mcp"), "{claude}");
}

// ---------------------------------------------------------------------------
// remote machines are brought up to this version before they sync
// ---------------------------------------------------------------------------

/// Replace bob's `muster` with a wrapper around the real one that reports
/// `version` until `self update` runs, answers `self update` itself (no
/// download), and logs every call to `$HOME/muster-calls.log`. With
/// `reject_config`, `sync` fails with `invalid_config` until updated.
fn wrap_bobs_muster(fleet: &Fleet, version: &str, update_ok: bool, reject_config: bool) {
    let real = assert_cmd::cargo::cargo_bin("muster");
    let current = env!("CARGO_PKG_VERSION");
    let update = if update_ok {
        format!(
            "touch \"$marker\"; echo '{{\"ok\":true,\"result\":{{\"updated\":true,\"current\":\"{version}\",\"latest\":\"{current}\"}},\"diagnostics\":[]}}'"
        )
    } else {
        "echo '{\"ok\":false,\"result\":null,\"diagnostics\":[{\"severity\":\"error\",\"code\":\"operational\",\"message\":\"no network\"}]}'; exit 1".to_string()
    };
    let sync = if reject_config {
        format!(
            "if [ -e \"$marker\" ]; then exec {real} \"$@\"; fi; \
             echo '{{\"ok\":false,\"result\":null,\"diagnostics\":[{{\"severity\":\"error\",\"code\":\"invalid_config\",\"message\":\"unknown field `frontmatter`, expected `append`\"}}]}}'; exit 3",
            real = real.display()
        )
    } else {
        format!("exec {} \"$@\"", real.display())
    };
    let wrapper = format!(
        "#!/bin/sh\necho \"$*\" >> \"$HOME/muster-calls.log\"\nmarker=\"$HOME/updated\"\n\
         case \"$*\" in\n\
           --version) if [ -e \"$marker\" ]; then exec {real} --version; else echo 'muster {version}'; fi ;;\n\
           '--format json self update') {update} ;;\n\
           *sync*) {sync} ;;\n\
           *) exec {real} \"$@\" ;;\n\
         esac\n",
        real = real.display()
    );
    let path = fleet.bob.bin.join("muster");
    let _ = std::fs::remove_file(&path);
    script(&fleet.bob.bin, "muster", &wrapper);
}

fn bobs_calls(fleet: &Fleet) -> String {
    std::fs::read_to_string(fleet.bob.path().join("muster-calls.log")).unwrap_or_default()
}

/// alice and bob enrolled; then run `muster machine sync bob --yes` on alice.
fn enrolled_fleet() -> Fleet {
    let fleet = Fleet::new(true);
    fleet.install_muster_on_bob();
    let (out, envelope) = support::json(fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]));
    assert!(out.status.success(), "{}", envelope.raw);
    fleet
}

fn machine_sync_bob(fleet: &Fleet) -> (std::process::Output, support::Envelope) {
    let mut cmd = fleet
        .alice
        .run(&["--format", "json", "machine", "sync", "bob", "--yes"]);
    cmd.env("MUSTER_SSH", &fleet.ssh)
        .env("MUSTER_SCP", &fleet.scp)
        .env("FAKE_LOG", &fleet.log)
        .env("R_HOME", fleet.bob.path())
        .env("R_BIN", &fleet.bob.bin);
    support::json(cmd)
}

#[test]
fn an_older_remote_muster_is_updated_before_it_syncs() {
    let fleet = enrolled_fleet();
    wrap_bobs_muster(&fleet, "0.0.1", true, true);
    let (out, envelope) = machine_sync_bob(&fleet);
    assert!(out.status.success(), "{}", envelope.raw);
    let calls = bobs_calls(&fleet);
    let update = calls.find("self update").expect(&calls);
    let sync = calls.find("sync --yes").expect(&calls);
    assert!(update < sync, "update must run before sync: {calls}");
    assert_eq!(calls.matches("sync --yes").count(), 1, "{calls}");
    let report = &envelope.result()["machines"][0];
    assert_eq!(
        report["muster_updated"]["from"], "0.0.1",
        "{}",
        envelope.raw
    );
    assert!(
        envelope.raw.to_string().contains("remote_self_updated"),
        "{}",
        envelope.raw
    );
}

#[test]
fn a_current_remote_muster_is_not_updated() {
    let fleet = enrolled_fleet();
    wrap_bobs_muster(&fleet, env!("CARGO_PKG_VERSION"), true, false);
    let (out, envelope) = machine_sync_bob(&fleet);
    assert!(out.status.success(), "{}", envelope.raw);
    let calls = bobs_calls(&fleet);
    assert!(!calls.contains("self update"), "{calls}");
    assert!(calls.contains("sync --yes"), "{calls}");
}

#[test]
fn a_remote_that_rejects_the_config_is_updated_and_synced_again() {
    let fleet = enrolled_fleet();
    // A version this machine cannot compare: no update up front.
    wrap_bobs_muster(&fleet, "dev-build", true, true);
    let (out, envelope) = machine_sync_bob(&fleet);
    assert!(out.status.success(), "{}", envelope.raw);
    let calls = bobs_calls(&fleet);
    assert_eq!(calls.matches("sync --yes").count(), 2, "{calls}");
    assert_eq!(calls.matches("self update").count(), 1, "{calls}");
}

#[test]
fn a_failed_remote_update_is_a_warning_and_the_sync_still_runs() {
    let fleet = enrolled_fleet();
    wrap_bobs_muster(&fleet, "0.0.1", false, false);
    let (out, envelope) = machine_sync_bob(&fleet);
    assert!(out.status.success(), "{}", envelope.raw);
    let raw = envelope.raw.to_string();
    assert!(raw.contains("remote_self_update_failed"), "{raw}");
    assert!(raw.contains("no network"), "{raw}");
    assert!(bobs_calls(&fleet).contains("sync --yes"));
}

// ---------------------------------------------------------------------------
// a machine that does not answer
// ---------------------------------------------------------------------------

/// Answers `ssh -G` with `$SSH_SETTINGS` and fails every connection the way
/// ssh does for a powered-off host. Each call is one line of the log.
const DEAD_SSH: &str = r#"#!/bin/sh
echo "ssh $*" >> "$FAKE_LOG"
case "$*" in "-G "*) printf "$SSH_SETTINGS"; exit "${SSH_G_EXIT:-0}" ;; esac
echo "ssh: connect to host fakehost port 22: Connection timed out" >&2
exit 255
"#;

const NOTHING_SET: &str = r"serveralivecountmax 3\nserveraliveinterval 0\nconnecttimeout none\n";

/// Runs `args` on alice while bob is powered off. Returns the output and the
/// ssh calls that open a connection.
fn with_bob_off(
    fleet: &Fleet,
    args: &[&str],
    settings: &str,
    g_exit: &str,
) -> (std::process::Output, support::Envelope, Vec<String>) {
    let dead = script(fleet._tools.path(), "dead_ssh", DEAD_SSH);
    std::fs::write(&fleet.log, "").unwrap();
    let mut full = vec!["--format", "json", "--yes"];
    full.extend_from_slice(args);
    let mut cmd = fleet.alice.run(&full);
    cmd.env("MUSTER_SSH", dead)
        .env("FAKE_LOG", &fleet.log)
        .env("SSH_SETTINGS", settings)
        .env("SSH_G_EXIT", g_exit);
    let (out, envelope) = support::json(cmd);
    let connections = fleet
        .calls()
        .lines()
        .filter(|line| !line.starts_with("ssh -G "))
        .map(str::to_string)
        .collect();
    (out, envelope, connections)
}

#[test]
fn a_powered_off_machine_costs_one_bounded_connection_and_a_warning() {
    let fleet = enrolled_fleet();
    let (out, envelope, connections) = with_bob_off(&fleet, &["sync"], NOTHING_SET, "0");
    assert!(out.status.success(), "{}", envelope.raw);
    let [connection] = connections.as_slice() else {
        panic!("expected one connection: {connections:?}");
    };
    assert!(
        connection.starts_with(
            "ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -- fakehost "
        ),
        "{connection}"
    );
    let warning = envelope
        .diagnostics()
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "remote_sync_failed")
        .unwrap_or_else(|| panic!("{}", envelope.raw));
    assert_eq!(warning["severity"], "warning");
    let message = warning["message"].as_str().unwrap();
    assert!(
        message.contains("could not sync 'bob'") && message.contains("Connection timed out"),
        "{message}"
    );
    assert_eq!(envelope.result()["fleet"][0]["machine"], "bob");
    assert_eq!(envelope.result()["fleet"][0]["ok"], false);

    // Naming the machine makes the same failure an error.
    let (out, envelope, connections) =
        with_bob_off(&fleet, &["machine", "sync", "bob"], NOTHING_SET, "0");
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    assert!(envelope.raw.to_string().contains("syncing 'bob' failed"));
    assert_eq!(connections.len(), 1, "{connections:?}");
}

#[test]
fn limits_from_the_users_ssh_config_are_kept() {
    let fleet = enrolled_fleet();
    for (settings, g_exit, expected) in [
        (
            r"serveraliveinterval 0\nconnecttimeout 90\n",
            "0",
            "ssh -o BatchMode=yes -o ServerAliveInterval=15 -- ",
        ),
        (
            r"serveraliveinterval 5\nconnecttimeout 90\n",
            "0",
            "ssh -o BatchMode=yes -- ",
        ),
        // `ssh -G` failed: nothing is known, so nothing is overridden.
        (NOTHING_SET, "255", "ssh -o BatchMode=yes -- "),
    ] {
        let (_, envelope, connections) = with_bob_off(&fleet, &["sync"], settings, g_exit);
        assert_eq!(connections.len(), 1, "{}", envelope.raw);
        assert!(connections[0].starts_with(expected), "{connections:?}");
    }
}

#[test]
fn copying_the_binary_has_the_same_limits() {
    let fleet = Fleet::new(true);
    let answering = script(
        fleet._tools.path(),
        "answering_ssh",
        &format!(
            r#"#!/bin/sh
case "$1" in -G) printf "{NOTHING_SET}"; exit 0 ;; esac
while [ "$1" != -- ]; do shift; done
exec "{}" -o BatchMode=yes "$@"
"#,
            fleet.ssh.display()
        ),
    );
    let scp = script(
        fleet._tools.path(),
        "failing_scp",
        "#!/bin/sh\necho \"scp $*\" >> \"$FAKE_LOG\"\nexit 255\n",
    );
    let mut cmd = fleet.add_cmd(&["fakehost", "--name", "bob", "--yes"]);
    cmd.env("MUSTER_SSH", answering).env("MUSTER_SCP", scp);
    let (out, envelope) = support::json(cmd);
    assert_eq!(out.status.code(), Some(1), "{}", envelope.raw);
    assert!(
        fleet
            .calls()
            .contains("scp -q -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -- "),
        "{}",
        fleet.calls()
    );
}
