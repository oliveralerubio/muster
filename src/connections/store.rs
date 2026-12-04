//! Where connection tokens live.
//!
//! Tokens never go to the config repository's vault: that vault is covered by
//! the signed fleet state, and an hourly refresh would re-sign and re-sync it
//! with races between machines whenever a provider rotates the refresh token.
//! Instead one token store serves the agents of one server: on a self-hosted
//! machine, age files in local state encrypted to that machine's identity
//! ([`FileTokenStore`]); in Cloud, PostgreSQL encrypted with its master key
//! (another [`TokenStore`] implementation).

use crate::platform::fs::OpenOptions;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::errors::MusterError;
use crate::identity::Identity;
use crate::secrets::SecretValue;

/// Token directory inside the machine's state directory.
pub const DIR: &str = "connections/tokens";

/// Whether a stored connection can still be used without the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatus {
    #[default]
    Active,
    /// The provider rejected the grant (`invalid_grant`, a revoked or expired
    /// refresh token): only a new authorization by the user helps. Muster
    /// never calls the provider for this connection again until then.
    NeedsReconnect,
}

/// The tokens and bookkeeping of one connection.
#[derive(Clone, Debug)]
pub struct TokenRecord {
    /// Connection id: the path of its `oauth://<id>` reference.
    pub id: String,
    /// Provider id in the catalog (`github`, ...).
    pub service: String,
    pub access_token: SecretValue,
    pub refresh_token: Option<SecretValue>,
    pub token_type: String,
    /// Unix seconds when the access token expires (`None`: no expiry given).
    pub expires_at: Option<i64>,
    /// Unix seconds when the current access token was issued.
    pub issued_at: i64,
    /// Scopes the provider granted (may differ from those requested).
    pub scopes: Vec<String>,
    pub connected_at: i64,
    pub refreshed_at: Option<i64>,
    pub status: TokenStatus,
    /// Human explanation of the last failure (never contains token values).
    pub last_error: Option<String>,
    /// Unix seconds of the last failed refresh that may be temporary.
    pub last_failure_at: Option<i64>,
}

/// Serialized form. Lives only inside an encrypted file or in memory.
#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    id: String,
    service: String,
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    token_type: String,
    #[serde(default)]
    expires_at: Option<i64>,
    issued_at: i64,
    #[serde(default)]
    scopes: Vec<String>,
    connected_at: i64,
    #[serde(default)]
    refreshed_at: Option<i64>,
    #[serde(default)]
    status: TokenStatus,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    last_failure_at: Option<i64>,
}

impl Drop for Stored {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.access_token.zeroize();
        if let Some(refresh) = &mut self.refresh_token {
            refresh.zeroize();
        }
    }
}

impl TokenRecord {
    fn to_stored(&self) -> Stored {
        Stored {
            version: 1,
            id: self.id.clone(),
            service: self.service.clone(),
            access_token: self.access_token.expose().to_owned(),
            refresh_token: self.refresh_token.as_ref().map(|r| r.expose().to_owned()),
            token_type: self.token_type.clone(),
            expires_at: self.expires_at,
            issued_at: self.issued_at,
            scopes: self.scopes.clone(),
            connected_at: self.connected_at,
            refreshed_at: self.refreshed_at,
            status: self.status,
            last_error: self.last_error.clone(),
            last_failure_at: self.last_failure_at,
        }
    }

    fn from_stored(stored: &Stored) -> Self {
        Self {
            id: stored.id.clone(),
            service: stored.service.clone(),
            access_token: SecretValue::new(stored.access_token.clone()),
            refresh_token: stored.refresh_token.clone().map(SecretValue::new),
            token_type: stored.token_type.clone(),
            expires_at: stored.expires_at,
            issued_at: stored.issued_at,
            scopes: stored.scopes.clone(),
            connected_at: stored.connected_at,
            refreshed_at: stored.refreshed_at,
            status: stored.status,
            last_error: stored.last_error.clone(),
            last_failure_at: stored.last_failure_at,
        }
    }

    /// The record as encrypted-at-rest bytes would hold it (JSON). Callers
    /// must encrypt it before it touches a disk or a database.
    pub fn to_json(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(serde_json::to_vec(&self.to_stored()).expect("token record serializes"))
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, MusterError> {
        let stored: Stored = serde_json::from_slice(bytes).map_err(|e| {
            MusterError::Operational(format!("corrupt connection token record: {e}"))
        })?;
        Ok(Self::from_stored(&stored))
    }
}

/// Held while one caller refreshes a connection; dropping it releases it.
pub trait LockGuard {}
impl<T> LockGuard for T {}

/// Persistence of connection tokens. Implementations must keep tokens
/// encrypted at rest and must make [`TokenStore::lock`] exclusive across
/// every process and thread that serves the same connections.
pub trait TokenStore: Send + Sync {
    fn load(&self, id: &str) -> Result<Option<TokenRecord>, MusterError>;
    fn save(&self, record: &TokenRecord) -> Result<(), MusterError>;
    /// Removes the record; `Ok(false)` when there was none.
    fn delete(&self, id: &str) -> Result<bool, MusterError>;
    fn list(&self) -> Result<Vec<String>, MusterError>;
    /// Exclusive per-connection lock, held while refreshing so concurrent
    /// uses make a single request to the provider.
    fn lock(&self, id: &str) -> Result<Box<dyn LockGuard + '_>, MusterError>;
}

/// Self-hosted token store: `<state>/connections/tokens/<id>.age`, encrypted
/// to this machine's age identity, plus a `<id>.lock` file for refresh locks.
pub struct FileTokenStore {
    dir: PathBuf,
    state_dir: PathBuf,
}

impl FileTokenStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(DIR),
            state_dir: state_dir.to_owned(),
        }
    }

    fn path(&self, id: &str) -> Result<PathBuf, MusterError> {
        check_id(id)?;
        Ok(self.dir.join(format!("{id}.age")))
    }

    fn ensure_dir(&self) -> Result<(), MusterError> {
        crate::lock::create_private_dir(&self.state_dir)?;
        crate::lock::create_private_dir(&self.state_dir.join("connections"))?;
        crate::lock::create_private_dir(&self.dir)
    }
}

fn check_id(id: &str) -> Result<(), MusterError> {
    if crate::secrets::is_name(id) {
        Ok(())
    } else {
        Err(MusterError::Usage(format!(
            "invalid connection id '{id}': use letters, digits, '_', '-' or '.'"
        )))
    }
}

fn io(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

impl TokenStore for FileTokenStore {
    fn load(&self, id: &str) -> Result<Option<TokenRecord>, MusterError> {
        let path = self.path(id)?;
        let armored = match crate::platform::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(&path, e)),
        };
        let identity = Identity::load(&self.state_dir)?;
        let plaintext = crate::vault::decrypt(&armored, &identity)?;
        let record = TokenRecord::from_json(&plaintext)?;
        if record.id != id {
            return Err(MusterError::Security(format!(
                "{} holds the tokens of another connection",
                path.display()
            )));
        }
        Ok(Some(record))
    }

    fn save(&self, record: &TokenRecord) -> Result<(), MusterError> {
        let path = self.path(&record.id)?;
        self.ensure_dir()?;
        let identity = Identity::load(&self.state_dir)?;
        let ciphertext = crate::vault::encrypt(&record.to_json(), &[identity.recipient()])?;
        crate::vault::write_atomic(&path, &ciphertext)?;
        crate::identity::restrict(&path, 0o600)
    }

    fn delete(&self, id: &str) -> Result<bool, MusterError> {
        let path = self.path(id)?;
        match crate::platform::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io(&path, e)),
        }
    }

    fn list(&self) -> Result<Vec<String>, MusterError> {
        let entries = match crate::platform::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&self.dir, e)),
        };
        let mut ids: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let id = name.strip_suffix(".age")?;
                crate::secrets::is_name(id).then(|| id.to_owned())
            })
            .collect();
        ids.sort();
        Ok(ids)
    }

    fn lock(&self, id: &str) -> Result<Box<dyn LockGuard + '_>, MusterError> {
        check_id(id)?;
        self.ensure_dir()?;
        let path = self.dir.join(format!("{id}.lock"));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).map_err(|e| io(&path, e))?;
        file.lock().map_err(|e| io(&path, e))?;
        Ok(Box::new(file))
    }
}

/// Tokens in process memory only: for tests and for embedding Muster's
/// refresh logic behind another persistence layer.
#[derive(Default)]
pub struct MemoryTokenStore {
    records: Mutex<BTreeMap<String, Zeroizing<Vec<u8>>>>,
    busy: Mutex<HashSet<String>>,
    released: Condvar,
}

struct MemoryLock<'a> {
    store: &'a MemoryTokenStore,
    id: String,
}

impl Drop for MemoryLock<'_> {
    fn drop(&mut self) {
        let mut busy = self.store.busy.lock().unwrap_or_else(|e| e.into_inner());
        busy.remove(&self.id);
        self.store.released.notify_all();
    }
}

impl TokenStore for MemoryTokenStore {
    fn load(&self, id: &str) -> Result<Option<TokenRecord>, MusterError> {
        let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records
            .get(id)
            .map(|bytes| TokenRecord::from_json(bytes))
            .transpose()
    }

    fn save(&self, record: &TokenRecord) -> Result<(), MusterError> {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records.insert(record.id.clone(), record.to_json());
        Ok(())
    }

    fn delete(&self, id: &str) -> Result<bool, MusterError> {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        Ok(records.remove(id).is_some())
    }

    fn list(&self) -> Result<Vec<String>, MusterError> {
        let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        Ok(records.keys().cloned().collect())
    }

    fn lock(&self, id: &str) -> Result<Box<dyn LockGuard + '_>, MusterError> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while busy.contains(id) {
            busy = self.released.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        busy.insert(id.to_owned());
        Ok(Box::new(MemoryLock {
            store: self,
            id: id.to_owned(),
        }))
    }
}
