//! "Connect with ...": OAuth connections whose tokens Muster keeps, renews
//! and uses on an agent's behalf, so the agent never sees them.
//!
//! A connection is declared in `muster.toml` like any secret, under its
//! reference `oauth://<id>` with `service = "<provider id>"`, and its `allow`
//! and `approval` work exactly as for any secret. The OAuth app's client id
//! and client secret are ordinary vault secrets
//! (`native://oauth/<service>-client-id`, `native://oauth/<service>-client-secret`).
//! The tokens live in a [`store::TokenStore`] on the machine that serves the
//! agents, never in the config repository.
//!
//! The logic here talks only to traits ([`store::TokenStore`],
//! [`AppCredentials`], [`ConnectionEvents`]), so Muster Cloud plugs in its
//! own persistence; the self-hosted implementations are
//! [`store::FileTokenStore`] and [`VaultApps`].

pub mod loopback;
pub mod oauth;
pub mod providers;
pub mod store;

use std::path::{Path, PathBuf};

use crate::errors::MusterError;
use crate::secrets::SecretValue;

pub use oauth::{OAuthApp, OAuthError, TokenResponse};
pub use providers::{Catalog, ProviderSpec};
pub use store::{FileTokenStore, MemoryTokenStore, TokenRecord, TokenStatus, TokenStore};

/// Reference scheme of connections: `oauth://<id>`.
pub const SCHEME: &str = "oauth";
/// Vault group that holds OAuth app credentials.
pub const APP_GROUP: &str = "oauth";
/// Refresh this long before the access token expires (capped at half the
/// token's lifetime, so short-lived tokens are not refreshed on every use).
pub const REFRESH_MARGIN_SECS: i64 = 300;
/// After a refresh failure that may be temporary (network, 5xx), uses within
/// this window do not call the provider again.
pub const FAILURE_COOLDOWN_SECS: i64 = 30;

/// The connection id of `reference` when it is a connection (`oauth://<id>`).
pub fn connection_id(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("oauth://")
        .filter(|id| crate::secrets::is_name(id))
}

/// `oauth://<id>`.
pub fn reference(id: &str) -> String {
    format!("{SCHEME}://{id}")
}

/// Vault names of an app's client credentials.
pub fn app_secret_names(service: &str) -> (String, String) {
    (
        format!("{service}-client-id"),
        format!("{service}-client-secret"),
    )
}

/// Where the client id and secret of the OAuth app for a service come from.
pub trait AppCredentials: Send + Sync {
    /// The app for `service`, or an error that tells the human how to
    /// configure it.
    fn app(&self, service: &str) -> Result<OAuthApp, MusterError>;
}

/// Receives connection events for the audit trail. Never given values.
pub trait ConnectionEvents: Send + Sync {
    fn record(&self, action: &str, reference: &str) -> Result<(), MusterError>;
}

/// Discards events.
pub struct NoEvents;

impl ConnectionEvents for NoEvents {
    fn record(&self, _action: &str, _reference: &str) -> Result<(), MusterError> {
        Ok(())
    }
}

/// Self-hosted audit: the machine's `history.jsonl`.
pub struct LocalAudit {
    pub state_dir: PathBuf,
}

impl ConnectionEvents for LocalAudit {
    fn record(&self, action: &str, reference: &str) -> Result<(), MusterError> {
        crate::audit::record(&self.state_dir, action, reference)
    }
}

/// Self-hosted app credentials: the config repository's vault.
pub struct VaultApps {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
}

impl VaultApps {
    pub fn new(config_dir: &Path, state_dir: &Path) -> Self {
        Self {
            config_dir: config_dir.to_owned(),
            state_dir: state_dir.to_owned(),
        }
    }
}

impl AppCredentials for VaultApps {
    fn app(&self, service: &str) -> Result<OAuthApp, MusterError> {
        let _ = service;
        Err(MusterError::Operational("not implemented".into()))
    }
}

/// Everything the refresh logic needs, as traits.
pub struct Connections<'a> {
    pub catalog: &'a Catalog,
    pub apps: &'a dyn AppCredentials,
    pub tokens: &'a dyn TokenStore,
    pub events: &'a dyn ConnectionEvents,
    /// Unix seconds now.
    pub clock: fn() -> i64,
}

/// Unix seconds now.
pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

impl TokenRecord {
    /// A new record from a code exchange.
    pub fn from_response(
        id: &str,
        service: &str,
        response: TokenResponse,
        requested_scopes: &[String],
        now: i64,
    ) -> Self {
        Self {
            id: id.to_owned(),
            service: service.to_owned(),
            access_token: response.access_token,
            refresh_token: response.refresh_token,
            token_type: response.token_type,
            expires_at: response.expires_in.map(|s| now.saturating_add(s)),
            issued_at: now,
            scopes: response.scopes.unwrap_or_else(|| requested_scopes.to_vec()),
            connected_at: now,
            refreshed_at: None,
            status: TokenStatus::Active,
            last_error: None,
            last_failure_at: None,
        }
    }
}

/// What `connection list` reports for a stored connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// Usable now: the access token is valid or can be refreshed.
    Active,
    /// Usable now, but it expires within a day and has no refresh token.
    Expiring,
    /// The user must connect it again.
    NeedsReconnect,
}

/// The state of `record` at `now`.
pub fn state_of(record: &TokenRecord, now: i64) -> ConnectionState {
    let _ = (record, now);
    ConnectionState::Active
}

/// A valid access token for `reference`, refreshed first when it is about to
/// expire. `Ok(None)`: `reference` is not a connection.
pub fn credential_for(
    connections: &Connections<'_>,
    reference: &str,
) -> Result<Option<SecretValue>, MusterError> {
    let _ = (connections, reference);
    Err(MusterError::Operational("not implemented".into()))
}

/// Revoke the grant at the provider (when it has an endpoint) and delete the
/// tokens. Returns whether the provider confirmed a revocation.
pub fn disconnect(connections: &Connections<'_>, id: &str) -> Result<bool, MusterError> {
    let _ = (connections, id);
    Err(MusterError::Operational("not implemented".into()))
}
