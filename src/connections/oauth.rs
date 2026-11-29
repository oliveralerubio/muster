//! OAuth 2.0 authorization code grant with PKCE (RFC 6749, RFC 7636), token
//! refresh, and revocation (RFC 7009), over the repo's blocking HTTP client.
//! Nothing here touches files: Cloud reuses it with its own redirect URI.

use crate::connections::providers::ProviderSpec;
use crate::connections::store::TokenRecord;
use crate::errors::MusterError;
use crate::secrets::SecretValue;

/// The client credentials of the OAuth app registered at a provider.
#[derive(Clone, Debug)]
pub struct OAuthApp {
    pub client_id: SecretValue,
    /// Absent for public clients.
    pub client_secret: Option<SecretValue>,
}

/// One authorization attempt: send the user to `url`, then check the
/// callback against `state` and redeem the code with `verifier`.
#[derive(Debug)]
pub struct AuthorizationRequest {
    pub url: String,
    pub state: SecretValue,
    pub verifier: SecretValue,
    pub redirect_uri: String,
}

/// A successful token endpoint answer.
#[derive(Debug)]
pub struct TokenResponse {
    pub access_token: SecretValue,
    pub refresh_token: Option<SecretValue>,
    pub token_type: String,
    pub expires_in: Option<i64>,
    /// `None` when the provider did not say (the requested scopes apply).
    pub scopes: Option<Vec<String>>,
}

/// A failed token, refresh or revocation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthError {
    /// The grant is dead (`invalid_grant` or the provider's equivalent):
    /// only a new authorization helps.
    InvalidGrant(String),
    /// The provider answered with another error.
    Rejected(String),
    /// No usable answer (network, timeout, malformed body).
    Transport(String),
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidGrant(why) | Self::Rejected(why) | Self::Transport(why) => {
                f.write_str(why)
            }
        }
    }
}

/// `BASE64URL(SHA256(verifier))`, the S256 code challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    let _ = verifier;
    String::new()
}

/// A fresh `state`, PKCE verifier and the authorization URL for them.
pub fn authorization_request(
    spec: &ProviderSpec,
    app: &OAuthApp,
    redirect_uri: &str,
    scopes: &[String],
) -> Result<AuthorizationRequest, MusterError> {
    let _ = (spec, app, redirect_uri, scopes);
    Err(MusterError::Operational("not implemented".into()))
}

/// Redeem an authorization code (with its PKCE verifier) for tokens.
pub fn exchange_code(
    spec: &ProviderSpec,
    app: &OAuthApp,
    code: &str,
    verifier: &SecretValue,
    redirect_uri: &str,
) -> Result<TokenResponse, OAuthError> {
    let _ = (spec, app, code, verifier, redirect_uri);
    Err(OAuthError::Transport("not implemented".into()))
}

/// Trade a refresh token for a new access token (and maybe a new refresh token).
pub fn refresh(
    spec: &ProviderSpec,
    app: &OAuthApp,
    refresh_token: &SecretValue,
) -> Result<TokenResponse, OAuthError> {
    let _ = (spec, app, refresh_token);
    Err(OAuthError::Transport("not implemented".into()))
}

/// Revoke the grant behind `record` at the provider. `Ok(false)`: the
/// provider has no revocation endpoint.
pub fn revoke(
    spec: &ProviderSpec,
    app: &OAuthApp,
    record: &TokenRecord,
) -> Result<bool, OAuthError> {
    let _ = (spec, app, record);
    Err(OAuthError::Transport("not implemented".into()))
}
