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

#[cfg(feature = "native")]
pub mod loopback;
pub mod oauth;
pub mod providers;
pub mod store;

use std::path::{Path, PathBuf};

use crate::errors::MusterError;
use crate::secrets::{SecretRef, SecretValue};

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
        let (id_name, secret_name) = app_secret_names(service);
        let vault = crate::vault::Vault::open(&self.config_dir)?;
        let names: Vec<String> = if vault.groups()?.iter().any(|g| g == APP_GROUP) {
            vault.list(APP_GROUP)?.into_iter().map(|m| m.name).collect()
        } else {
            Vec::new()
        };
        if !names.contains(&id_name) {
            let command = format!("muster connection app {service} --value-stdin");
            return Err(MusterError::Usage(format!(
                "no OAuth app is configured for `{service}`: register one with the provider \
                 (see docs/guides/oauth-connections.md), then pipe its client id and client \
                 secret, one per line, to `{command}`"
            ))
            .with_diagnostic("connection_app_missing", Some(command)));
        }
        let identity = crate::identity::Identity::load(&self.state_dir)?;
        let client_id = vault.get(APP_GROUP, &id_name, &identity)?;
        let client_secret = if names.contains(&secret_name) {
            Some(vault.get(APP_GROUP, &secret_name, &identity)?)
        } else {
            None
        };
        Ok(OAuthApp {
            client_id,
            client_secret,
        })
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

/// The self-hosted implementations, opened for one machine.
pub struct Local {
    pub catalog: Catalog,
    pub apps: VaultApps,
    pub tokens: FileTokenStore,
    pub events: LocalAudit,
}

impl Local {
    pub fn open(config_dir: &Path, state_dir: &Path) -> Result<Self, MusterError> {
        Ok(Self {
            catalog: Catalog::load(state_dir)?,
            apps: VaultApps::new(config_dir, state_dir),
            tokens: FileTokenStore::new(state_dir),
            events: LocalAudit {
                state_dir: state_dir.to_owned(),
            },
        })
    }

    pub fn connections(&self) -> Connections<'_> {
        Connections {
            catalog: &self.catalog,
            apps: &self.apps,
            tokens: &self.tokens,
            events: &self.events,
            clock: now,
        }
    }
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

/// Seconds before expiry when a token is renewed: [`REFRESH_MARGIN_SECS`],
/// capped at half of the token's lifetime.
fn refresh_margin(record: &TokenRecord) -> i64 {
    match record.expires_at {
        Some(expires) => REFRESH_MARGIN_SECS.min((expires - record.issued_at).max(0) / 2),
        None => 0,
    }
}

/// The state of `record` at `now`.
pub fn state_of(record: &TokenRecord, now: i64) -> ConnectionState {
    if record.status == TokenStatus::NeedsReconnect {
        return ConnectionState::NeedsReconnect;
    }
    match record.expires_at {
        None => ConnectionState::Active,
        Some(_) if record.refresh_token.is_some() => ConnectionState::Active,
        Some(expires) if now >= expires => ConnectionState::NeedsReconnect,
        Some(expires) if expires - now < 86_400 => ConnectionState::Expiring,
        Some(_) => ConnectionState::Active,
    }
}

/// The command a person runs to connect `id` again.
pub fn reconnect_command(service: &str, id: &str) -> String {
    if service == id {
        format!("muster connection add {service}")
    } else {
        format!("muster connection add {service} --id {id}")
    }
}

/// Explanation of why `record` is unusable, for humans and agents.
pub fn reconnect_message(record: &TokenRecord, now: i64) -> Option<String> {
    if state_of(record, now) != ConnectionState::NeedsReconnect {
        return None;
    }
    let why = match (&record.last_error, record.status) {
        (Some(error), TokenStatus::NeedsReconnect) => error.clone(),
        _ => "the access token expired and the provider gave no refresh token".to_owned(),
    };
    Some(format!(
        "{} must be connected again: {why}. A person must run `{}` (or press Connect in \
         `muster ui`); an agent cannot fix this by retrying",
        reference(&record.id),
        reconnect_command(&record.service, &record.id)
    ))
}

fn needs_reconnect(record: &TokenRecord, now: i64) -> MusterError {
    let message = reconnect_message(record, now)
        .unwrap_or_else(|| format!("{} must be connected again", reference(&record.id)));
    MusterError::Operational(message).with_diagnostic(
        "connection_needs_reconnect",
        Some(reconnect_command(&record.service, &record.id)),
    )
}

fn not_connected(id: &str) -> MusterError {
    MusterError::Operational(format!(
        "{} is not connected on this machine (its tokens live only on the machine that \
         connected it); run `muster connection add <service> --id {id}` here",
        reference(id)
    ))
    .with_diagnostic(
        "connection_not_connected",
        Some("muster connection list".into()),
    )
}

/// `Ok(Some(token))`: usable now without a refresh. `Ok(None)`: refresh first.
fn usable(record: &TokenRecord, now: i64) -> Result<Option<SecretValue>, MusterError> {
    if record.status == TokenStatus::NeedsReconnect {
        return Err(needs_reconnect(record, now));
    }
    let Some(expires) = record.expires_at else {
        return Ok(Some(record.access_token.clone()));
    };
    if now < expires - refresh_margin(record) {
        return Ok(Some(record.access_token.clone()));
    }
    if record.refresh_token.is_none() {
        return if now < expires {
            Ok(Some(record.access_token.clone()))
        } else {
            Err(needs_reconnect(record, now))
        };
    }
    Ok(None)
}

/// `credential_for` as a link of the `secret_fetch` credential chain.
impl crate::broker::CredentialResolver for Connections<'_> {
    fn resolve(&self, reference: &SecretRef) -> Result<Option<SecretValue>, MusterError> {
        credential_for(self, reference.as_str())
    }
}

/// The self-hosted link of the chain: opens this machine's connections only
/// for an `oauth://` reference, so a broken catalog never blocks other secrets.
pub struct LocalCredentials {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
}

impl crate::broker::CredentialResolver for LocalCredentials {
    fn resolve(&self, reference: &SecretRef) -> Result<Option<SecretValue>, MusterError> {
        if connection_id(reference.as_str()).is_none() {
            return Ok(None);
        }
        let local = Local::open(&self.config_dir, &self.state_dir)?;
        // The usage rule comes from the declared `service`; the token must be
        // that provider's, or it would go to another provider's hosts.
        let declared = crate::manifest::Manifest::load(&self.config_dir)?
            .secrets
            .get(reference.as_str())
            .and_then(|p| p.service.clone());
        let id = connection_id(reference.as_str()).unwrap_or_default();
        if let (Some(declared), Some(stored)) = (declared, local.tokens.load(id)?) {
            if stored.service != declared {
                return Err(MusterError::Usage(format!(
                    "{reference} holds tokens for `{}` but is declared for `{declared}`; \
                     run `muster connection rm {id}` and connect it again",
                    stored.service
                ))
                .with_diagnostic(
                    "connection_service_conflict",
                    Some(format!("muster connection rm {id}")),
                ));
            }
        }
        credential_for(&local.connections(), reference.as_str())
    }
}

/// A valid access token for `reference`, refreshed first when it is about to
/// expire. `Ok(None)`: `reference` is not a connection.
///
/// One refresh at a time per connection: callers wait on the store's lock
/// and then reuse the token the first caller obtained. Each call makes at
/// most one request to the provider; a dead grant is recorded and never
/// retried, and a temporary failure is not retried for
/// [`FAILURE_COOLDOWN_SECS`].
pub fn credential_for(
    connections: &Connections<'_>,
    reference: &str,
) -> Result<Option<SecretValue>, MusterError> {
    let Some(id) = connection_id(reference) else {
        return Ok(None);
    };
    let before = connections
        .tokens
        .load(id)?
        .ok_or_else(|| not_connected(id))?;
    if let Some(token) = usable(&before, (connections.clock)())? {
        return Ok(Some(token));
    }
    let _guard = connections.tokens.lock(id)?;
    let mut record = connections
        .tokens
        .load(id)?
        .ok_or_else(|| not_connected(id))?;
    let now = (connections.clock)();
    // Another caller refreshed while this one waited: its token is as fresh
    // as the provider makes them, so a second refresh would gain nothing.
    let refreshed_meanwhile = record.access_token.expose() != before.access_token.expose();
    if refreshed_meanwhile && record.status == TokenStatus::Active {
        return Ok(Some(record.access_token));
    }
    if let Some(token) = usable(&record, now)? {
        return Ok(Some(token));
    }
    let still_valid = record.expires_at.is_some_and(|e| now < e);
    if let Some(failed) = record.last_failure_at {
        if now - failed < FAILURE_COOLDOWN_SECS {
            return if still_valid {
                Ok(Some(record.access_token.clone()))
            } else {
                Err(refresh_failed(
                    &record,
                    FAILURE_COOLDOWN_SECS - (now - failed),
                ))
            };
        }
    }
    let spec = connections.catalog.require(&record.service)?;
    let app = connections.apps.app(&record.service)?;
    let refresh_token = record
        .refresh_token
        .clone()
        .expect("usable() returns a token when there is no refresh token");
    match oauth::refresh(spec, &app, &refresh_token) {
        Ok(response) => {
            record.access_token = response.access_token;
            if let Some(rotated) = response.refresh_token {
                record.refresh_token = Some(rotated);
            }
            record.token_type = response.token_type;
            record.expires_at = response.expires_in.map(|s| now.saturating_add(s));
            record.issued_at = now;
            if let Some(scopes) = response.scopes {
                record.scopes = scopes;
            }
            record.refreshed_at = Some(now);
            record.status = TokenStatus::Active;
            record.last_error = None;
            record.last_failure_at = None;
            connections.tokens.save(&record)?;
            connections.events.record("connection.refresh", reference)?;
            Ok(Some(record.access_token))
        }
        Err(OAuthError::InvalidGrant(why)) => {
            record.status = TokenStatus::NeedsReconnect;
            record.last_error = Some(why);
            connections.tokens.save(&record)?;
            connections
                .events
                .record("connection.refresh_failed", reference)?;
            Err(needs_reconnect(&record, now))
        }
        Err(other) => {
            record.last_error = Some(other.to_string());
            record.last_failure_at = Some(now);
            connections.tokens.save(&record)?;
            connections
                .events
                .record("connection.refresh_failed", reference)?;
            if still_valid {
                Ok(Some(record.access_token))
            } else {
                Err(refresh_failed(&record, FAILURE_COOLDOWN_SECS))
            }
        }
    }
}

fn refresh_failed(record: &TokenRecord, retry_in: i64) -> MusterError {
    MusterError::Unavailable(format!(
        "cannot renew the access token of {}: {}. Muster tries again on a use after {retry_in}s; \
         if it keeps failing, check the OAuth app with `muster connection providers`",
        reference(&record.id),
        record.last_error.as_deref().unwrap_or("unknown error"),
    ))
    .with_diagnostic("connection_refresh_failed", None)
}

/// The result of [`disconnect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disconnected {
    /// Whether tokens were stored for the connection.
    pub had_tokens: bool,
    /// Whether the provider confirmed the revocation.
    pub revoked: bool,
    /// Why revocation did not happen or failed (the tokens are deleted anyway).
    pub revoke_note: Option<String>,
}

/// Revoke the grant at the provider (when it has an endpoint) and delete the
/// tokens. The tokens are deleted even when revocation fails; the result
/// says so, so the person can revoke the grant in the provider's settings.
pub fn disconnect(connections: &Connections<'_>, id: &str) -> Result<Disconnected, MusterError> {
    let _guard = connections.tokens.lock(id)?;
    let Some(record) = connections.tokens.load(id)? else {
        return Ok(Disconnected {
            had_tokens: false,
            revoked: false,
            revoke_note: None,
        });
    };
    let outcome = connections
        .catalog
        .require(&record.service)
        .and_then(|spec| Ok((spec, connections.apps.app(&record.service)?)));
    let (revoked, revoke_note) = match outcome {
        Ok((spec, app)) => match oauth::revoke(spec, &app, &record) {
            Ok(true) => (true, None),
            Ok(false) => (
                false,
                Some(format!(
                    "{} has no revocation endpoint; remove the app's access in its settings{}",
                    spec.display_name,
                    spec.setup_url
                        .as_deref()
                        .map(|u| format!(" ({u})"))
                        .unwrap_or_default()
                )),
            ),
            Err(e) => (false, Some(format!("revocation failed: {e}"))),
        },
        Err(e) => (false, Some(format!("cannot revoke: {e}"))),
    };
    connections.tokens.delete(id)?;
    connections
        .events
        .record("connection.disconnect", &reference(id))?;
    Ok(Disconnected {
        had_tokens: true,
        revoked,
        revoke_note,
    })
}
