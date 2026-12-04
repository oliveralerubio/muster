//! The OAuth provider catalog: one entry per service, keyed by the same
//! stable id as the broker's service catalog (`github`, `google`, ...).
//!
//! Adding a provider is adding data: a new table in [`BUILTIN`] (or, for a
//! provider only one machine uses, in `<state>/connections/providers.toml`
//! with the same format). Behavior differences between providers are fields
//! here, never code paths keyed on a provider id.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::errors::MusterError;

/// Custom providers for this machine, next to its token store.
pub const LOCAL_FILE: &str = "connections/providers.toml";

/// How the client authenticates to the token and revocation endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientAuth {
    /// `client_id` and `client_secret` in the request body.
    #[default]
    Post,
    /// HTTP Basic (`client_secret_basic`).
    Basic,
}

/// Encoding of token and revocation request bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyFormat {
    #[default]
    Form,
    Json,
}

/// How a grant is revoked when the user disconnects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Revocation {
    /// The provider has no revocation endpoint: Muster only forgets the tokens.
    #[default]
    None,
    /// RFC 7009: `POST token=<refresh or access token>&token_type_hint=...`.
    Rfc7009,
    /// `POST` with the access token as a bearer credential (Slack `auth.revoke`,
    /// Linear `oauth/revoke`).
    Bearer,
    /// GitHub: `DELETE /applications/{client_id}/grant` with Basic client
    /// credentials and the access token in a JSON body. Revokes the whole grant.
    GithubGrant,
}

/// One OAuth 2.0 provider (authorization code grant).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSpec {
    /// Filled from the table key.
    #[serde(skip_deserializing, default)]
    pub id: String,
    pub display_name: String,
    pub authorization_url: String,
    pub token_url: String,
    #[serde(default)]
    pub revocation_url: Option<String>,
    #[serde(default)]
    pub revocation: Revocation,
    /// Scopes requested when the user names none.
    #[serde(default)]
    pub default_scopes: Vec<String>,
    /// Joins scopes in the authorization request (`" "` per RFC 6749).
    #[serde(default = "space")]
    pub scope_separator: String,
    /// Query parameter that carries the scopes (Slack user tokens: `user_scope`).
    #[serde(default = "scope_param")]
    pub scope_param: String,
    /// The provider verifies PKCE. Muster sends S256 to every provider; this
    /// only documents whether the provider enforces it.
    #[serde(default)]
    pub pkce: bool,
    /// The provider issues refresh tokens (some only for some app types).
    #[serde(default)]
    pub refresh: bool,
    #[serde(default)]
    pub client_auth: ClientAuth,
    #[serde(default)]
    pub body_format: BodyFormat,
    /// Extra fixed authorization parameters (`access_type = "offline"`).
    #[serde(default)]
    pub authorization_params: BTreeMap<String, String>,
    /// Object in the token response that holds the user token (Slack:
    /// `authed_user`). Empty: the top level.
    #[serde(default)]
    pub token_response_path: String,
    /// `error` codes that mean the refresh token is dead and only a new
    /// authorization helps. `invalid_grant` is always included.
    #[serde(default)]
    pub invalid_grant_errors: Vec<String>,
    /// The provider matches the redirect URI exactly, port included, so the
    /// loopback listener uses this port. `None`: any loopback port works
    /// (RFC 8252 section 7.3).
    #[serde(default)]
    pub loopback_port: Option<u16>,
    /// The provider refuses `http://` redirect URIs, even for loopback; the
    /// user must pass `--redirect-uri` to an HTTPS forwarder.
    #[serde(default)]
    pub https_redirect_only: bool,
    /// Where the user registers the OAuth app.
    #[serde(default)]
    pub setup_url: Option<String>,
    /// API base URL, for display and for the broker's service rule.
    #[serde(default)]
    pub api_base_url: Option<String>,
    /// Provider behavior a human should know (shown in `connection providers`).
    #[serde(default)]
    pub notes: Option<String>,
}

fn space() -> String {
    " ".into()
}

fn scope_param() -> String {
    "scope".into()
}

impl ProviderSpec {
    /// Whether `error` (the token endpoint's `error` code) means the grant is
    /// gone and the user must connect again.
    pub fn is_invalid_grant(&self, error: &str) -> bool {
        error == "invalid_grant" || self.invalid_grant_errors.iter().any(|e| e == error)
    }
}

/// The built-in providers. Ids match `src/broker/services.rs`.
pub const BUILTIN: &str = r#"
[github]
display_name = "GitHub"
authorization_url = "https://github.com/login/oauth/authorize"
token_url = "https://github.com/login/oauth/access_token"
revocation_url = "https://api.github.com/applications/{client_id}/grant"
revocation = "github_grant"
default_scopes = ["repo", "read:org", "read:user"]
pkce = true
refresh = true
invalid_grant_errors = ["bad_refresh_token", "bad_verification_code"]
setup_url = "https://github.com/settings/developers"
api_base_url = "https://api.github.com"
notes = "OAuth App tokens never expire and have no refresh token. GitHub App user tokens expire after 8 hours and are refreshed with a 6-month refresh token."

[google]
display_name = "Google"
authorization_url = "https://accounts.google.com/o/oauth2/v2/auth"
token_url = "https://oauth2.googleapis.com/token"
revocation_url = "https://oauth2.googleapis.com/revoke"
revocation = "rfc7009"
default_scopes = ["openid", "email", "profile"]
pkce = true
refresh = true
setup_url = "https://console.cloud.google.com/apis/credentials"
api_base_url = "https://www.googleapis.com"
notes = "Use a Desktop app OAuth client. A refresh token is only issued with access_type=offline and prompt=consent, which Muster always sends. Apps in Testing status get refresh tokens that expire after 7 days."

[google.authorization_params]
access_type = "offline"
prompt = "consent"

[slack]
display_name = "Slack"
authorization_url = "https://slack.com/oauth/v2/authorize"
token_url = "https://slack.com/api/oauth.v2.access"
revocation_url = "https://slack.com/api/auth.revoke"
revocation = "bearer"
default_scopes = ["channels:read", "channels:history", "chat:write", "users:read"]
scope_separator = ","
scope_param = "user_scope"
refresh = true
token_response_path = "authed_user"
invalid_grant_errors = ["invalid_refresh_token", "invalid_code"]
https_redirect_only = true
setup_url = "https://api.slack.com/apps"
api_base_url = "https://slack.com/api"
notes = "Muster requests a user token (user_scope). Slack only accepts HTTPS redirect URLs, so pass --redirect-uri to an HTTPS forwarder that reaches the loopback port. Tokens expire only when token rotation is turned on for the app."

[linear]
display_name = "Linear"
authorization_url = "https://linear.app/oauth/authorize"
token_url = "https://api.linear.app/oauth/token"
revocation_url = "https://api.linear.app/oauth/revoke"
revocation = "bearer"
default_scopes = ["read", "write"]
scope_separator = ","
pkce = true
refresh = true
loopback_port = 53682
setup_url = "https://linear.app/settings/api/applications/new"
api_base_url = "https://api.linear.app"
notes = "Register http://127.0.0.1:53682/callback as the callback URL."

[linear.authorization_params]
prompt = "consent"

[notion]
display_name = "Notion"
authorization_url = "https://api.notion.com/v1/oauth/authorize"
token_url = "https://api.notion.com/v1/oauth/token"
revocation_url = "https://api.notion.com/v1/oauth/revoke"
revocation = "rfc7009"
client_auth = "basic"
body_format = "json"
refresh = true
loopback_port = 53682
setup_url = "https://www.notion.so/profile/integrations"
api_base_url = "https://api.notion.com"
notes = "Create a public integration. Notion grants the pages the user picks during authorization, not scopes. Register http://127.0.0.1:53682/callback as the redirect URI."

[notion.authorization_params]
owner = "user"
"#;

/// Built-in providers plus this machine's custom ones.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    providers: BTreeMap<String, ProviderSpec>,
}

impl Catalog {
    /// The built-in providers only.
    pub fn builtin() -> Self {
        Self::parse(BUILTIN, false).expect("the built-in provider catalog parses")
    }

    /// Built-in providers plus the providers in `extra` (TOML, same format).
    /// A custom provider never replaces a built-in one.
    pub fn with_extra_toml(extra: &str) -> Result<Self, MusterError> {
        let mut catalog = Self::builtin();
        for (id, spec) in Self::parse(extra, true)?.providers {
            if catalog.providers.contains_key(&id) {
                return Err(MusterError::InvalidConfig {
                    message: format!(
                        "custom OAuth provider `{id}` has the id of a built-in provider; pick another id"
                    ),
                    path: None,
                });
            }
            catalog.providers.insert(id, spec);
        }
        Ok(catalog)
    }

    /// Built-in providers plus `<state_dir>/connections/providers.toml`.
    pub fn load(state_dir: &Path) -> Result<Self, MusterError> {
        let path = state_dir.join(LOCAL_FILE);
        match crate::platform::fs::read_to_string(&path) {
            Ok(text) => Self::with_extra_toml(&text).map_err(|e| match e {
                MusterError::InvalidConfig { message, .. } => MusterError::InvalidConfig {
                    message,
                    path: Some(path.display().to_string()),
                },
                other => other,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::builtin()),
            Err(e) => Err(MusterError::Operational(format!("{}: {e}", path.display()))),
        }
    }

    fn parse(text: &str, custom: bool) -> Result<Self, MusterError> {
        let invalid = |message: String| MusterError::InvalidConfig {
            message,
            path: None,
        };
        let raw: BTreeMap<String, ProviderSpec> =
            toml::from_str(text).map_err(|e| invalid(format!("OAuth provider catalog: {e}")))?;
        let mut providers = BTreeMap::new();
        for (id, mut spec) in raw {
            if !crate::secrets::is_name(&id) {
                return Err(invalid(format!("invalid OAuth provider id `{id}`")));
            }
            for (what, url) in [
                ("authorization_url", Some(&spec.authorization_url)),
                ("token_url", Some(&spec.token_url)),
                ("revocation_url", spec.revocation_url.as_ref()),
            ] {
                if let Some(url) = url {
                    check_url(url, custom)
                        .map_err(|why| invalid(format!("OAuth provider `{id}` {what}: {why}")))?;
                }
            }
            if spec.revocation != Revocation::None && spec.revocation_url.is_none() {
                return Err(invalid(format!(
                    "OAuth provider `{id}` declares a revocation style but no revocation_url"
                )));
            }
            spec.id = id.clone();
            providers.insert(id, spec);
        }
        Ok(Self { providers })
    }

    pub fn get(&self, id: &str) -> Option<&ProviderSpec> {
        self.providers.get(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ProviderSpec> {
        self.providers.values()
    }

    /// The provider for `id`, or a usage error that lists the known ids.
    pub fn require(&self, id: &str) -> Result<&ProviderSpec, MusterError> {
        self.get(id).ok_or_else(|| {
            let known: Vec<&str> = self.ids().collect();
            MusterError::Usage(format!(
                "unknown OAuth provider `{id}` (known: {})",
                known.join(", ")
            ))
        })
    }
}

/// Endpoints must be HTTPS. A custom provider may use plain HTTP only on a
/// loopback host (a local development or test server).
fn check_url(url: &str, custom: bool) -> Result<(), String> {
    if url.starts_with("https://") {
        return Ok(());
    }
    let loopback = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"]
        .iter()
        .any(|prefix| url.starts_with(prefix));
    if custom && loopback {
        Ok(())
    } else {
        Err(format!("`{url}` must use https://"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_has_the_minimum_providers() {
        let catalog = Catalog::builtin();
        for id in ["github", "google", "slack", "linear", "notion"] {
            let spec = catalog.get(id).expect(id);
            assert_eq!(spec.id, id);
            assert!(spec.authorization_url.starts_with("https://"));
            assert!(spec.token_url.starts_with("https://"));
        }
        assert_eq!(
            catalog.get("google").unwrap().authorization_params["access_type"],
            "offline"
        );
        assert!(catalog
            .get("github")
            .unwrap()
            .is_invalid_grant("bad_refresh_token"));
    }

    #[test]
    fn custom_providers_cannot_shadow_builtins_or_use_plain_http_remotely() {
        let shadow = "[github]\ndisplay_name = \"x\"\nauthorization_url = \"https://a\"\ntoken_url = \"https://b\"\n";
        assert!(Catalog::with_extra_toml(shadow).is_err());
        let remote_http = "[corp]\ndisplay_name = \"x\"\nauthorization_url = \"http://corp.example/a\"\ntoken_url = \"https://b\"\n";
        assert!(Catalog::with_extra_toml(remote_http).is_err());
        let local = "[corp]\ndisplay_name = \"x\"\nauthorization_url = \"http://127.0.0.1:9/a\"\ntoken_url = \"http://127.0.0.1:9/b\"\n";
        let catalog = Catalog::with_extra_toml(local).unwrap();
        assert_eq!(catalog.get("corp").unwrap().scope_separator, " ");
    }
}
