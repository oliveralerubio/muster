//! A local OAuth 2.0 authorization server that behaves like the real
//! providers: it issues authorization codes, verifies PKCE (S256) and the
//! client credentials, rotates refresh tokens, answers `invalid_grant`, and
//! records revocations. Tests drive it over plain HTTP on 127.0.0.1.
#![allow(dead_code)] // each test crate uses a different subset

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

pub const CLIENT_ID: &str = "fake-client-id-7Hq2";
pub const CLIENT_SECRET: &str = "fake-client-secret-Zx91-never-print-me";

/// How the authorization endpoint answers the next browser visit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AuthorizeMode {
    #[default]
    Grant,
    /// Redirects back with a `state` that does not match the request.
    WrongState,
    /// Redirects back with the right `state` but no `code`.
    NoCode,
    /// Redirects back with `error=access_denied`.
    Denied,
}

#[derive(Debug)]
struct CodeGrant {
    challenge: String,
    method: String,
    redirect_uri: String,
    scope: String,
}

#[derive(Default)]
pub struct State {
    pub authorize_mode: AuthorizeMode,
    /// `expires_in` of issued access tokens (`None`: never expires).
    pub expires_in: Option<i64>,
    /// Rotate the refresh token on every refresh (invalidating the old one).
    pub rotate_refresh: bool,
    /// Answer every refresh with `invalid_grant`.
    pub reject_refresh: bool,
    /// Error descriptions echo what the client sent (token, verifier, client
    /// secret), like a careless provider would.
    pub echo_secrets_in_errors: bool,
    /// Answer every code exchange with `invalid_grant`.
    pub reject_exchange: bool,
    /// The PKCE verifier of the last code exchange.
    pub last_verifier: String,
    /// Delay inside the refresh handler, to widen races.
    pub refresh_delay: Duration,
    pub authorize_queries: Vec<HashMap<String, String>>,
    pub code_exchanges: usize,
    pub refresh_requests: usize,
    pub revoke_requests: usize,
    pub revoked: Vec<String>,
    /// Every access token and refresh token ever issued.
    pub issued_access: Vec<String>,
    pub issued_refresh: Vec<String>,
    /// Bearer tokens seen by the fake API endpoint.
    pub api_bearers: Vec<String>,
    /// Client secrets presented to the token endpoint (proves it was used).
    pub client_secrets_seen: usize,
    codes: HashMap<String, CodeGrant>,
    live_access: HashMap<String, Option<Instant>>,
    live_refresh: HashSet<String>,
    counter: u64,
}

pub struct FakeOAuth {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

impl FakeOAuth {
    pub fn start() -> Self {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").expect("bind fake oauth"));
        let port = server.server_addr().to_ip().expect("tcp").port();
        let state = Arc::new(Mutex::new(State {
            expires_in: Some(3600),
            rotate_refresh: true,
            ..State::default()
        }));
        for _ in 0..8 {
            let (server, state) = (Arc::clone(&server), Arc::clone(&state));
            std::thread::spawn(move || {
                while let Ok(request) = server.recv() {
                    handle(&state, request);
                }
            });
        }
        Self { port, state }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Catalog entry (TOML) for this server under the provider id `id`.
    pub fn provider_toml(&self, id: &str, revocation: bool) -> String {
        let base = self.base();
        let revocation = if revocation {
            format!("revocation_url = \"{base}/revoke\"\nrevocation = \"rfc7009\"\n")
        } else {
            "revocation = \"none\"\n".to_owned()
        };
        format!(
            "[{id}]\ndisplay_name = \"Fake provider\"\nauthorization_url = \"{base}/authorize\"\n\
             token_url = \"{base}/token\"\n{revocation}default_scopes = [\"read\", \"write\"]\n\
             refresh = true\npkce = true\napi_base_url = \"{base}/api\"\n"
        )
    }
}

fn header(name: &str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

fn json_reply(request: tiny_http::Request, status: u16, body: serde_json::Value) {
    let response = tiny_http::Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(header("Content-Type", "application/json"));
    let _ = request.respond(response);
}

pub fn parse_query(raw: &str) -> HashMap<String, String> {
    raw.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(k), decode(v))
        })
        .collect()
}

pub fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn basic_credentials(request: &tiny_http::Request) -> Option<(String, String)> {
    let value = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))?
        .value
        .as_str()
        .strip_prefix("Basic ")?
        .to_owned();
    let decoded = base64_decode(&value)?;
    let (id, secret) = decoded.split_once(':')?;
    Some((decode(id), decode(secret)))
}

fn base64_decode(text: &str) -> Option<String> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for c in text.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(v);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    String::from_utf8(out).ok()
}

fn bearer(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))?
        .value
        .as_str()
        .strip_prefix("Bearer ")
        .map(str::to_owned)
}

fn issue(state: &mut State) -> (String, String) {
    state.counter += 1;
    let n = state.counter;
    let nonce: u64 = rand_u64();
    let access = format!("fakeAT{n}x{nonce:016x}");
    let refresh = format!("fakeRT{n}x{nonce:016x}");
    let expiry = state
        .expires_in
        .map(|s| Instant::now() + Duration::from_secs(s.max(0) as u64));
    state.live_access.insert(access.clone(), expiry);
    state.issued_access.push(access.clone());
    (access, refresh)
}

fn rand_u64() -> u64 {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}

fn handle(state: &Arc<Mutex<State>>, mut request: tiny_http::Request) {
    let url = request.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    match (request.method().as_str(), path) {
        ("GET", "/authorize") => authorize(state, request, parse_query(query)),
        ("POST", "/token") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            token(state, request, parse_query(&body));
        }
        ("POST", "/revoke") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let form = parse_query(&body);
            let mut s = state.lock().unwrap();
            s.revoke_requests += 1;
            if let Some(token) = form.get("token") {
                s.revoked.push(token.clone());
                s.live_refresh.remove(token);
                s.live_access.remove(token);
            }
            drop(s);
            let _ = request.respond(tiny_http::Response::empty(200));
        }
        ("GET", p) if p.starts_with("/api/") => {
            let token = bearer(&request);
            let mut s = state.lock().unwrap();
            if let Some(t) = &token {
                s.api_bearers.push(t.clone());
            }
            let valid = token
                .as_ref()
                .and_then(|t| s.live_access.get(t))
                .is_some_and(|exp| exp.is_none_or(|e| Instant::now() < e));
            drop(s);
            if valid {
                json_reply(
                    request,
                    200,
                    serde_json::json!({"login": "octo-fake", "path": p}),
                );
            } else {
                json_reply(
                    request,
                    401,
                    serde_json::json!({"message": "Bad credentials"}),
                );
            }
        }
        _ => {
            let _ = request.respond(tiny_http::Response::empty(404));
        }
    }
}

fn authorize(
    state: &Arc<Mutex<State>>,
    request: tiny_http::Request,
    query: HashMap<String, String>,
) {
    let mut s = state.lock().unwrap();
    s.authorize_queries.push(query.clone());
    let redirect = query.get("redirect_uri").cloned().unwrap_or_default();
    let client_ok = query.get("client_id").map(String::as_str) == Some(CLIENT_ID);
    let challenge = query.get("code_challenge").cloned().unwrap_or_default();
    let method = query
        .get("code_challenge_method")
        .cloned()
        .unwrap_or_default();
    if !client_ok
        || query.get("response_type").map(String::as_str) != Some("code")
        || redirect.is_empty()
        || challenge.is_empty()
    {
        drop(s);
        json_reply(
            request,
            400,
            serde_json::json!({"error": "invalid_request"}),
        );
        return;
    }
    let state_param = query.get("state").cloned().unwrap_or_default();
    let location = match s.authorize_mode {
        AuthorizeMode::Denied => format!(
            "{redirect}?error=access_denied&error_description={}&state={}",
            encode("The user denied the request"),
            encode(&state_param)
        ),
        AuthorizeMode::NoCode => format!("{redirect}?state={}", encode(&state_param)),
        mode => {
            let code = format!("code{:016x}", rand_u64());
            s.codes.insert(
                code.clone(),
                CodeGrant {
                    challenge,
                    method,
                    redirect_uri: redirect.clone(),
                    scope: query.get("scope").cloned().unwrap_or_default(),
                },
            );
            let returned = if mode == AuthorizeMode::WrongState {
                "forged-state-value".to_owned()
            } else {
                state_param
            };
            format!("{redirect}?code={code}&state={}", encode(&returned))
        }
    };
    drop(s);
    let response = tiny_http::Response::empty(302).with_header(header("Location", &location));
    let _ = request.respond(response);
}

fn token(state: &Arc<Mutex<State>>, request: tiny_http::Request, form: HashMap<String, String>) {
    let (client_id, client_secret) = basic_credentials(&request).unwrap_or_else(|| {
        (
            form.get("client_id").cloned().unwrap_or_default(),
            form.get("client_secret").cloned().unwrap_or_default(),
        )
    });
    if client_id != CLIENT_ID || client_secret != CLIENT_SECRET {
        json_reply(request, 401, serde_json::json!({"error": "invalid_client"}));
        return;
    }
    let grant = form.get("grant_type").cloned().unwrap_or_default();
    if grant == "refresh_token" {
        let delay = {
            let mut s = state.lock().unwrap();
            s.client_secrets_seen += 1;
            s.refresh_requests += 1;
            s.refresh_delay
        };
        std::thread::sleep(delay);
        let mut s = state.lock().unwrap();
        let presented = form.get("refresh_token").cloned().unwrap_or_default();
        if s.reject_refresh || !s.live_refresh.contains(&presented) {
            let description = if s.echo_secrets_in_errors {
                format!(
                    "refresh token {presented} of client {client_id}:{client_secret} was revoked"
                )
            } else {
                "The refresh token is invalid or was revoked".to_owned()
            };
            drop(s);
            json_reply(
                request,
                400,
                serde_json::json!({"error": "invalid_grant", "error_description": description}),
            );
            return;
        }
        let (access, new_refresh) = issue(&mut s);
        let mut body = serde_json::json!({
            "access_token": access,
            "token_type": "bearer",
            "scope": "read write",
        });
        if let Some(e) = s.expires_in {
            body["expires_in"] = e.into();
        }
        if s.rotate_refresh {
            s.live_refresh.remove(&presented);
            s.live_refresh.insert(new_refresh.clone());
            s.issued_refresh.push(new_refresh.clone());
            body["refresh_token"] = new_refresh.into();
        }
        drop(s);
        json_reply(request, 200, body);
        return;
    }
    if grant != "authorization_code" {
        json_reply(
            request,
            400,
            serde_json::json!({"error": "unsupported_grant_type"}),
        );
        return;
    }
    let mut s = state.lock().unwrap();
    s.client_secrets_seen += 1;
    s.code_exchanges += 1;
    let code = form.get("code").cloned().unwrap_or_default();
    let Some(grant) = s.codes.remove(&code) else {
        drop(s);
        json_reply(request, 400, serde_json::json!({"error": "invalid_grant"}));
        return;
    };
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
    s.last_verifier = verifier.clone();
    if s.reject_exchange {
        let message = if s.echo_secrets_in_errors {
            format!("code {code} with verifier {verifier} and secret {client_secret} rejected")
        } else {
            "rejected".to_owned()
        };
        drop(s);
        json_reply(
            request,
            400,
            serde_json::json!({"error": "invalid_grant", "error_description": message, "message": message}),
        );
        return;
    }
    let computed = base64url(&Sha256::digest(verifier.as_bytes()));
    if grant.method != "S256" || computed != grant.challenge || verifier.len() < 43 {
        drop(s);
        json_reply(
            request,
            400,
            serde_json::json!({"error": "invalid_grant", "error_description": "PKCE verification failed"}),
        );
        return;
    }
    if form.get("redirect_uri") != Some(&grant.redirect_uri) {
        drop(s);
        json_reply(
            request,
            400,
            serde_json::json!({"error": "invalid_grant", "error_description": "redirect_uri mismatch"}),
        );
        return;
    }
    let (access, refresh) = issue(&mut s);
    s.live_refresh.insert(refresh.clone());
    s.issued_refresh.push(refresh.clone());
    let mut body = serde_json::json!({
        "access_token": access,
        "refresh_token": refresh,
        "token_type": "bearer",
        "scope": grant.scope,
    });
    if let Some(e) = s.expires_in {
        body["expires_in"] = e.into();
    }
    drop(s);
    json_reply(request, 200, body);
}

/// Plays the user's browser: visits the authorization URL, follows the
/// provider's redirect to Muster's loopback callback, and returns the
/// callback's status and body.
pub fn browse(authorize_url: &str) -> (u16, String) {
    let agent: ureq::Agent = ureq::config::Config::builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let response = agent.get(authorize_url).call().expect("authorize request");
    assert_eq!(response.status().as_u16(), 302, "authorize must redirect");
    let location = response
        .headers()
        .get("location")
        .expect("Location header")
        .to_str()
        .unwrap()
        .to_owned();
    let mut callback = agent.get(&location).call().expect("callback request");
    let status = callback.status().as_u16();
    let body = callback.body_mut().read_to_string().unwrap_or_default();
    (status, body)
}
