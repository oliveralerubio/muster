//! A fleet of simulated machines sharing one config repository, driven
//! through Muster's real command handlers ([`muster::dispatch::execute`],
//! the same entry point as the CLI) on top of the in-memory filesystem and
//! git of `muster::platform`.
//!
//! Every machine has its own home directory (`/home/<name>`), state
//! directory, age identity and signing key; they share the remote
//! `mem://fleet`. One fleet exists at a time: the filesystem and git store
//! are per thread, so [`Fleet::new`] starts from a clean slate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use muster::context::{Context, Globals};
use muster::output::Format;
use muster::platform::{env, fs, memgit};
use muster::registry::{CommandSpec, Params};
use muster::secrets::SecretValue;
use serde_json::{json, Value};

/// URL of the shared fleet remote.
pub const REMOTE: &str = "mem://fleet";
const BRANCH: &str = "main";
/// The fleet owner, the one admin of the TLA+ model (`Admins`).
pub const ADMIN: &str = "owner";

/// An error from the demo API itself (unknown machine, wrong order), as
/// opposed to a command that ran and failed (returned as an envelope with
/// `ok: false`).
#[derive(Debug)]
pub struct DemoError(pub String);

impl std::fmt::Display for DemoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

type Result<T> = std::result::Result<T, DemoError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(DemoError(message.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Admin,
    Member,
}

/// The state of `formal/team_revocation.tla` (its six variables).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelState {
    pub enrolled: BTreeSet<String>,
    pub revoked: BTreeSet<String>,
    pub requests: BTreeSet<String>,
    pub approvals: BTreeMap<String, BTreeSet<String>>,
    pub active_admins: BTreeSet<String>,
    pub vault_readers: BTreeSet<String>,
}

impl ModelState {
    pub fn to_json(&self) -> Value {
        json!({
            "enrolled": self.enrolled,
            "revoked": self.revoked,
            "requests": self.requests,
            "approvals": self.approvals,
            "activeAdmins": self.active_admins,
            "vaultReaders": self.vault_readers,
        })
    }
}

/// One step of the recorded trace: a TLA+ action and the state after it.
#[derive(Debug, Clone)]
pub struct Step {
    /// `Init`, `Enroll`, `Approve`, `Admit`, `Revoke` or `Stutter`.
    pub action: &'static str,
    pub machine: Option<String>,
    pub admin: Option<String>,
    /// The demo call that produced it.
    pub call: String,
    pub state: ModelState,
}

pub struct Fleet {
    machines: BTreeMap<String, Role>,
    /// Admin approvals recorded per machine (the model's `approvals`).
    approvals: BTreeMap<String, BTreeSet<String>>,
    trace: Vec<Step>,
}

fn home(name: &str) -> PathBuf {
    PathBuf::from("/home").join(name)
}

fn enter(name: &str) {
    let home = home(name);
    let at = |rel: &str| home.join(rel).display().to_string();
    env::set_vars([
        ("HOME".to_owned(), home.display().to_string()),
        ("XDG_CONFIG_HOME".to_owned(), at(".config")),
        ("XDG_STATE_HOME".to_owned(), at(".local/state")),
        ("XDG_DATA_HOME".to_owned(), at(".local/share")),
        ("XDG_CACHE_HOME".to_owned(), at(".cache")),
        // The demo has no network: skip `sync`'s adapter definitions check.
        (
            "MUSTER_ADAPTER_DEFINITIONS_UPDATE".to_owned(),
            "off".to_owned(),
        ),
    ]);
}

fn config_dir(name: &str) -> PathBuf {
    home(name).join(".config/muster")
}

fn state_dir(name: &str) -> PathBuf {
    home(name).join(".local/state/muster")
}

fn globals() -> Globals {
    Globals {
        format: Some(Format::Json),
        yes: true,
        ..Globals::default()
    }
}

#[cfg(feature = "all-commands")]
fn spec(name: &str) -> Result<&'static CommandSpec> {
    muster::registry::find(name).ok_or_else(|| DemoError(format!("unknown command {name}")))
}

/// Without `all-commands`, only the commands the demo runs are linked (the
/// full registry pulls in every handler), which shrinks the module.
#[cfg(not(feature = "all-commands"))]
fn spec(name: &str) -> Result<&'static CommandSpec> {
    use muster::commands::{agents, approve, init, join, revoke, secret, sync, trust};
    static DEMO: &[CommandSpec] = &[
        agents::APPLY_SPEC,
        approve::SPEC,
        init::SPEC,
        join::SPEC,
        revoke::SPEC,
        secret::ADD,
        secret::GET,
        sync::SPEC,
        trust::SHOW,
    ];
    DEMO.iter()
        .find(|c| c.name == name)
        .ok_or_else(|| DemoError(format!("unknown command {name}")))
}

/// Runs one Muster command on machine `name`, like `muster <command> --yes
/// --format json` there. Returns the JSON envelope.
pub fn run(name: &str, command: &str, params: &Params) -> Result<Value> {
    enter(name);
    let (envelope, _code) = muster::dispatch::execute(spec(command)?, globals(), params, false);
    serde_json::to_value(&envelope).map_err(|e| DemoError(e.to_string()))
}

fn params(pairs: &[(&str, Value)]) -> Params {
    let mut p = Params::default();
    for (k, v) in pairs {
        p.set(*k, v.clone());
    }
    p
}

fn ok(envelope: &Value) -> bool {
    envelope["ok"] == true
}

fn require_ok(what: &str, envelope: Value) -> Result<Value> {
    if ok(&envelope) {
        Ok(envelope)
    } else {
        let message = envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
            .and_then(|d| d["message"].as_str())
            .unwrap_or("failed")
            .to_owned();
        fail(format!("{what}: {message}"))
    }
}

/// Files an adapter would write on a machine, per adapter.
pub fn rendered_files(name: &str) -> Result<Value> {
    enter(name);
    let mut ctx = Context::new(globals()).map_err(|e| DemoError(e.to_string()))?;
    let plan = muster::engine::plan(
        &mut ctx,
        &muster::engine::Options {
            target: muster::engine::Target::Global,
            agent: None,
        },
    )
    .map_err(|e| DemoError(e.to_string()))?;
    let home = home(name);
    let mut by_agent: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for (agents, path, after) in plan.rendered() {
        let Some(content) = after else { continue };
        let shown = match path.strip_prefix(&home) {
            Ok(rel) => format!("~/{}", rel.display()),
            Err(_) => path.display().to_string(),
        };
        for agent in agents {
            by_agent
                .entry(agent)
                .or_default()
                .push(json!({"path": shown, "content": content}));
        }
    }
    Ok(Value::Array(
        by_agent
            .into_iter()
            .map(|(id, files)| {
                let name = muster::adapters::find(id).map_or(id, |a| a.name);
                json!({"id": id, "name": name, "files": files})
            })
            .collect(),
    ))
}

/// Every file under `dir`, keyed by path relative to it.
pub fn files_under(dir: &Path) -> BTreeMap<String, String> {
    fs::snapshot(dir)
        .into_iter()
        .map(|(rel, bytes)| {
            (
                rel.display().to_string(),
                String::from_utf8_lossy(&bytes).into_owned(),
            )
        })
        .collect()
}

fn write_files(root: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    for (rel, content) in files {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return fail(format!("'{rel}' must be a relative path"));
        }
        let path = root.join(rel_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| DemoError(e.to_string()))?;
        }
        fs::write(&path, content).map_err(|e| DemoError(e.to_string()))?;
    }
    Ok(())
}

/// `muster agents apply` on a throwaway machine whose config repo holds
/// exactly `files` (e.g. `muster.toml`, `AGENTS.md`, `skills/x/SKILL.md`).
/// Returns the envelope and every file the adapters wrote, by path under
/// the home directory. Leaves any fleet untouched.
pub fn render_config(files: &BTreeMap<String, String>) -> Result<Value> {
    const NAME: &str = "render";
    let home = home(NAME);
    let _ = fs::remove_dir_all(&home);
    write_files(&config_dir(NAME), files)?;
    fs::create_dir_all(home.join(".local/state")).map_err(|e| DemoError(e.to_string()))?;
    let envelope = run(NAME, "agents.apply", &Params::default())?;
    let written: BTreeMap<String, String> = files_under(&home)
        .into_iter()
        .filter(|(rel, _)| !rel.starts_with(".config/muster/") && !rel.starts_with(".local/state/"))
        .collect();
    let _ = fs::remove_dir_all(&home);
    Ok(json!({"envelope": envelope, "files": written}))
}

impl Fleet {
    /// Every file in machine `name`'s home directory (config repo, state
    /// directory with its identity and pins, rendered agent files), keyed by
    /// path relative to the home.
    pub fn export_home(&self, name: &str) -> Result<BTreeMap<String, String>> {
        self.known(name)?;
        Ok(files_under(&home(name)))
    }

    /// Adds a machine whose home directory holds exactly `files` (as
    /// [`Fleet::export_home`] returns them, e.g. copied from a native
    /// machine). Its config repo becomes a git repository with one commit of
    /// those files. It is not part of the fleet's remote.
    pub fn import_home(&mut self, name: &str, files: &BTreeMap<String, String>) -> Result<()> {
        muster::machine::validate_name(name).map_err(|e| DemoError(e.to_string()))?;
        if self.machines.contains_key(name) {
            return fail(format!("machine '{name}' already exists"));
        }
        let home = home(name);
        write_files(&home, files)?;
        let config = config_dir(name);
        if fs::exists(&config).unwrap_or(false) {
            let _ = fs::remove_dir_all(config.join(".git"));
            for args in [
                &["init", "--quiet", "--initial-branch=main"][..],
                &["add", "-A"],
                &[
                    "-c",
                    "user.name=Muster",
                    "-c",
                    "user.email=muster@localhost",
                    "commit",
                    "--quiet",
                    "-m",
                    "import",
                ],
            ] {
                let out = memgit::run(&config, args);
                if !out.status.success() {
                    return fail(format!(
                        "git {}: {}",
                        args[0],
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
        }
        self.machines.insert(name.to_owned(), Role::Member);
        Ok(())
    }

    /// A new fleet whose first machine `admin` runs `muster init` and
    /// publishes the repo to the shared remote.
    pub fn new(admin: &str) -> Result<Self> {
        muster::machine::validate_name(admin).map_err(|e| DemoError(e.to_string()))?;
        fs::reset();
        memgit::reset();
        let mut fleet = Self {
            machines: BTreeMap::new(),
            approvals: BTreeMap::new(),
            trace: Vec::new(),
        };
        fleet.record("Init", None, None, "new");
        fs::create_dir_all(home(admin).join(".config")).map_err(|e| DemoError(e.to_string()))?;
        require_ok(
            "init",
            run(admin, "init", &params(&[("machine", json!(admin))]))?,
        )?;
        require_ok(
            "publish",
            run(admin, "sync", &params(&[("remote", json!(REMOTE))]))?,
        )?;
        fleet.machines.insert(admin.to_owned(), Role::Admin);
        // `init` admits its own machine in one step: the model's enrollment
        // request, approval and admission happen atomically.
        fleet
            .approvals
            .entry(admin.to_owned())
            .or_default()
            .insert(ADMIN.to_owned());
        fleet.record_admission(admin, "new");
        Ok(fleet)
    }

    fn admin(&self) -> Result<String> {
        self.machines
            .iter()
            .find(|(n, r)| **r == Role::Admin && self.is_member(n))
            .map(|(n, _)| n.clone())
            .ok_or_else(|| DemoError("the fleet has no admin machine left".into()))
    }

    fn is_member(&self, name: &str) -> bool {
        self.current().enrolled.contains(name)
    }

    fn known(&self, name: &str) -> Result<()> {
        if self.machines.contains_key(name) {
            Ok(())
        } else {
            fail(format!("no machine named '{name}' in this fleet"))
        }
    }

    /// The fleet signer fingerprint, as `muster trust show` prints it.
    fn signer(&self) -> Result<String> {
        let shown = require_ok(
            "trust show",
            run(&self.admin()?, "trust.show", &Params::default())?,
        )?;
        shown["result"]["fleet_state"]["signer_fingerprint"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| DemoError("no fleet signer".into()))
    }

    /// A new machine joins: `muster join` on it (enrollment request, pinned
    /// signer), `muster approve` on the admin, then `muster sync` on it.
    pub fn add_machine(&mut self, name: &str) -> Result<Value> {
        muster::machine::validate_name(name).map_err(|e| DemoError(e.to_string()))?;
        if self.machines.contains_key(name) {
            return fail(format!("machine '{name}' already exists"));
        }
        let admin = self.admin()?;
        let signer = self.signer()?;
        fs::create_dir_all(home(name).join(".config")).map_err(|e| DemoError(e.to_string()))?;
        let joined = run(
            name,
            "join",
            &params(&[
                ("remote", json!(REMOTE)),
                ("name", json!(name)),
                ("expect-signer", json!(signer)),
            ]),
        )?;
        let joined = require_ok("join", joined)?;
        self.machines.insert(name.to_owned(), Role::Member);
        let call = format!("add_machine({name})");
        self.record("Enroll", Some(name), None, &call);
        let approved = require_ok(
            "approve",
            run(&admin, "approve", &params(&[("name", json!(name))]))?,
        )?;
        self.approvals
            .entry(name.to_owned())
            .or_default()
            .insert(ADMIN.to_owned());
        self.record_admission(name, &call);
        let synced = require_ok("sync", run(name, "sync", &Params::default())?)?;
        Ok(json!({"join": joined, "approve": approved, "sync": synced}))
    }

    /// Writes `content` to `path` (relative to the config repo, e.g.
    /// `AGENTS.md` or `skills/review/SKILL.md`) on machine `name`, then runs
    /// `muster sync` there, which commits and pushes it.
    pub fn write_file(&mut self, name: &str, path: &str, content: &str) -> Result<Value> {
        self.known(name)?;
        let rel = Path::new(path);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return fail(format!(
                "'{path}' must be a relative path inside the config repo"
            ));
        }
        let full = config_dir(name).join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(|e| DemoError(e.to_string()))?;
        }
        fs::write(&full, content).map_err(|e| DemoError(e.to_string()))?;
        let synced = run(name, "sync", &Params::default())?;
        self.record_stutter(&format!("write_file({name}, {path})"));
        Ok(synced)
    }

    /// Reads a file of machine `name`'s config repo (`None`: absent).
    pub fn read_file(&self, name: &str, path: &str) -> Result<Option<String>> {
        self.known(name)?;
        Ok(fs::read_to_string(config_dir(name).join(path)).ok())
    }

    /// `muster sync` on machine `name`: pull, verify, render every enabled
    /// adapter through the engine and apply. Returns the envelope and, per
    /// adapter, the files it writes (`{path, content}`, path under `~`).
    pub fn sync(&mut self, name: &str) -> Result<Value> {
        self.known(name)?;
        let envelope = run(name, "sync", &Params::default())?;
        let adapters = if ok(&envelope) {
            rendered_files(name)?
        } else {
            json!([])
        };
        self.record_stutter(&format!("sync({name})"));
        Ok(json!({"envelope": envelope, "adapters": adapters}))
    }

    /// `muster secret add <group>/<name>` with `value` on machine `name`
    /// (encrypted to the group's current readers), then `muster sync` to
    /// publish it.
    pub fn set_secret(&mut self, name: &str, path: &str, value: &str) -> Result<Value> {
        self.known(name)?;
        let mut p = params(&[("path", json!(path)), ("value-stdin", json!(true))]);
        p.set_secret(SecretValue::new(value.to_owned()));
        let added = run(name, "secret.add", &p)?;
        if !ok(&added) {
            return Ok(added);
        }
        let synced = run(name, "sync", &Params::default())?;
        self.record_stutter(&format!("set_secret({name}, {path})"));
        Ok(json!({"add": added, "sync": synced}))
    }

    /// `muster secret get <reference> --reveal` on machine `name`, with
    /// whatever vault that machine has checked out (sync first to see the
    /// fleet's latest). The envelope carries the value or the real error.
    pub fn get_secret(&mut self, name: &str, reference: &str) -> Result<Value> {
        self.known(name)?;
        run(
            name,
            "secret.get",
            &params(&[("reference", json!(reference)), ("reveal", json!(true))]),
        )
    }

    /// `muster revoke <target>` on the admin machine (after a sync so it
    /// revokes on top of the fleet's latest state): re-encrypts every group
    /// the target could read without it and publishes the revocation.
    pub fn revoke(&mut self, target: &str) -> Result<Value> {
        self.known(target)?;
        let admin = self.admin()?;
        if admin == target {
            return fail("the admin cannot revoke its own machine in this demo");
        }
        require_ok("sync", run(&admin, "sync", &Params::default())?)?;
        let revoked = run(&admin, "revoke", &params(&[("name", json!(target))]))?;
        if ok(&revoked) {
            self.record("Revoke", Some(target), None, &format!("revoke({target})"));
        }
        Ok(revoked)
    }

    /// Machines and their status: `member`, `pending` or `revoked`, with
    /// their age recipient.
    pub fn machines(&self) -> Value {
        let state = self.current();
        Value::Array(
            self.machines
                .iter()
                .map(|(name, role)| {
                    let status = if state.revoked.contains(name) {
                        "revoked"
                    } else if state.enrolled.contains(name) {
                        "member"
                    } else {
                        "pending"
                    };
                    let recipient = muster::identity::Identity::load(&state_dir(name))
                        .map(|id| id.recipient())
                        .ok();
                    json!({
                        "name": name,
                        "admin": *role == Role::Admin,
                        "status": status,
                        "recipient": recipient,
                        "reads_vault": state.vault_readers.contains(name),
                    })
                })
                .collect(),
        )
    }

    /// The revocation state now (the variables of the TLA+ model).
    pub fn state(&self) -> Value {
        self.current().to_json()
    }

    /// Every recorded step.
    pub fn trace(&self) -> &[Step] {
        &self.trace
    }

    pub fn trace_json(&self) -> Value {
        Value::Array(
            self.trace
                .iter()
                .map(|s| {
                    json!({
                        "action": s.action,
                        "machine": s.machine,
                        "admin": s.admin,
                        "call": s.call,
                        "state": s.state.to_json(),
                    })
                })
                .collect(),
        )
    }

    fn record(
        &mut self,
        action: &'static str,
        machine: Option<&str>,
        admin: Option<&str>,
        call: &str,
    ) {
        let state = self.current();
        self.trace.push(Step {
            action,
            machine: machine.map(str::to_owned),
            admin: admin.map(str::to_owned),
            call: call.to_owned(),
            state,
        });
    }

    /// `approve` (or `init`) admits a machine in one commit; the model takes
    /// two steps: the admin's approval, then the quorum admission.
    fn record_admission(&mut self, name: &str, call: &str) {
        let after = self.current();
        let mut between = self
            .trace
            .last()
            .map(|s| s.state.clone())
            .unwrap_or_default();
        if !between.requests.contains(name) {
            // `init`: its request never reaches the repo.
            between.requests.insert(name.to_owned());
            self.trace.push(Step {
                action: "Enroll",
                machine: Some(name.to_owned()),
                admin: None,
                call: call.to_owned(),
                state: between.clone(),
            });
        }
        between.approvals = after.approvals.clone();
        self.trace.push(Step {
            action: "Approve",
            machine: Some(name.to_owned()),
            admin: Some(ADMIN.to_owned()),
            call: call.to_owned(),
            state: between,
        });
        self.trace.push(Step {
            action: "Admit",
            machine: Some(name.to_owned()),
            admin: None,
            call: call.to_owned(),
            state: after,
        });
    }

    fn record_stutter(&mut self, call: &str) {
        self.record("Stutter", None, None, call);
    }

    /// The model state read from the fleet remote's current commit, plus the
    /// approvals recorded by this demo:
    /// - `enrolled`: `[machines.*]` in `muster.toml`;
    /// - `revoked`: machines whose recipient is in `revoked_recipients`;
    /// - `requests`: pending `enroll/*.toml` requests;
    /// - `vaultReaders`: machines whose own age identity decrypts every
    ///   vault group (with no group yet: the recipients a new group gets).
    fn current(&self) -> ModelState {
        let tree = memgit::remote_tree(REMOTE, BRANCH);
        let view = PathBuf::from("/fleet-view");
        let _ = fs::remove_dir_all(&view);
        for (rel, bytes) in &tree {
            let path = view.join(rel);
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&path, bytes);
        }
        let mut state = ModelState {
            active_admins: BTreeSet::from([ADMIN.to_owned()]),
            approvals: self.approvals.clone(),
            ..ModelState::default()
        };
        let Ok(manifest) = muster::manifest::Manifest::load(&view) else {
            return state;
        };
        let recipients: BTreeMap<&str, String> = self
            .machines
            .keys()
            .filter_map(|n| {
                muster::identity::Identity::load(&state_dir(n))
                    .ok()
                    .map(|id| (n.as_str(), id.recipient()))
            })
            .collect();
        state.enrolled = manifest.machines.keys().cloned().collect();
        state.revoked = recipients
            .iter()
            .filter(|(_, r)| manifest.revoked_recipients.contains(r))
            .map(|(n, _)| (*n).to_owned())
            .collect();
        state.requests = muster::fleet::EnrollmentRequest::pending(&view)
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.name)
            .collect();
        let vault = muster::vault::Vault::open(&view).ok();
        let groups = vault
            .as_ref()
            .and_then(|v| v.groups().ok())
            .unwrap_or_default();
        for name in self.machines.keys() {
            let reads = if groups.is_empty() {
                recipients.get(name.as_str()).is_some_and(|r| {
                    muster::team::group_recipients(&manifest, "default").contains(r)
                })
            } else {
                let Ok(id) = muster::identity::Identity::load(&state_dir(name)) else {
                    continue;
                };
                let vault = vault.as_ref().expect("groups imply a vault");
                groups.iter().all(|g| vault.group_view(g, &id).is_ok())
            };
            if reads {
                state.vault_readers.insert(name.clone());
            }
        }
        let _ = fs::remove_dir_all(&view);
        state
    }
}
