//! OAuth 2.0 authorization code grant with PKCE (RFC 6749, RFC 7636), token
//! refresh, and revocation (RFC 7009), over the repo's blocking HTTP client.
//! Nothing here touches files: Cloud reuses it with its own redirect URI.

use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::connections::providers::{BodyFormat, ClientAuth, ProviderSpec, Revocation};
use crate::connections::store::TokenRecord;
use crate::errors::MusterError;
use crate::secrets::SecretValue;

/// Largest token endpoint answer Muster reads.
const MAX_BODY: u64 = 256 * 1024;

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

/// A failed token, refresh or revocation request. Messages never contain
/// token values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthError {
    /// The grant is dead (`invalid_grant` or the provider's equivalent):
    /// only a new authorization helps.
    InvalidGrant(String),
    /// The provider answered with another error.
    Rejected(String),
    /// No usable answer (network, timeout, 5xx, malformed body). May be
    /// temporary.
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

/// Base64url without padding (RFC 4648 section 5).
pub fn base64url(bytes: &[u8]) -> String {
    encode_base64(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
        false,
    )
}

fn base64_standard(bytes: &[u8]) -> String {
    encode_base64(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
        true,
    )
}

fn encode_base64(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(alphabet[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
        if pad {
            for _ in chunk.len()..3 {
                out.push('=');
            }
        }
    }
    out
}

/// `application/x-www-form-urlencoded` / RFC 3986 unreserved encoding.
pub fn form_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 32 random bytes, base64url (43 characters).
fn random_token() -> Result<SecretValue, MusterError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(bytes.as_mut())
        .map_err(|e| MusterError::Operational(format!("no randomness for OAuth: {e}")))?;
    Ok(SecretValue::new(base64url(bytes.as_ref())))
}

/// `BASE64URL(SHA256(verifier))`, the S256 code challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// A fresh `state`, PKCE verifier and the authorization URL for them.
pub fn authorization_request(
    spec: &ProviderSpec,
    app: &OAuthApp,
    redirect_uri: &str,
    scopes: &[String],
) -> Result<AuthorizationRequest, MusterError> {
    let state = random_token()?;
    let verifier = random_token()?;
    let mut params: Vec<(String, String)> = vec![
        ("response_type".into(), "code".into()),
        ("client_id".into(), app.client_id.expose().to_owned()),
        ("redirect_uri".into(), redirect_uri.to_owned()),
    ];
    if !scopes.is_empty() {
        params.push((spec.scope_param.clone(), scopes.join(&spec.scope_separator)));
    }
    params.push(("state".into(), state.expose().to_owned()));
    params.push(("code_challenge".into(), pkce_challenge(verifier.expose())));
    params.push(("code_challenge_method".into(), "S256".into()));
    for (key, value) in &spec.authorization_params {
        if !params.iter().any(|(k, _)| k == key) {
            params.push((key.clone(), value.clone()));
        }
    }
    let query: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect();
    let joiner = if spec.authorization_url.contains('?') {
        '&'
    } else {
        '?'
    };
    Ok(AuthorizationRequest {
        url: format!("{}{joiner}{}", spec.authorization_url, query.join("&")),
        state,
        verifier,
        redirect_uri: redirect_uri.to_owned(),
    })
}

#[cfg(feature = "native")]
fn agent() -> ureq::Agent {
    ureq::config::Config::builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("muster/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// Request parameters with the client authentication the provider expects.
struct TokenRequest<'a> {
    spec: &'a ProviderSpec,
    app: &'a OAuthApp,
    fields: Vec<(&'static str, Zeroizing<String>)>,
    /// Values the provider's answer must never echo back to a person.
    sensitive: Vec<Zeroizing<String>>,
}

/// A provider's answer and the values to redact from any text it contains.
struct Answer {
    status: u16,
    body: Zeroizing<String>,
    sensitive: Vec<Zeroizing<String>>,
}

impl Answer {
    fn json(&self) -> Option<Value> {
        serde_json::from_str(&self.body).ok()
    }
}

impl<'a> TokenRequest<'a> {
    fn new(spec: &'a ProviderSpec, app: &'a OAuthApp) -> Self {
        Self {
            spec,
            app,
            fields: Vec::new(),
            sensitive: app
                .client_secret
                .iter()
                .map(|s| Zeroizing::new(s.expose().to_owned()))
                .collect(),
        }
    }

    /// Add a field whose value is a credential (code, verifier, token).
    fn secret(mut self, name: &'static str, value: &str) -> Self {
        self.sensitive.push(Zeroizing::new(value.to_owned()));
        self.field(name, value)
    }

    #[cfg(feature = "native")]
    fn send(
        self,
        result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<Answer, OAuthError> {
        let (status, body) = read_response(self.spec, result)?;
        Ok(Answer {
            status,
            body,
            sensitive: self.sensitive,
        })
    }

    fn field(mut self, name: &'static str, value: &str) -> Self {
        self.fields.push((name, Zeroizing::new(value.to_owned())));
        self
    }

    /// Without the `native` feature there is no HTTP client.
    #[cfg(not(feature = "native"))]
    fn post(self, _url: &str) -> Result<Answer, OAuthError> {
        Err(offline(self.spec))
    }

    /// The `Authorization: Basic` value. Its encoded client id and secret
    /// pair becomes a value to redact too.
    fn basic_header(&mut self) -> Zeroizing<String> {
        let secret = self
            .app
            .client_secret
            .as_ref()
            .map(|s| form_encode(s.expose()))
            .unwrap_or_default();
        let pair = Zeroizing::new(format!(
            "{}:{secret}",
            form_encode(self.app.client_id.expose())
        ));
        let encoded = Zeroizing::new(base64_standard(pair.as_bytes()));
        let header = Zeroizing::new(format!("Basic {}", encoded.as_str()));
        self.sensitive.push(encoded);
        header
    }

    /// POST to `url` and return the provider's answer.
    #[cfg(feature = "native")]
    fn post(mut self, url: &str) -> Result<Answer, OAuthError> {
        let basic = self.spec.client_auth == ClientAuth::Basic;
        if !basic {
            let id = self.app.client_id.expose().to_owned();
            self.fields.push(("client_id", Zeroizing::new(id)));
            if let Some(secret) = &self.app.client_secret {
                let secret = secret.expose().to_owned();
                self.fields.push(("client_secret", Zeroizing::new(secret)));
            }
        }
        let mut request = agent().post(url).header("Accept", "application/json");
        let header;
        if basic {
            header = self.basic_header();
            request = request.header("Authorization", header.as_str());
        }
        let result = match self.spec.body_format {
            BodyFormat::Form => request.send_form(
                self.fields
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect::<Vec<_>>(),
            ),
            BodyFormat::Json => {
                let body: serde_json::Map<String, Value> = self
                    .fields
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), Value::String(v.to_string())))
                    .collect();
                request.send_json(Value::Object(body))
            }
        };
        self.send(result)
    }
}

#[cfg(not(feature = "native"))]
fn offline(spec: &ProviderSpec) -> OAuthError {
    OAuthError::Transport(format!(
        "cannot reach {}: this build has no network access",
        spec.display_name
    ))
}

/// Without the `native` feature there is no HTTP client.
#[cfg(not(feature = "native"))]
pub fn revoke(
    spec: &ProviderSpec,
    _app: &OAuthApp,
    _record: &TokenRecord,
) -> Result<bool, OAuthError> {
    match (&spec.revocation_url, &spec.revocation) {
        (None, _) | (_, Revocation::None) => Ok(false),
        _ => Err(offline(spec)),
    }
}

#[cfg(feature = "native")]
fn read_response(
    spec: &ProviderSpec,
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<(u16, Zeroizing<String>), OAuthError> {
    let mut response = result
        .map_err(|e| OAuthError::Transport(format!("cannot reach {}: {e}", spec.display_name)))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_string()
        .map_err(|e| {
            OAuthError::Transport(format!("unreadable answer from {}: {e}", spec.display_name))
        })?;
    Ok((status, Zeroizing::new(body)))
}

/// Provider text shown to humans: no credential the request carried (a
/// careless provider may echo it), bounded, single line, no control
/// characters.
fn clean(text: &str, sensitive: &[Zeroizing<String>]) -> String {
    let mut text = text.to_owned();
    for value in sensitive.iter().filter(|v| !v.is_empty()) {
        for form in crate::commands::secret::secret_redaction_forms(value) {
            text = text.replace(&form, "<redacted>");
        }
    }
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    cleaned.trim().to_owned()
}

fn provider_error(spec: &ProviderSpec, answer: &Answer) -> OAuthError {
    let status = answer.status;
    let json = answer.json();
    let json = json.as_ref();
    // Classified on the provider's own code, shown only redacted.
    let code = json.and_then(|j| j.get("error")).and_then(Value::as_str);
    let error = code.map(|t| clean(t, &answer.sensitive));
    let description = json
        .and_then(|j| j.get("error_description").or_else(|| j.get("message")))
        .and_then(Value::as_str)
        .map(|t| clean(t, &answer.sensitive));
    let detail = match (&error, &description) {
        (Some(e), Some(d)) => format!("{e}: {d}"),
        (Some(e), None) => e.clone(),
        (None, Some(d)) => format!("HTTP {status}: {d}"),
        (None, None) => format!("HTTP {status}"),
    };
    let message = format!("{} rejected the request ({detail})", spec.display_name);
    match code {
        Some(code) if spec.is_invalid_grant(code) => OAuthError::InvalidGrant(message),
        Some(_) => OAuthError::Rejected(message),
        None if status >= 500 || status == 429 => OAuthError::Transport(message),
        None => OAuthError::Rejected(message),
    }
}

fn parse_token_response(spec: &ProviderSpec, answer: &Answer) -> Result<TokenResponse, OAuthError> {
    let json = answer.json();
    let has_error = json
        .as_ref()
        .and_then(|j| j.get("error"))
        .is_some_and(|e| !e.is_null() && e != false);
    if has_error || !(200..300).contains(&answer.status) {
        return Err(provider_error(spec, answer));
    }
    let Some(json) = json else {
        return Err(OAuthError::Transport(format!(
            "{} answered with a body that is not JSON",
            spec.display_name
        )));
    };
    let object = if spec.token_response_path.is_empty() {
        &json
    } else {
        json.get(&spec.token_response_path).unwrap_or(&Value::Null)
    };
    let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
    let access_token = text("access_token")
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            OAuthError::Transport(format!(
                "{} answered without an access token",
                spec.display_name
            ))
        })?;
    let expires_in = match object.get("expires_in") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    let scopes = text("scope").map(|s| {
        s.split([' ', ','])
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    });
    Ok(TokenResponse {
        access_token: SecretValue::new(access_token),
        refresh_token: text("refresh_token")
            .filter(|t| !t.is_empty())
            .map(SecretValue::new),
        token_type: text("token_type").unwrap_or_else(|| "bearer".into()),
        expires_in,
        scopes,
    })
}

/// Redeem an authorization code (with its PKCE verifier) for tokens.
pub fn exchange_code(
    spec: &ProviderSpec,
    app: &OAuthApp,
    code: &str,
    verifier: &SecretValue,
    redirect_uri: &str,
) -> Result<TokenResponse, OAuthError> {
    let answer = TokenRequest::new(spec, app)
        .field("grant_type", "authorization_code")
        .secret("code", code)
        .field("redirect_uri", redirect_uri)
        .secret("code_verifier", verifier.expose())
        .post(&spec.token_url)?;
    parse_token_response(spec, &answer)
}

/// Trade a refresh token for a new access token (and maybe a new refresh token).
pub fn refresh(
    spec: &ProviderSpec,
    app: &OAuthApp,
    refresh_token: &SecretValue,
) -> Result<TokenResponse, OAuthError> {
    let answer = TokenRequest::new(spec, app)
        .field("grant_type", "refresh_token")
        .secret("refresh_token", refresh_token.expose())
        .post(&spec.token_url)?;
    parse_token_response(spec, &answer)
}

/// Revoke the grant behind `record` at the provider. `Ok(false)`: the
/// provider has no revocation endpoint.
#[cfg(feature = "native")]
pub fn revoke(
    spec: &ProviderSpec,
    app: &OAuthApp,
    record: &TokenRecord,
) -> Result<bool, OAuthError> {
    let Some(url) = &spec.revocation_url else {
        return Ok(false);
    };
    let answer = match spec.revocation {
        Revocation::None => return Ok(false),
        Revocation::Rfc7009 => {
            // Revoking the refresh token revokes the grant (RFC 7009 section 2.1).
            let (token, hint) = match &record.refresh_token {
                Some(refresh) => (refresh.expose(), "refresh_token"),
                None => (record.access_token.expose(), "access_token"),
            };
            TokenRequest::new(spec, app)
                .secret("token", token)
                .field("token_type_hint", hint)
                .post(url)?
        }
        Revocation::Bearer => {
            let bearer = Zeroizing::new(format!("Bearer {}", record.access_token.expose()));
            let result = agent()
                .post(url)
                .header("Accept", "application/json")
                .header("Authorization", bearer.as_str())
                .send_form(Vec::<(&str, &str)>::new());
            TokenRequest::new(spec, app)
                .secret("token", record.access_token.expose())
                .send(result)?
        }
        Revocation::GithubGrant => {
            let url = url.replace("{client_id}", &form_encode(app.client_id.expose()));
            let mut request =
                TokenRequest::new(spec, app).secret("token", record.access_token.expose());
            let basic = request.basic_header();
            let body = serde_json::json!({ "access_token": record.access_token.expose() });
            let result = agent()
                .delete(&url)
                .header("Accept", "application/vnd.github+json")
                .header("Authorization", basic.as_str())
                .force_send_body()
                .send_json(body);
            request.send(result)?
        }
    };
    let error = answer
        .json()
        .as_ref()
        .and_then(|j| j.get("error"))
        .is_some_and(|e| !e.is_null() && e != false);
    if (200..300).contains(&answer.status) && !error {
        Ok(true)
    } else {
        Err(provider_error(spec, &answer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s256_challenge_matches_rfc_7636_appendix_b() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn base64_encodings() {
        assert_eq!(
            base64_standard(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    fn spec() -> ProviderSpec {
        crate::connections::Catalog::builtin()
            .get("slack")
            .unwrap()
            .clone()
    }

    fn answer(status: u16, body: &str, sensitive: &[&str]) -> Answer {
        Answer {
            status,
            body: Zeroizing::new(body.to_owned()),
            sensitive: sensitive
                .iter()
                .map(|v| Zeroizing::new((*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn provider_messages_never_echo_the_request_credentials() {
        let slack = spec();
        let token = "xoxe-1-secret/refresh+token";
        let body = format!(
            r#"{{"error":"invalid_refresh_token","error_description":"token {token} or {} or {} is dead"}}"#,
            form_encode(token),
            base64_standard(token.as_bytes()),
        );
        let Err(OAuthError::InvalidGrant(message)) =
            parse_token_response(&slack, &answer(400, &body, &[token]))
        else {
            panic!("expected invalid_grant");
        };
        assert!(!message.contains("secret/refresh"), "{message}");
        assert!(
            !message.contains(&base64_standard(token.as_bytes())),
            "{message}"
        );
        assert_eq!(message.matches("<redacted>").count(), 3, "{message}");
    }

    #[test]
    fn short_secrets_the_basic_pair_and_a_secret_named_like_an_error_code() {
        let slack = spec();
        // Short credentials are redacted too.
        let body = r#"{"error":"invalid_client","error_description":"secret s3cr3t refused"}"#;
        let Err(OAuthError::Rejected(message)) =
            parse_token_response(&slack, &answer(401, body, &["s3cr3t"]))
        else {
            panic!("expected a rejection");
        };
        assert!(!message.contains("s3cr3t"), "{message}");
        // The encoded client id and secret pair of Basic authentication.
        let app = OAuthApp {
            client_id: SecretValue::new("client-1".to_owned()),
            client_secret: Some(SecretValue::new("s3cr3t".to_owned())),
        };
        let mut request = TokenRequest::new(&slack, &app);
        let header = request.basic_header();
        let pair = header.trim_start_matches("Basic ").to_owned();
        let body = format!(
            r#"{{"error":"invalid_client","message":"got {}"}}"#,
            header.as_str()
        );
        let answer = Answer {
            status: 401,
            body: Zeroizing::new(body),
            sensitive: request.sensitive,
        };
        let Err(OAuthError::Rejected(message)) = parse_token_response(&slack, &answer) else {
            panic!("expected a rejection");
        };
        assert!(!message.contains(&pair), "{message}");
        // The error code is classified before redaction.
        let dead = r#"{"error":"invalid_grant"}"#;
        assert!(matches!(
            parse_token_response(&slack, &answer_with(400, dead, "invalid_grant")),
            Err(OAuthError::InvalidGrant(_))
        ));
    }

    fn answer_with(status: u16, body: &str, secret: &str) -> Answer {
        answer(status, body, &[secret])
    }

    #[test]
    fn token_responses_errors_and_nested_user_tokens() {
        let slack = spec();
        let ok = r#"{"ok":true,"authed_user":{"access_token":"xoxp-1","refresh_token":"xoxe-1","expires_in":"43200","scope":"chat:write,users:read","token_type":"user"}}"#;
        let parsed = parse_token_response(&slack, &answer(200, ok, &[])).unwrap();
        assert_eq!(parsed.access_token.expose(), "xoxp-1");
        assert_eq!(parsed.expires_in, Some(43200));
        assert_eq!(
            parsed.scopes.unwrap(),
            vec!["chat:write".to_owned(), "users:read".to_owned()]
        );
        // Slack and GitHub report errors with HTTP 200.
        let dead = r#"{"ok":false,"error":"invalid_refresh_token"}"#;
        assert!(matches!(
            parse_token_response(&slack, &answer(200, dead, &[])),
            Err(OAuthError::InvalidGrant(_))
        ));
        let other = r#"{"error":"invalid_client"}"#;
        assert!(matches!(
            parse_token_response(&slack, &answer(401, other, &[])),
            Err(OAuthError::Rejected(_))
        ));
        assert!(matches!(
            parse_token_response(&slack, &answer(503, "down", &[])),
            Err(OAuthError::Transport(_))
        ));
    }

    #[test]
    fn authorization_url_carries_pkce_state_and_provider_params() {
        let google = crate::connections::Catalog::builtin()
            .get("google")
            .unwrap()
            .clone();
        let app = OAuthApp {
            client_id: SecretValue::new("id.apps".into()),
            client_secret: Some(SecretValue::new("never-in-url".into())),
        };
        let request = authorization_request(
            &google,
            &app,
            "http://127.0.0.1:1/callback",
            &["openid".into(), "email".into()],
        )
        .unwrap();
        assert!(request
            .url
            .starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(request.url.contains("scope=openid%20email"));
        assert!(request.url.contains("code_challenge_method=S256"));
        assert!(request.url.contains(&format!(
            "code_challenge={}",
            pkce_challenge(request.verifier.expose())
        )));
        assert!(request
            .url
            .contains(&format!("state={}", request.state.expose())));
        assert!(request.url.contains("access_type=offline"));
        assert!(!request.url.contains("never-in-url"));
        assert_eq!(request.verifier.expose().len(), 43);
    }
}
