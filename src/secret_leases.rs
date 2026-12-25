//! Local, reference-only human approvals. The lock covers policy checks,
//! mutations and audited reveals so a completed revoke blocks subsequent use.
//!
//! Using an approval shares the lock, for as long as the secret takes to read,
//! so approved reads run side by side. Changing the file takes it exclusively
//! and therefore waits for the reads in progress. Nobody upgrades a lock in
//! place: release, lock again, check again. Listing takes no lock, because the
//! file is only ever replaced whole, unless an expired lease has to leave it.
use crate::platform::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::audit;
use crate::commands::secret::shell_quote;
use crate::context::Context;
use crate::errors::MusterError;
use crate::manifest::{Manifest, SecretApproval, SecretPolicy};

pub const FILE: &str = "secret-leases.json";
const LOCK_FILE: &str = "secret-leases.lock";
const GATE_FILE: &str = "secret-leases.gate";

/// Positive whole seconds, minutes or hours, capped at one day.
pub fn parse_ttl(raw: &str) -> Result<i64, MusterError> {
    let seconds = raw
        .strip_suffix('s')
        .map(|s| (s, 1))
        .or_else(|| raw.strip_suffix('m').map(|s| (s, 60)))
        .or_else(|| raw.strip_suffix('h').map(|s| (s, 3600)))
        .and_then(|(s, unit)| s.parse::<i64>().ok()?.checked_mul(unit))
        .filter(|s| (1..=86400).contains(s));
    seconds.ok_or_else(|| {
        MusterError::Usage("TTL must be a positive duration such as 15m or 1h, at most 24h".into())
    })
}

pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}
fn id() -> String {
    format!(
        "{:x}-{:x}",
        time::OffsetDateTime::now_utc().unix_timestamp_nanos(),
        crate::platform::process::id()
    )
}
fn io(e: impl std::fmt::Display) -> MusterError {
    MusterError::Operational(format!("secret leases: {e}"))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub reference: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub requested_at: i64,
    pub source: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub reference: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub granted_at: i64,
    pub expires_at: i64,
    pub granted_by: String,
}
#[derive(Default, Serialize, Deserialize)]
pub struct Data {
    pub requests: Vec<Request>,
    pub leases: Vec<Lease>,
}
impl Data {
    fn approved(&self, reference: &str, agent: &str, project: Option<&str>) -> bool {
        self.leases.iter().any(|l| {
            l.reference == reference
                && l.agent == agent
                && l.project.as_deref() == project
                && l.expires_at > now()
        })
    }
    fn pending(&self, reference: &str, agent: &str, project: Option<&str>) -> Option<&Request> {
        self.requests.iter().find(|r| {
            r.reference == reference && r.agent == agent && r.project.as_deref() == project
        })
    }
}

fn open_lock(state: &Path, name: &str) -> Result<File, MusterError> {
    crate::lock::create_private_dir(state)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(state.join(name)).map_err(io)
}

/// Waits for the lease lock, shared or exclusive.
///
/// The kernel lets new readers in while a writer waits, so overlapping reads
/// could hold off a revoke for ever. Everyone therefore takes the gate first
/// and keeps it only until the lock is theirs: a waiting writer stops new
/// readers. The gate is about turns, not safety, so a state directory that
/// cannot hold the extra file works without it.
fn lock(state: &Path, shared: bool) -> Result<File, MusterError> {
    let lock = open_lock(state, LOCK_FILE)?;
    let _gate = open_lock(state, GATE_FILE)
        .ok()
        .filter(|gate| gate.lock().is_ok());
    if !shared || lock.lock_shared().is_err() {
        // Without shared locks here, one reader at a time is still correct.
        lock.lock().map_err(io)?;
    }
    Ok(lock)
}

/// The live contents of the file, and whether it also holds expired leases.
fn load(state: &Path) -> Result<(Data, bool), MusterError> {
    let mut data: Data = match crate::platform::fs::read(state.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
        Err(e) => return Err(io(e)),
    };
    let count = data.leases.len();
    data.leases.retain(|lease| lease.expires_at > now());
    let expired = count != data.leases.len();
    Ok((data, expired))
}

/// Pending requests and live leases, for display only: it takes no lock, so it
/// must never decide whether a secret may be used. A lease seen as expired is
/// gone for good, even if the clock moves back: it leaves the file first, which
/// waits for the reads in progress.
pub fn list(state: &Path) -> Result<Data, MusterError> {
    let (data, expired) = load(state)?;
    if expired {
        return Ok(Store::open(state)?.data);
    }
    Ok(data)
}

/// Keeps every change to the leases, a revoke above all, waiting until dropped.
pub struct ReadLock {
    _lock: File,
}
impl ReadLock {
    fn acquire(state: &Path) -> Result<(Self, Data), MusterError> {
        loop {
            let lock = lock(state, true)?;
            let (data, expired) = load(state)?;
            if !expired {
                return Ok((Self { _lock: lock }, data));
            }
            // Expired leases leave the file before anyone goes on: see `list`.
            drop(lock);
            drop(Store::open(state)?);
        }
    }
}

/// The leases, held exclusively so they can be changed.
pub struct Store {
    path: PathBuf,
    _lock: File,
    pub data: Data,
}
impl Store {
    pub fn open(state: &Path) -> Result<Self, MusterError> {
        let lock = lock(state, false)?;
        Self::load(state, lock)
    }
    /// `lock` is already held exclusively.
    fn load(state: &Path, lock: File) -> Result<Self, MusterError> {
        let (data, expired) = load(state)?;
        let store = Self {
            path: state.join(FILE),
            _lock: lock,
            data,
        };
        if expired {
            store.save()?;
        }
        Ok(store)
    }
    pub fn save(&self) -> Result<(), MusterError> {
        let tmp = self.path.with_extension(format!("{}.tmp", id()));
        let result = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&tmp).map_err(io)?;
            file.write_all(&serde_json::to_vec_pretty(&self.data).map_err(io)?)
                .map_err(io)?;
            file.sync_all().map_err(io)?;
            crate::platform::fs::rename(&tmp, &self.path).map_err(io)
        })();
        if result.is_err() {
            let _ = crate::platform::fs::remove_file(tmp);
        }
        result
    }
    pub fn approve(
        &mut self,
        state: &Path,
        request_id: &str,
        ttl: Option<&str>,
        actor: &str,
        config: &Path,
    ) -> Result<Lease, MusterError> {
        let index = self
            .data
            .requests
            .iter()
            .position(|r| r.id == request_id)
            .ok_or_else(|| MusterError::Usage("unknown secret request".into()))?;
        let request = &self.data.requests[index];
        let manifest = Manifest::load(config)?;
        let policy = manifest
            .secrets
            .get(&request.reference)
            .filter(|p| p.allows(&request.agent, request.project.as_deref()))
            .ok_or_else(|| {
                MusterError::Security("secret no longer allowed for requesting agent".into())
            })?;
        let policy_ttl = parse_ttl(policy.approval_ttl.as_deref().unwrap_or("15m"))?;
        let ttl = ttl.map(parse_ttl).transpose()?.unwrap_or(policy_ttl);
        let lease = Lease {
            id: id(),
            reference: request.reference.clone(),
            agent: request.agent.clone(),
            project: request.project.clone(),
            granted_at: now(),
            expires_at: now() + ttl,
            granted_by: actor.into(),
        };
        audit::record_with_actor(state, "secret.approve", &lease.reference, actor)?;
        self.data.requests.remove(index);
        self.data.leases.retain(|l| {
            l.reference != lease.reference || l.agent != lease.agent || l.project != lease.project
        });
        self.data.leases.push(lease.clone());
        self.save()?;
        Ok(lease)
    }
}

pub(crate) fn not_allowed(
    reference: &str,
    agent: &str,
    policy: Option<&SecretPolicy>,
) -> MusterError {
    let allowed = policy.map_or_else(|| "none".to_owned(), SecretPolicy::allowed_text);
    let mut command = format!(
        "muster secret allow {} --entry {}",
        shell_quote(reference),
        shell_quote(agent)
    );
    for entry in policy.into_iter().flat_map(SecretPolicy::allow_list) {
        command.push_str(&format!(" --entry {}", shell_quote(entry)));
    }
    MusterError::Security(format!(
        "{reference} is not allowed for {agent}; allowed: {allowed}"
    ))
    .with_diagnostic(
        "secret_not_allowed_for_agent",
        Some(format!("Ask the user to run `{command}`.")),
    )
}

/// `None` when `agent` holds a live lease for `reference`; otherwise the id
/// of its pending request, created (and audited) when none is pending yet.
/// The caller has already checked the allow list.
pub fn check_or_request(
    state: &Path,
    reference: &str,
    agent: &str,
    source: &str,
) -> Result<Option<String>, MusterError> {
    // Remote agents have no project: only an approval for the agent
    // everywhere counts, never one scoped to a project.
    let answer = |data: &Data| {
        if data.approved(reference, agent, None) {
            return Some(None);
        }
        data.pending(reference, agent, None)
            .map(|request| Some(request.id.clone()))
    };
    let (read_lock, data) = ReadLock::acquire(state)?;
    if let Some(answer) = answer(&data) {
        return Ok(answer);
    }
    drop(read_lock);
    let mut store = Store::open(state)?;
    if let Some(answer) = answer(&store.data) {
        return Ok(answer);
    }
    let request_id = id();
    audit::record_with_actor(state, "secret.request", reference, agent)?;
    store.data.requests.push(Request {
        id: request_id.clone(),
        reference: reference.into(),
        agent: agent.into(),
        project: None,
        requested_at: now(),
        source: source.into(),
    });
    store.save()?;
    Ok(Some(request_id))
}

/// Returns the shared lock for lease-protected reveals, preventing a revoke from
/// completing between the lease check and the audited delivery of the value.
pub fn authorize(
    ctx: &mut Context,
    reference: &str,
    agent: &str,
) -> Result<Option<ReadLock>, MusterError> {
    authorize_many(ctx, [reference], agent, None, false)
}

pub(crate) fn authorize_many<'a>(
    ctx: &mut Context,
    references: impl IntoIterator<Item = &'a str>,
    agent: &str,
    project: Option<&str>,
    allow_only: bool,
) -> Result<Option<ReadLock>, MusterError> {
    let manifest = Manifest::load(&ctx.config_dir)?;
    let caller = match project {
        Some(project) => format!("{agent}@{project}"),
        None => agent.to_owned(),
    };
    let mut protected = Vec::new();
    for reference in references {
        let policy = manifest.secrets.get(reference);
        let Some(policy) = policy.filter(|p| p.allows(agent, project)) else {
            return Err(not_allowed(reference, &caller, policy));
        };
        if policy.approval == SecretApproval::Each {
            protected.push(reference);
        }
    }
    if protected.is_empty() || allow_only {
        return Ok(None);
    }
    let missing = |data: &Data| {
        protected
            .iter()
            .copied()
            .find(|reference| !data.approved(reference, agent, project))
    };
    loop {
        let (read_lock, data) = ReadLock::acquire(&ctx.state_dir)?;
        let Some(reference) = missing(&data) else {
            return Ok(Some(read_lock));
        };
        if let Some(request) = data.pending(reference, agent, project) {
            return Err(approval_required(&request.id, reference, &caller));
        }
        drop(read_lock);
        let mut store = Store::open(&ctx.state_dir)?;
        if let Some(reference) = missing(&store.data) {
            return Err(request_approval(
                ctx, &mut store, reference, agent, project, &caller,
            )?);
        }
        // Approved while the lock was free: start over as a reader.
    }
}

fn request_approval(
    ctx: &mut Context,
    store: &mut Store,
    reference: &str,
    agent: &str,
    project: Option<&str>,
    caller: &str,
) -> Result<MusterError, MusterError> {
    let request_id = if let Some(request) = store.data.pending(reference, agent, project) {
        request.id.clone()
    } else {
        let request_id = id();
        if !ctx.dry_run {
            audit::record_with_actor(&ctx.state_dir, "secret.request", reference, agent)?;
            store.data.requests.push(Request {
                id: request_id.clone(),
                reference: reference.into(),
                agent: agent.into(),
                project: project.map(str::to_owned),
                requested_at: now(),
                source: if ctx.audit_actor.is_some() {
                    "mcp"
                } else {
                    "cli"
                }
                .into(),
            });
            store.save()?;
        }
        request_id
    };
    Ok(approval_required(&request_id, reference, caller))
}

fn approval_required(request_id: &str, reference: &str, caller: &str) -> MusterError {
    MusterError::Security(format!(
        "human approval required for {caller} to use {reference}"
    ))
    .with_diagnostic(
        "secret_approval_required",
        Some(format!("muster secret approve {request_id}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::TryLockError;

    fn lease(reference: &str, expires_at: i64) -> Lease {
        Lease {
            id: id(),
            reference: reference.into(),
            agent: "claude".into(),
            project: None,
            granted_at: now() - 60,
            expires_at,
            granted_by: "human".into(),
        }
    }
    /// Written without the lock, as if the leases had expired since.
    fn seed(state: &Path, leases: Vec<Lease>) {
        let data = Data {
            requests: Vec::new(),
            leases,
        };
        std::fs::write(state.join(FILE), serde_json::to_vec(&data).unwrap()).unwrap();
    }
    fn on_disk(state: &Path) -> Vec<String> {
        let data: Data = serde_json::from_slice(&std::fs::read(state.join(FILE)).unwrap()).unwrap();
        data.leases.into_iter().map(|l| l.reference).collect()
    }

    /// What a version without shared locks sees of ours, and the reverse.
    #[test]
    fn readers_exclude_writers_and_writers_exclude_readers() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let (first, _) = ReadLock::acquire(state).unwrap();
        let (second, _) = ReadLock::acquire(state).unwrap();
        let other = open_lock(state, LOCK_FILE).unwrap();
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        drop(first);
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        drop(second);
        let store = Store::open(state).unwrap();
        assert!(matches!(
            other.try_lock_shared(),
            Err(TryLockError::WouldBlock)
        ));
        drop(store);
        other.try_lock().unwrap();
    }

    /// Whoever sees that a lease expired leaves it out of the file before
    /// going on, so it cannot count again if the clock moves back. That waits
    /// for the reads in progress; without expired leases nobody waits.
    #[test]
    fn expired_leases_never_count_and_leave_the_file_before_anyone_goes_on() {
        type See = fn(&Path) -> Data;
        let ways: [See; 2] = [
            |state| list(state).unwrap(),
            |state| ReadLock::acquire(state).unwrap().1,
        ];
        for see in ways {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path();
            let (reading, _) = ReadLock::acquire(state).unwrap();
            seed(state, vec![lease("live", now() + 900)]);
            assert!(see(state).approved("live", "claude", None));

            // A lease ends at `expires_at`, not after it.
            seed(
                state,
                vec![lease("ended", now()), lease("live", now() + 900)],
            );
            std::thread::scope(|scope| {
                let seen = scope.spawn(|| see(state));
                // It holds the gate while it waits for `reading`.
                let gate = open_lock(state, GATE_FILE).unwrap();
                while gate.try_lock().is_ok() {
                    gate.unlock().unwrap();
                    std::thread::yield_now();
                }
                assert!(!seen.is_finished());
                assert_eq!(on_disk(state), ["ended", "live"]);
                drop(reading);
                let data = seen.join().unwrap();
                assert!(!data.approved("ended", "claude", None));
                assert!(data.approved("live", "claude", None));
                assert!(!data.approved("live", "claude", Some("work")));
            });
            assert_eq!(on_disk(state), ["live"]);
        }

        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        seed(state, vec![lease("ended", now())]);
        // A refusal is final, even if the clock moves back afterwards.
        assert!(check_or_request(state, "ended", "claude", "cli")
            .unwrap()
            .is_some());
        assert!(on_disk(state).is_empty());
    }

    #[test]
    fn a_state_directory_without_the_gate_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        std::fs::create_dir(state.join(GATE_FILE)).unwrap();
        assert!(open_lock(state, GATE_FILE).is_err());
        seed(state, vec![lease("live", now() + 900)]);
        let (read_lock, data) = ReadLock::acquire(state).unwrap();
        assert!(data.approved("live", "claude", None));
        drop(read_lock);
        let mut store = Store::open(state).unwrap();
        store.data.leases.clear();
        store.save().unwrap();
        assert!(list(state).unwrap().leases.is_empty());
    }
}
