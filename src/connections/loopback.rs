//! Receives the OAuth redirect on `http://127.0.0.1:<port>/callback`
//! (RFC 8252 section 7.3, loopback interface redirection).

use std::time::{Duration, Instant};

use crate::errors::MusterError;
use crate::http_listener;
use crate::secrets::SecretValue;

/// Why an authorization attempt ended without a code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackError {
    /// The callback's `state` is missing or differs from the one sent: the
    /// redirect did not come from this attempt (CSRF, RFC 6749 section 10.12).
    StateMismatch,
    /// The callback had the right `state` but no `code`.
    MissingCode,
    /// The provider redirected back with `error` (the user declined, the app
    /// is misconfigured, ...).
    Denied {
        error: String,
        description: String,
    },
    /// Nobody came back in time.
    Timeout(Duration),
    Io(String),
}

impl CallbackError {
    /// A command error that says what happened and how to try again.
    pub fn into_error(self, retry: &str) -> MusterError {
        let (message, code) = match self {
            Self::StateMismatch => (
                "the OAuth callback carried a state that does not match this attempt, so it \
                 was refused and no connection was created"
                    .to_owned(),
                "oauth_state_mismatch",
            ),
            Self::MissingCode => (
                "the provider redirected back without an authorization code; no connection \
                 was created"
                    .to_owned(),
                "oauth_missing_code",
            ),
            Self::Denied { error, description } => {
                let detail = if description.is_empty() {
                    error
                } else {
                    format!("{error}: {description}")
                };
                (
                    format!(
                        "the provider refused the authorization ({detail}); no connection was \
                         created"
                    ),
                    "oauth_denied",
                )
            }
            Self::Timeout(after) => (
                format!(
                    "nobody completed the authorization in the browser within {}s; no \
                     connection was created",
                    after.as_secs()
                ),
                "oauth_timeout",
            ),
            Self::Io(why) => (
                format!("the OAuth callback failed: {why}"),
                "oauth_callback_failed",
            ),
        };
        MusterError::Operational(format!("{message}. To try again run `{retry}`"))
            .with_diagnostic(code, Some(retry.to_owned()))
    }
}

/// A one-shot loopback listener for one authorization attempt.
pub struct Listener {
    server: tiny_http::Server,
    port: u16,
    check_host: bool,
}

impl Listener {
    /// Listen on `127.0.0.1:<port>` (`None`: a free port picked by the OS).
    pub fn bind(port: Option<u16>) -> Result<Self, MusterError> {
        let server = http_listener::serve(("127.0.0.1", port.unwrap_or(0))).map_err(|e| {
            MusterError::Operational(format!(
                "cannot listen on 127.0.0.1:{} for the OAuth callback: {e}",
                port.unwrap_or(0)
            ))
        })?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .ok_or_else(|| MusterError::Operational("callback listener has no TCP port".into()))?;
        Ok(Self {
            server,
            port,
            check_host: true,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The redirect URI to register and to send: `http://127.0.0.1:<port>/callback`.
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Accept any `Host` header: the redirect reaches the listener through a
    /// forwarder (`--redirect-uri`). The `state` check still applies.
    pub fn accept_forwarded_host(&mut self) {
        self.check_host = false;
    }

    /// Wait for the provider's redirect and return the authorization code.
    /// The first request to `/callback` decides the outcome; other paths
    /// (a browser's `/favicon.ico`) are answered 404 and ignored.
    pub fn wait(
        &self,
        expected_state: &SecretValue,
        timeout: Duration,
    ) -> Result<String, CallbackError> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(CallbackError::Timeout(timeout));
            }
            let request = match self.server.recv_timeout(left) {
                Ok(Some(request)) => request,
                Ok(None) => return Err(CallbackError::Timeout(timeout)),
                Err(e) => return Err(CallbackError::Io(e.to_string())),
            };
            if self.check_host && !host_allowed(&request, self.port) {
                respond(
                    request,
                    400,
                    "Wrong host",
                    "This address only answers on 127.0.0.1.",
                );
                continue;
            }
            let url = request.url().to_owned();
            let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
            if path != "/callback" || *request.method() != tiny_http::Method::Get {
                respond(request, 404, "Not found", "Nothing here.");
                continue;
            }
            let params = parse_query(query);
            let get = |key: &str| {
                params
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            };
            let state_ok = get("state").is_some_and(|s| {
                constant_time_eq(s.as_bytes(), expected_state.expose().as_bytes())
            });
            let outcome = if !state_ok {
                Err(CallbackError::StateMismatch)
            } else if let Some(error) = get("error") {
                Err(CallbackError::Denied {
                    error: clean(error),
                    description: clean(get("error_description").unwrap_or_default()),
                })
            } else {
                match get("code").filter(|c| !c.is_empty()) {
                    Some(code) => Ok(code.to_owned()),
                    None => Err(CallbackError::MissingCode),
                }
            };
            match &outcome {
                Ok(_) => respond(
                    request,
                    200,
                    "Connected",
                    "Muster received the authorization. You can close this tab.",
                ),
                Err(CallbackError::StateMismatch) => respond(
                    request,
                    400,
                    "Connection refused",
                    "This redirect does not belong to the connection Muster started. Nothing was \
                     saved. Start the connection again from Muster.",
                ),
                Err(CallbackError::Denied { error, .. }) => respond(
                    request,
                    400,
                    "Connection not authorized",
                    &format!("The provider answered \u{201c}{error}\u{201d}. Nothing was saved."),
                ),
                Err(_) => respond(
                    request,
                    400,
                    "Connection failed",
                    "The provider sent no authorization code. Nothing was saved.",
                ),
            }
            return outcome;
        }
    }
}

fn header(name: &str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid static header")
}

fn respond(request: tiny_http::Request, status: u16, title: &str, text: &str) {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\"><title>Muster: {title}</title><style>\
         body{{font-family:system-ui,sans-serif;max-width:32rem;margin:15vh auto;padding:0 1rem;\
         color:#1b1b1f;background:#fafafa}}@media(prefers-color-scheme:dark){{body{{color:#ececf1;\
         background:#141417}}}}h1{{font-size:1.4rem}}</style></head><body><h1>{title}</h1>\
         <p>{}</p></body></html>",
        escape(text)
    );
    let response = tiny_http::Response::from_string(html)
        .with_status_code(status)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("Referrer-Policy", "no-referrer"))
        .with_header(header("X-Frame-Options", "DENY"))
        .with_header(header(
            "Content-Security-Policy",
            "default-src 'none'; style-src 'unsafe-inline'",
        ));
    let _ = request.respond(response);
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn host_allowed(request: &tiny_http::Request, port: u16) -> bool {
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .is_some_and(|h| {
            allowed
                .iter()
                .any(|a| h.value.as_str().eq_ignore_ascii_case(a))
        })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Text from the provider shown to humans: bounded, no control characters.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Decode an `application/x-www-form-urlencoded` query.
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if bytes
                .get(i + 1..i + 3)
                .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) =>
            {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decoding() {
        let parsed = parse_query("code=a%2Bb&state=x+y&error_description=%E2%9C%93&odd=%zz");
        assert_eq!(parsed[0], ("code".into(), "a+b".into()));
        assert_eq!(parsed[1], ("state".into(), "x y".into()));
        assert_eq!(parsed[2].1, "\u{2713}");
        assert_eq!(parsed[3].1, "%zz");
    }
}
