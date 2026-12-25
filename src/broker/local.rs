//! File-backed stores for the self-hosted server: the manifest for policies,
//! `remote-agents.json` for identities, `secret-leases.json` for approvals,
//! `history.jsonl` for audit and the vault (or any secret provider) for
//! values. All of it lives on the machine that runs `muster mcp --http`.

use crate::platform::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::errors::MusterError;
use crate::manifest::{Manifest, SecretPolicy};
use crate::providers::Providers;
use crate::secrets::{SecretRef, SecretValue};

use super::{
    Approval, ApprovalStore, AuditSink, CredentialResolver, FetchEvent, IdentityStatus,
    IdentityStore, PolicyStore,
};

/// Policies from `<config>/muster.toml`, read on every call so edits apply
/// without a restart.
pub struct ManifestPolicies {
    pub config_dir: PathBuf,
}

impl PolicyStore for ManifestPolicies {
    fn policy(&self, reference: &str) -> Result<Option<SecretPolicy>, MusterError> {
        Ok(Manifest::load(&self.config_dir)?
            .secrets
            .get(reference)
            .cloned())
    }
}

pub const IDENTITIES_FILE: &str = "remote-agents.json";
const IDENTITIES_LOCK: &str = "remote-agents.lock";
/// `last_used_at` is written at most this often per identity.
const TOUCH_EVERY: i64 = 60;

/// One remote agent identity. Only the SHA-256 of its token is stored.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteAgent {
    pub id: String,
    pub label: String,
    pub created_at: i64,
    #[serde(default)]
    pub last_used_at: Option<i64>,
    /// `active` or `revoked`.
    pub status: String,
    #[serde(default)]
    pub revoked_at: Option<i64>,
    pub token_hash: String,
}

impl RemoteAgent {
    pub fn active(&self) -> bool {
        self.status == "active"
    }

    /// The record without its token hash, for listings.
    pub fn to_json(&self) -> serde_json::Value {
        let time = |t: Option<i64>| {
            t.and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok())
                .and_then(|t| {
                    t.format(&time::format_description::well_known::Rfc3339)
                        .ok()
                })
        };
        json!({
            "id": self.id,
            "label": self.label,
            "status": self.status,
            "created_at": time(Some(self.created_at)),
            "last_used_at": time(self.last_used_at),
            "revoked_at": time(self.revoked_at),
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct IdentityData {
    agents: Vec<RemoteAgent>,
}

/// `<state>/remote-agents.json`, behind a lock file.
pub struct LocalIdentities {
    pub state_dir: PathBuf,
}

fn io(e: impl std::fmt::Display) -> MusterError {
    MusterError::Operational(format!("remote agents: {e}"))
}

fn token_hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A new opaque token: `mstr_` and 64 hex characters (256 random bits).
fn new_token() -> Result<String, MusterError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| io(format!("no randomness: {e}")))?;
    Ok(format!(
        "mstr_{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

impl LocalIdentities {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
        }
    }

    fn lock(&self) -> Result<File, MusterError> {
        crate::lock::create_private_dir(&self.state_dir)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .open(self.state_dir.join(IDENTITIES_LOCK))
            .map_err(io)?;
        file.lock().map_err(io)?;
        Ok(file)
    }

    fn read(&self) -> Result<IdentityData, MusterError> {
        match crate::platform::fs::read(self.state_dir.join(IDENTITIES_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(IdentityData::default()),
            Err(e) => Err(io(e)),
        }
    }

    fn write(&self, data: &IdentityData) -> Result<(), MusterError> {
        let path = self.state_dir.join(IDENTITIES_FILE);
        let tmp = path.with_extension(format!("tmp.{}", crate::platform::process::id()));
        let result = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&tmp).map_err(io)?;
            file.write_all(&serde_json::to_vec_pretty(data).map_err(io)?)
                .map_err(io)?;
            file.sync_all().map_err(io)?;
            crate::platform::fs::rename(&tmp, &path).map_err(io)
        })();
        if result.is_err() {
            let _ = crate::platform::fs::remove_file(&tmp);
        }
        result
    }

    pub fn list(&self) -> Result<Vec<RemoteAgent>, MusterError> {
        let _lock = self.lock()?;
        Ok(self.read()?.agents)
    }

    pub fn get(&self, id: &str) -> Result<Option<RemoteAgent>, MusterError> {
        Ok(self.list()?.into_iter().find(|a| a.id == id))
    }

    /// Issue a token for `id`. An active identity keeps its token unless
    /// `rotate`; a revoked one is reactivated with a new token.
    pub fn issue(
        &self,
        id: &str,
        label: &str,
        rotate: bool,
    ) -> Result<(RemoteAgent, String), MusterError> {
        let _lock = self.lock()?;
        let mut data = self.read()?;
        let token = new_token()?;
        let now = crate::secret_leases::now();
        let existing = data.agents.iter_mut().find(|a| a.id == id);
        let record = match existing {
            Some(agent) if agent.active() && !rotate => {
                return Err(MusterError::Usage(format!(
                    "remote agent `{id}` already has an active token; pass --rotate to replace it \
                     (the old token stops working) or `muster remote-agent revoke {id}`"
                )))
            }
            Some(agent) => {
                agent.status = "active".into();
                agent.revoked_at = None;
                agent.token_hash = token_hash(&token);
                if !label.is_empty() {
                    agent.label = label.to_owned();
                }
                agent.clone()
            }
            None => {
                let agent = RemoteAgent {
                    id: id.to_owned(),
                    label: label.to_owned(),
                    created_at: now,
                    last_used_at: None,
                    status: "active".into(),
                    revoked_at: None,
                    token_hash: token_hash(&token),
                };
                data.agents.push(agent.clone());
                agent
            }
        };
        self.write(&data)?;
        Ok((record, token))
    }

    pub fn revoke(&self, id: &str) -> Result<RemoteAgent, MusterError> {
        let _lock = self.lock()?;
        let mut data = self.read()?;
        let agent = data.agents.iter_mut().find(|a| a.id == id).ok_or_else(|| {
            MusterError::Usage(format!(
                "no remote agent `{id}` on this machine; see `muster remote-agent list`"
            ))
        })?;
        agent.status = "revoked".into();
        agent.revoked_at = Some(crate::secret_leases::now());
        let record = agent.clone();
        self.write(&data)?;
        Ok(record)
    }

    /// The active identity a bearer token belongs to. Reads the file on every
    /// call, so a revocation applies to the next request.
    pub fn authenticate(&self, token: &str) -> Result<Option<String>, MusterError> {
        let hash = token_hash(token);
        let _lock = self.lock()?;
        let mut data = self.read()?;
        let Some(agent) = data
            .agents
            .iter_mut()
            .find(|a| constant_time_eq(a.token_hash.as_bytes(), hash.as_bytes()))
        else {
            return Ok(None);
        };
        if !agent.active() {
            return Ok(None);
        }
        let id = agent.id.clone();
        let now = crate::secret_leases::now();
        if agent.last_used_at.is_none_or(|t| now - t >= TOUCH_EVERY) {
            agent.last_used_at = Some(now);
            self.write(&data)?;
        }
        Ok(Some(id))
    }
}

impl IdentityStore for LocalIdentities {
    fn status(&self, agent: &str) -> Result<IdentityStatus, MusterError> {
        if let Some(record) = self.get(agent)? {
            return Ok(if record.active() {
                IdentityStatus::Active
            } else {
                IdentityStatus::Revoked
            });
        }
        // Local agents launched by this machine are not revocable identities.
        Ok(if crate::adapters::find(agent).is_some() {
            IdentityStatus::Active
        } else {
            IdentityStatus::Unknown
        })
    }
}

/// Approvals through the same `secret-leases.json` as `secret get` and
/// `secret run`, so `muster secret approve` and the panel handle them.
pub struct LocalApprovals {
    pub state_dir: PathBuf,
    /// `mcp` for the server, `cli` for `muster secret fetch`.
    pub source: &'static str,
}

impl ApprovalStore for LocalApprovals {
    fn check(&self, reference: &str, agent: &str, _ttl: i64) -> Result<Approval, MusterError> {
        Ok(
            match crate::secret_leases::check_or_request(
                &self.state_dir,
                reference,
                agent,
                self.source,
            )? {
                None => Approval::Granted,
                Some(request_id) => Approval::Pending { request_id },
            },
        )
    }
}

/// `secret.fetch` events in `<state>/history.jsonl`.
pub struct LocalAudit {
    pub state_dir: PathBuf,
}

impl AuditSink for LocalAudit {
    fn record(&self, event: &FetchEvent) -> Result<(), MusterError> {
        let mut fields = serde_json::Map::new();
        fields.insert("method".into(), json!(event.method));
        fields.insert("host".into(), json!(event.host));
        fields.insert("path".into(), json!(event.path));
        fields.insert("status".into(), json!(event.status));
        fields.insert("outcome".into(), json!(event.outcome.as_str()));
        fields.insert("reason".into(), json!(event.reason));
        crate::audit::record_fields(
            &self.state_dir,
            "secret.fetch",
            &event.reference,
            &event.agent,
            fields,
        )
    }
}

/// Values from the configured secret providers (the vault first of all), read
/// again on every call so a rotated or removed secret is never served from
/// memory, however long this is kept.
pub struct ProviderCredentials {
    config_dir: PathBuf,
    state_dir: PathBuf,
}

impl ProviderCredentials {
    pub fn new(config_dir: &Path, state_dir: &Path) -> Self {
        Self {
            config_dir: config_dir.to_owned(),
            state_dir: state_dir.to_owned(),
        }
    }
}

impl CredentialResolver for ProviderCredentials {
    fn resolve(&self, reference: &SecretRef) -> Result<Option<SecretValue>, MusterError> {
        Providers::new(&self.config_dir, &self.state_dir)
            .resolve_ref(reference)
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_hashed_revocable_and_rotatable() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalIdentities::new(dir.path());
        let (_, token) = store.issue("claude-web", "Claude", false).unwrap();
        assert!(token.starts_with("mstr_") && token.len() == 69);
        let file = std::fs::read_to_string(dir.path().join(IDENTITIES_FILE)).unwrap();
        assert!(!file.contains(&token));
        assert_eq!(
            store.authenticate(&token).unwrap().as_deref(),
            Some("claude-web")
        );
        assert!(store.issue("claude-web", "", false).is_err());
        let (_, rotated) = store.issue("claude-web", "", true).unwrap();
        assert_eq!(store.authenticate(&token).unwrap(), None);
        store.revoke("claude-web").unwrap();
        assert_eq!(store.authenticate(&rotated).unwrap(), None);
        assert_eq!(store.status("claude-web").unwrap(), IdentityStatus::Revoked);
        assert_eq!(store.status("claude").unwrap(), IdentityStatus::Active);
        assert_eq!(store.status("nobody").unwrap(), IdentityStatus::Unknown);
    }

    /// A server may keep the resolver for as long as it runs.
    #[test]
    fn credentials_are_read_again_on_every_call() {
        let dir = tempfile::tempdir().unwrap();
        let id = crate::identity::Identity::generate();
        id.save(dir.path()).unwrap();
        let mut vault = crate::vault::Vault::open(dir.path()).unwrap();
        let secret = |text: &str| SecretValue::new(text.into());
        vault
            .add("app", "a", secret("old"), &[id.recipient()], &id)
            .unwrap();
        vault
            .add("app", "b", secret("other"), &[id.recipient()], &id)
            .unwrap();
        let credentials = ProviderCredentials::new(dir.path(), dir.path());
        let reference = SecretRef::parse("native://app/a").unwrap();
        let resolve = || credentials.resolve(&reference).map(Option::unwrap);
        assert_eq!(resolve().unwrap().expose(), "old");
        vault.rotate("app", "a", secret("new"), &id).unwrap();
        assert_eq!(resolve().unwrap().expose(), "new");
        vault.remove("app", "a", &id).unwrap();
        assert_eq!(resolve().unwrap_err().code(), "secret_not_found");
    }
}
