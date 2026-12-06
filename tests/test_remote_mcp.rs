//! Remote MCP server (`muster mcp --http`) and `secret_fetch`, end to end.
//!
//! Every test drives the real binary: identities are created with the CLI,
//! the server is started as a subprocess, a small MCP HTTP client speaks both
//! protocol eras to it (2026-07-28 per-request metadata, and the legacy
//! `initialize` session of 2025-11-25 and earlier), and a fake upstream on
//! 127.0.0.1 records what the broker sends. The secret value is fake.

use crate::support;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use support::MusterEnv;

/// Fake upstream credential. Never a real key.
const VALUE: &str = "ghp_FAKE+fetch/Value=0123456789abcdef";
const OTHER_VALUE: &str = "sk-FAKE-other-secret-987654321";
const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";

// ---------------------------------------------------------------------------
// Fake upstream
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    url: String,
    headers: BTreeMap<String, String>,
}

struct Upstream {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl Upstream {
    fn start() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind upstream");
        let port = server.server_addr().to_ip().unwrap().port();
        let server = Arc::new(server);
        let seen = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..4 {
            let server = Arc::clone(&server);
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                for mut request in server.incoming_requests() {
                    let headers: BTreeMap<String, String> = request
                        .headers()
                        .iter()
                        .map(|h| {
                            (
                                h.field.as_str().as_str().to_ascii_lowercase(),
                                h.value.as_str().to_owned(),
                            )
                        })
                        .collect();
                    let mut body = String::new();
                    let _ = request.as_reader().read_to_string(&mut body);
                    let url = request.url().to_owned();
                    seen.lock().unwrap().push(Seen {
                        method: request.method().as_str().to_owned(),
                        url: url.clone(),
                        headers: headers.clone(),
                    });
                    let auth = headers.get("authorization").cloned().unwrap_or_default();
                    let token = auth.strip_prefix("Bearer ").unwrap_or(&auth).to_owned();
                    let path = url.split('?').next().unwrap_or("").to_owned();
                    let header = |k: &str, v: &str| {
                        tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
                    };
                    let response = match path.as_str() {
                        "/redirect-other" => tiny_http::Response::from_string("")
                            .with_status_code(302)
                            .with_header(header(
                                "Location",
                                &format!("http://localhost:{port}/echo"),
                            )),
                        "/redirect-same" => tiny_http::Response::from_string("")
                            .with_status_code(302)
                            .with_header(header("Location", "/echo")),
                        "/big" => tiny_http::Response::from_string("x".repeat(64 * 1024)),
                        "/slow" => {
                            std::thread::sleep(Duration::from_secs(4));
                            tiny_http::Response::from_string("late")
                        }
                        _ => {
                            // Echo the credential back in every form an
                            // upstream might: raw, base64, URL-encoded, in a
                            // header and in a cookie.
                            let echoed = json!({
                                "method": request.method().as_str(),
                                "path": path,
                                "authorization": auth,
                                "token": token,
                                "token_base64": b64(token.as_bytes()),
                                "token_urlencoded": url_encode(&token),
                                "body": body,
                            });
                            tiny_http::Response::from_string(echoed.to_string())
                                .with_header(header("Content-Type", "application/json"))
                                .with_header(header("X-Echo-Token", &token))
                                .with_header(header("Set-Cookie", &format!("session={token}")))
                                .with_header(header("X-Request-Id", "req-42"))
                        }
                    };
                    let _ = request.respond(response);
                }
            });
        }
        Self { port, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

// ---------------------------------------------------------------------------
// Muster setup
// ---------------------------------------------------------------------------

fn init(env: &MusterEnv) {
    let (out, envelope) = env.run_json(&["--format", "json", "--yes", "init"]);
    assert!(out.status.success(), "init: {}", envelope.raw);
}

fn seed(env: &MusterEnv, path: &str, value: &str) {
    let mut cmd = env.run(&["--format", "json", "secret", "add", path, "--value-stdin"]);
    cmd.write_stdin(value);
    let (out, envelope) = support::json(cmd);
    assert!(out.status.success(), "seed {path}: {}", envelope.raw);
}

/// `muster remote-agent add <id>`: returns the one-time token.
fn add_identity(env: &MusterEnv, id: &str) -> String {
    let (out, envelope) = env.run_json(&[
        "--format",
        "json",
        "--yes",
        "remote-agent",
        "add",
        id,
        "--label",
        "Test identity",
    ]);
    assert!(
        out.status.success(),
        "remote-agent add {id}: {}",
        envelope.raw
    );
    let token = envelope.result()["token"]
        .as_str()
        .expect("token")
        .to_owned();
    assert!(token.len() >= 32, "token too short: {token}");
    token
}

/// Append manifest text and re-sign the fleet state.
fn append_manifest(env: &MusterEnv, text: &str) {
    let path = env.config_dir().join("muster.toml");
    let mut manifest = std::fs::read_to_string(&path).unwrap();
    manifest.push('\n');
    manifest.push_str(text);
    std::fs::write(&path, manifest).unwrap();
    let out = env.run(&["trust", "resign", "--yes"]).output().unwrap();
    assert!(
        out.status.success(),
        "trust resign: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The standard fixture: one machine, one secret with a full fetch rule for
/// the fake upstream, a second secret with no rule, and two identities.
struct Fixture {
    env: MusterEnv,
    upstream: Upstream,
    web: String,
    other: String,
}

fn fixture(extra_manifest: &str) -> Fixture {
    let env = MusterEnv::new();
    init(&env);
    seed(&env, "app/upstream", VALUE);
    seed(&env, "app/norule", OTHER_VALUE);
    let web = add_identity(&env, "claude-web");
    let other = add_identity(&env, "openclaw-ventas");
    let upstream = Upstream::start();
    let port = upstream.port;
    append_manifest(
        &env,
        &format!(
            r#"[secrets."native://app/upstream"]
allow = ["claude-web"]

[secrets."native://app/upstream".fetch]
hosts = ["127.0.0.1:{port}"]
methods = ["GET", "POST"]
paths = ["/echo", "/redirect-*", "/big", "/slow"]
private_network = true

[secrets."native://app/norule"]
allow = ["claude-web"]
{extra_manifest}"#
        ),
    );
    Fixture {
        env,
        upstream,
        web,
        other,
    }
}

// ---------------------------------------------------------------------------
// The server and an MCP HTTP client
// ---------------------------------------------------------------------------

struct Server {
    child: Child,
    base: String,
}

impl Server {
    fn start(env: &MusterEnv, extra: &[&str]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_muster"));
        cmd.args(["mcp", "--http", "127.0.0.1:0"])
            .args(extra)
            .env("HOME", env.path())
            .env("XDG_CONFIG_HOME", env.path().join(".config"))
            .env("XDG_STATE_HOME", env.path().join(".local/state"))
            .env("XDG_DATA_HOME", env.path().join(".local/share"))
            .env("XDG_CACHE_HOME", env.path().join(".cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, _) in std::env::vars() {
            if k.starts_with("MUSTER_") {
                cmd.env_remove(&k);
            }
        }
        let mut child = cmd.spawn().expect("spawn muster mcp --http");
        let stderr = child.stderr.take().unwrap();
        let mut lines = BufReader::new(stderr).lines();
        let mut base = None;
        for line in lines.by_ref() {
            let line = line.expect("server stderr");
            if let Some(url) = line.split_whitespace().find(|w| w.starts_with("http://")) {
                base = Some(url.trim_end_matches('/').to_owned());
                break;
            }
        }
        // Keep draining stderr so the server never blocks on a full pipe.
        std::thread::spawn(move || for _ in lines {});
        let base = base.expect("server printed its URL");
        assert!(base.ends_with("/mcp"), "endpoint is /mcp: {base}");
        Self { child, base }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Value,
    raw: String,
}

fn post(url: &str, headers: &[(&str, String)], body: &Value) -> Reply {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut request = agent
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    for (k, v) in headers {
        request = request.header(*k, v.as_str());
    }
    let mut response = request.send(body.to_string()).expect("POST to server");
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                v.to_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    let raw = response.body_mut().read_to_string().unwrap_or_default();
    let body = serde_json::from_str(&raw).unwrap_or(Value::Null);
    Reply {
        status,
        headers,
        body,
        raw,
    }
}

/// A client of the 2026-07-28 revision: no session, metadata on every request.
struct Modern<'a> {
    url: &'a str,
    token: Option<&'a str>,
}

impl Modern<'_> {
    fn call(&self, id: i64, method: &str, mut params: Value) -> Reply {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientInfo": {"name": "remote-test", "version": "1.0.0"},
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let mut headers = vec![
            ("MCP-Protocol-Version", MODERN.to_owned()),
            ("Mcp-Method", method.to_owned()),
        ];
        if let Some(name) = params.get("name").and_then(Value::as_str) {
            headers.push(("Mcp-Name", name.to_owned()));
        }
        if let Some(token) = self.token {
            headers.push(("Authorization", format!("Bearer {token}")));
        }
        post(
            self.url,
            &headers,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
    }

    fn tool(&self, name: &str, arguments: Value) -> (bool, String) {
        let reply = self.call(
            7,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        assert_eq!(reply.status, 200, "tools/call {name}: {}", reply.raw);
        let result = &reply.body["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        (result["isError"] == true, text)
    }

    fn fetch(&self, arguments: Value) -> (bool, Value, String) {
        let (is_error, text) = self.tool("secret_fetch", arguments);
        let envelope: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (is_error, envelope, text)
    }
}

/// A client of the legacy revisions: `initialize`, then a session header.
struct Legacy<'a> {
    url: &'a str,
    token: &'a str,
    session: Option<String>,
}

impl Legacy<'_> {
    fn headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![("Authorization", format!("Bearer {}", self.token))];
        if let Some(session) = &self.session {
            headers.push(("Mcp-Session-Id", session.clone()));
            headers.push(("MCP-Protocol-Version", LEGACY.to_owned()));
        }
        headers
    }

    fn initialize(&mut self) -> Reply {
        let reply = post(
            self.url,
            &self.headers(),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": LEGACY,
                "capabilities": {},
                "clientInfo": {"name": "legacy-test", "version": "0.0.1"}
            }}),
        );
        self.session = reply.headers.get("mcp-session-id").cloned();
        let notified = post(
            self.url,
            &self.headers(),
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
        assert_eq!(notified.status, 202, "notification: {}", notified.raw);
        reply
    }

    fn call(&self, id: i64, method: &str, params: Value) -> Reply {
        post(
            self.url,
            &self.headers(),
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
    }
}

fn diag_codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

fn assert_no_value(text: &str) {
    for form in [
        VALUE.to_owned(),
        b64(VALUE.as_bytes()),
        url_encode(VALUE),
        OTHER_VALUE.to_owned(),
    ] {
        assert!(!text.contains(&form), "secret form `{form}` leaked: {text}");
    }
}

fn state_dir(env: &MusterEnv) -> std::path::PathBuf {
    env.path().join(".local/state/muster")
}

fn audit_events(env: &MusterEnv) -> Vec<Value> {
    std::fs::read_to_string(state_dir(env).join("history.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["action"] == "secret.fetch")
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Transport and authentication
// ---------------------------------------------------------------------------

#[test]
fn http_server_requires_a_bearer_token_and_serves_both_protocol_eras() {
    let f = fixture("");
    let server = Server::start(&f.env, &[]);

    // No token: 401 with a Bearer challenge.
    let anonymous = Modern {
        url: &server.base,
        token: None,
    }
    .call(1, "tools/list", json!({}));
    assert_eq!(anonymous.status, 401, "{}", anonymous.raw);
    let challenge = anonymous
        .headers
        .get("www-authenticate")
        .expect("challenge");
    assert!(challenge.starts_with("Bearer"), "{challenge}");

    // A wrong token: 401 with error="invalid_token".
    let wrong = Modern {
        url: &server.base,
        token: Some("mstr_not-a-real-token-000000000000000000000000"),
    }
    .call(1, "tools/list", json!({}));
    assert_eq!(wrong.status, 401);
    assert!(wrong.headers["www-authenticate"].contains("invalid_token"));

    // Modern client: discover and list without any handshake.
    let modern = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let discover = modern.call(1, "server/discover", json!({}));
    assert_eq!(discover.status, 200, "{}", discover.raw);
    let versions = discover.body["result"]["supportedVersions"]
        .as_array()
        .unwrap();
    assert!(versions.contains(&json!(MODERN)), "{versions:?}");
    assert!(versions.contains(&json!(LEGACY)), "{versions:?}");
    assert!(!discover.headers.contains_key("mcp-session-id"));
    let list = modern.call(2, "tools/list", json!({}));
    assert_eq!(list.status, 200, "{}", list.raw);
    let names: Vec<&str> = list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "status",
        "secret_reveal",
        "secret_list_meta",
        "secret_fetch",
    ] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }
    let fetch_tool = &list.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "secret_fetch")
        .unwrap()["inputSchema"]["properties"];
    for key in ["reference", "method", "url", "header", "body"] {
        assert!(fetch_tool.get(key).is_some(), "secret_fetch lacks {key}");
    }
    assert!(
        fetch_tool.get("agent").is_none(),
        "agent is never an argument"
    );

    // Unsupported version: 400 with the modern error listing what is supported.
    let mut bad = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {"_meta": {
        "io.modelcontextprotocol/protocolVersion": "1900-01-01"}}});
    let unsupported = post(
        &server.base,
        &[
            ("Authorization", format!("Bearer {}", f.web)),
            ("MCP-Protocol-Version", "1900-01-01".into()),
            ("Mcp-Method", "tools/list".into()),
        ],
        &bad,
    );
    assert_eq!(unsupported.status, 400, "{}", unsupported.raw);
    assert_eq!(unsupported.body["error"]["code"], -32022);
    // Header and body disagree: HeaderMismatch.
    bad["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(MODERN);
    let mismatch = post(
        &server.base,
        &[
            ("Authorization", format!("Bearer {}", f.web)),
            ("MCP-Protocol-Version", MODERN.into()),
            ("Mcp-Method", "tools/call".into()),
        ],
        &bad,
    );
    assert_eq!(mismatch.status, 400, "{}", mismatch.raw);
    assert_eq!(mismatch.body["error"]["code"], -32020);

    // Legacy client: initialize mints a session, then tools/list works.
    let mut legacy = Legacy {
        url: &server.base,
        token: &f.web,
        session: None,
    };
    let init = legacy.initialize();
    assert_eq!(init.status, 200, "{}", init.raw);
    assert_eq!(init.body["result"]["protocolVersion"], LEGACY);
    assert!(
        legacy.session.is_some(),
        "legacy initialize mints a session"
    );
    let listed = legacy.call(2, "tools/list", json!({}));
    assert_eq!(listed.status, 200, "{}", listed.raw);
    assert!(listed.raw.contains("secret_fetch"));
    // Another identity cannot ride on this session.
    let hijack = post(
        &server.base,
        &[
            ("Authorization", format!("Bearer {}", f.other)),
            ("Mcp-Session-Id", legacy.session.clone().unwrap()),
            ("MCP-Protocol-Version", LEGACY.into()),
        ],
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    );
    assert_eq!(hijack.status, 404, "{}", hijack.raw);

    // GET has no stream in this server.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let get = agent
        .get(&server.base)
        .header("Authorization", format!("Bearer {}", f.web))
        .call()
        .unwrap();
    assert_eq!(get.status().as_u16(), 405);

    // A browser Origin that is not allowed: 403.
    let cross = post(
        &server.base,
        &[
            ("Authorization", format!("Bearer {}", f.web)),
            ("Origin", "https://evil.example".into()),
            ("MCP-Protocol-Version", MODERN.into()),
            ("Mcp-Method", "server/discover".into()),
        ],
        &json!({"jsonrpc": "2.0", "id": 9, "method": "server/discover", "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": MODERN}}}),
    );
    assert_eq!(cross.status, 403, "{}", cross.raw);
}

// ---------------------------------------------------------------------------
// 2. A successful fetch never returns the value
// ---------------------------------------------------------------------------

#[test]
fn secret_fetch_injects_the_credential_and_scrubs_every_echo() {
    let f = fixture("");
    let server = Server::start(&f.env, &[]);
    let client = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let (is_error, envelope, text) = client.fetch(json!({
        "reference": "native://app/upstream",
        "method": "POST",
        "url": f.upstream.url("/echo?page=2"),
        "header": ["Accept: application/json", "X-Trace: abc"],
        "body": "{\"hello\":\"world\"}",
    }));
    assert!(!is_error, "{text}");
    assert_no_value(&text);
    let result = &envelope["result"];
    assert_eq!(result["status"], 200, "{text}");
    assert_eq!(result["redacted"], true, "{text}");

    // The upstream got the credential in the expected header, plus the
    // agent's own headers and body.
    let seen = f.upstream.seen();
    let request = seen.last().expect("upstream reached");
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "/echo?page=2");
    assert_eq!(request.headers["authorization"], format!("Bearer {VALUE}"));
    assert_eq!(request.headers["x-trace"], "abc");

    // The echoed body arrives with every form of the value redacted.
    let body: Value = serde_json::from_str(result["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["path"], "/echo");
    assert_eq!(body["body"], "{\"hello\":\"world\"}");
    for key in ["authorization", "token", "token_base64", "token_urlencoded"] {
        assert!(
            body[key].as_str().unwrap().contains("redacted"),
            "{key} not redacted: {body}"
        );
    }
    // Headers are filtered: no cookies, no echo of the credential.
    let headers = result["headers"].as_object().unwrap();
    assert!(headers.keys().all(|k| k != "set-cookie"), "{headers:?}");
    assert_eq!(headers["x-request-id"], "req-42");
    assert_eq!(headers["content-type"], "application/json");

    // The same tool over a legacy session behaves the same way.
    let mut legacy = Legacy {
        url: &server.base,
        token: &f.web,
        session: None,
    };
    legacy.initialize();
    let reply = legacy.call(
        5,
        "tools/call",
        json!({"name": "secret_fetch", "arguments": {
            "reference": "native://app/upstream", "url": f.upstream.url("/echo")}}),
    );
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["result"]["isError"], false, "{}", reply.raw);
    assert_no_value(&reply.raw);

    // A same-origin redirect is followed and re-checked against the rule.
    let (is_error, envelope, text) = client.fetch(json!({
        "reference": "native://app/upstream",
        "url": f.upstream.url("/redirect-same"),
    }));
    assert!(!is_error, "{text}");
    assert_eq!(envelope["result"]["status"], 200);
    assert!(envelope["result"]["url"]
        .as_str()
        .unwrap()
        .ends_with("/echo"));
    assert_no_value(&text);
}

// ---------------------------------------------------------------------------
// 3. Clear rejections, never the value
// ---------------------------------------------------------------------------

#[test]
fn secret_fetch_rejects_with_a_clear_reason_and_never_the_value() {
    let f = fixture(
        r#"
[secrets."native://app/public-only"]
allow = ["claude-web"]

[secrets."native://app/public-only".fetch]
hosts = ["127.0.0.1"]
"#,
    );
    seed(&f.env, "app/public-only", "public-only-FAKE-1234567890");
    let server = Server::start(&f.env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let port = f.upstream.port;
    let before = f.upstream.seen().len();
    let other = Modern {
        url: &server.base,
        token: Some(&f.other),
    };
    let cases = [
        (
            &other,
            json!({"reference": "native://app/upstream", "url": f.upstream.url("/echo")}),
            "secret_not_allowed_for_agent",
        ),
        (
            &web,
            json!({"reference": "native://app/upstream",
                   "url": format!("http://localhost:{port}/echo")}),
            "fetch_host_not_allowed",
        ),
        (
            &web,
            json!({"reference": "native://app/upstream", "method": "DELETE",
                   "url": f.upstream.url("/echo")}),
            "fetch_method_not_allowed",
        ),
        (
            &web,
            json!({"reference": "native://app/upstream", "url": f.upstream.url("/admin")}),
            "fetch_path_not_allowed",
        ),
        (
            &web,
            json!({"reference": "native://app/upstream",
                   "url": f.upstream.url("/echo/../admin")}),
            "fetch_path_not_allowed",
        ),
        (
            &web,
            json!({"reference": "native://app/norule", "url": f.upstream.url("/echo")}),
            "fetch_rule_missing",
        ),
        (
            &web,
            json!({"reference": "native://app/public-only",
                   "url": "http://127.0.0.1/echo"}),
            "fetch_destination_private",
        ),
        (
            &web,
            json!({"reference": "native://app/upstream",
                   "url": f.upstream.url("/echo"),
                   "header": ["Authorization: Bearer stolen"]}),
            "fetch_header_reserved",
        ),
    ];
    for (client, arguments, code) in cases {
        let (is_error, envelope, text) = client.fetch(arguments.clone());
        assert!(is_error, "{arguments} should fail: {text}");
        assert!(
            diag_codes(&envelope).iter().any(|c| c == code),
            "{arguments}: expected {code}, got {text}"
        );
        let message = envelope["diagnostics"][0]["message"].as_str().unwrap_or("");
        assert!(message.len() > 10, "a reason is given: {text}");
        assert_no_value(&text);
    }
    // None of the refused requests reached the upstream.
    assert_eq!(
        f.upstream.seen().len(),
        before,
        "refused requests were sent"
    );

    // A redirect to another domain is not followed with the credential.
    let (is_error, envelope, text) = web.fetch(json!({
        "reference": "native://app/upstream",
        "url": f.upstream.url("/redirect-other"),
    }));
    assert!(is_error, "{text}");
    assert!(
        diag_codes(&envelope)
            .iter()
            .any(|c| c == "fetch_redirect_refused"),
        "{text}"
    );
    assert!(
        text.contains(&format!("localhost:{port}")),
        "names the target: {text}"
    );
    assert_no_value(&text);
    let seen = f.upstream.seen();
    assert!(
        seen.iter().all(
            |s| s.headers.get("host").map(String::as_str) != Some(&format!("localhost:{port}"))
        ),
        "the redirect target was contacted: {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Approval each, over the remote server
// ---------------------------------------------------------------------------

/// `muster secret approve <id>` from a real terminal (`script` gives the
/// command a pseudo-terminal, as a human at a shell would have).
fn approve_from_terminal(env: &MusterEnv, request_id: &str) {
    let command = format!(
        "{} secret approve {request_id} --yes",
        env!("CARGO_BIN_EXE_muster")
    );
    let out = Command::new("script")
        .args(["-qec", &command, "/dev/null"])
        .env("HOME", env.path())
        .env("XDG_CONFIG_HOME", env.path().join(".config"))
        .env("XDG_STATE_HOME", env.path().join(".local/state"))
        .env("XDG_DATA_HOME", env.path().join(".local/share"))
        .env("XDG_CACHE_HOME", env.path().join(".cache"))
        .stdin(Stdio::null())
        .output()
        .expect("run script(1)");
    assert!(
        out.status.success(),
        "approve: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn approval_each_is_pending_then_approved_then_expires() {
    let f = fixture("");
    seed(&f.env, "app/guarded", VALUE);
    let port = f.upstream.port;
    append_manifest(
        &f.env,
        &format!(
            r#"
[secrets."native://app/guarded"]
allow = ["claude-web"]
approval = "each"
approval_ttl = "3s"

[secrets."native://app/guarded".fetch]
hosts = ["127.0.0.1:{port}"]
paths = ["/echo"]
private_network = true
"#
        ),
    );
    let server = Server::start(&f.env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let args = json!({"reference": "native://app/guarded", "url": f.upstream.url("/echo")});

    let (is_error, envelope, text) = web.fetch(args.clone());
    assert!(is_error, "{text}");
    assert!(
        diag_codes(&envelope).contains(&"secret_approval_required".into()),
        "{text}"
    );
    let (_, requests) = f.env.run_json(&["secret", "requests", "--format", "json"]);
    let pending = requests.result().as_array().unwrap();
    assert_eq!(pending.len(), 1, "{}", requests.raw);
    assert_eq!(pending[0]["agent"], "claude-web");
    assert_eq!(pending[0]["source"], "mcp");
    let request_id = pending[0]["id"].as_str().unwrap().to_owned();
    assert!(
        text.contains(&request_id),
        "the agent is told the request id: {text}"
    );
    assert_eq!(f.upstream.seen().len(), 0);

    approve_from_terminal(&f.env, &request_id);
    let (is_error, envelope, text) = web.fetch(args.clone());
    assert!(!is_error, "{text}");
    assert_eq!(envelope["result"]["status"], 200);
    assert_no_value(&text);
    assert_eq!(f.upstream.seen().len(), 1);

    std::thread::sleep(Duration::from_secs(4));
    let (is_error, envelope, text) = web.fetch(args);
    assert!(is_error, "an expired lease asks again: {text}");
    assert!(
        diag_codes(&envelope).contains(&"secret_approval_required".into()),
        "{text}"
    );
    assert_eq!(f.upstream.seen().len(), 1);
}

// ---------------------------------------------------------------------------
// 5. Revocation takes effect on the next request
// ---------------------------------------------------------------------------

#[test]
fn revoking_an_identity_cuts_its_next_request_without_a_restart() {
    let f = fixture("");
    let server = Server::start(&f.env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let (is_error, _, text) = web.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/echo")}));
    assert!(!is_error, "{text}");
    let mut legacy = Legacy {
        url: &server.base,
        token: &f.web,
        session: None,
    };
    legacy.initialize();

    let (out, envelope) = f.env.run_json(&[
        "--format",
        "json",
        "--yes",
        "remote-agent",
        "revoke",
        "claude-web",
    ]);
    assert!(out.status.success(), "{}", envelope.raw);

    let after = web.call(3, "tools/list", json!({}));
    assert_eq!(after.status, 401, "{}", after.raw);
    assert!(after.headers["www-authenticate"].contains("invalid_token"));
    let session = legacy.call(4, "tools/list", json!({}));
    assert_eq!(
        session.status, 401,
        "an open session is cut too: {}",
        session.raw
    );

    let (_, list) = f
        .env
        .run_json(&["--format", "json", "remote-agent", "list"]);
    let entry = list.result()["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "claude-web")
        .unwrap()
        .clone();
    assert_eq!(entry["status"], "revoked");
    assert!(entry["last_used_at"].is_string(), "{entry}");
    assert!(entry.get("token").is_none() && entry.get("token_hash").is_none());
    // The other identity still works.
    let other = Modern {
        url: &server.base,
        token: Some(&f.other),
    };
    assert_eq!(other.call(5, "tools/list", json!({})).status, 200);
}

// ---------------------------------------------------------------------------
// 6. secret_reveal keeps its two conditions
// ---------------------------------------------------------------------------

#[test]
fn secret_reveal_over_http_needs_the_reveal_list_and_the_allow_list() {
    let f = fixture("");
    let server = Server::start(&f.env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let (is_error, text) = web.tool(
        "secret_reveal",
        json!({"reference": "native://app/upstream"}),
    );
    assert!(is_error, "not on the reveal list: {text}");
    assert!(!text.contains(VALUE));

    let (out, envelope) = f.env.run_json(&[
        "--format",
        "json",
        "--yes",
        "mcp-server",
        "reveal",
        "native://app/upstream",
    ]);
    assert!(out.status.success(), "{}", envelope.raw);
    let other = Modern {
        url: &server.base,
        token: Some(&f.other),
    };
    let (is_error, text) = other.tool(
        "secret_reveal",
        json!({"reference": "native://app/upstream"}),
    );
    assert!(is_error, "listed but not allowed for this identity: {text}");
    assert!(!text.contains(VALUE));

    let (is_error, text) = web.tool(
        "secret_reveal",
        json!({"reference": "native://app/upstream"}),
    );
    assert!(!is_error, "{text}");
    assert!(
        text.contains(VALUE),
        "an explicitly marked secret is revealed"
    );
}

// ---------------------------------------------------------------------------
// 7. The service catalog
// ---------------------------------------------------------------------------

#[test]
fn service_github_needs_no_hosts_and_an_unknown_service_fails_validation() {
    let env = MusterEnv::new();
    init(&env);
    seed(&env, "app/gh", VALUE);
    let token = add_identity(&env, "claude-web");
    append_manifest(
        &env,
        "[secrets.\"native://app/gh\"]\nallow = [\"claude-web\"]\nservice = \"github\"\n",
    );
    let server = Server::start(&env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&token),
    };
    // The catalog rule applies: another host is refused before any network use.
    let (is_error, envelope, text) = web.fetch(json!({
        "reference": "native://app/gh", "url": "https://evil.example.com/user"}));
    assert!(is_error, "{text}");
    assert!(
        diag_codes(&envelope).contains(&"fetch_host_not_allowed".into()),
        "{text}"
    );
    assert!(
        text.contains("api.github.com"),
        "names the allowed hosts: {text}"
    );
    // So is plain HTTP to the right host.
    let (is_error, envelope, text) = web.fetch(json!({
        "reference": "native://app/gh", "url": "http://api.github.com/user"}));
    assert!(is_error, "{text}");
    assert!(
        diag_codes(&envelope).contains(&"fetch_https_required".into()),
        "{text}"
    );
    drop(server);

    // The catalog is visible to people choosing a service.
    let (out, services) = env.run_json(&["--format", "json", "secret", "services"]);
    assert!(out.status.success(), "{}", services.raw);
    let ids: Vec<&str> = services.result()["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    for id in [
        "github",
        "google",
        "slack",
        "linear",
        "notion",
        "openai",
        "anthropic",
        "stripe",
        "workos",
    ] {
        assert!(ids.contains(&id), "{id} missing from {ids:?}");
    }

    let path = env.config_dir().join("muster.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace("service = \"github\"", "service = \"githbu\""),
    )
    .unwrap();
    let out = env
        .run(&["--format", "json", "--yes", "trust", "resign"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "invalid config");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("unknown service `githbu`"), "{stdout}");
    assert!(
        stdout.contains("github"),
        "suggests the closest id: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// 8. Audit
// ---------------------------------------------------------------------------

#[test]
fn every_fetch_leaves_an_audit_event_without_values() {
    let f = fixture("");
    let server = Server::start(&f.env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let (ok_error, _, _) = web.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/echo?q=hidden-query")}));
    assert!(!ok_error);
    let (denied, _, _) = web.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/admin")}));
    assert!(denied);
    let other = Modern {
        url: &server.base,
        token: Some(&f.other),
    };
    let (denied, _, _) = other.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/echo")}));
    assert!(denied);

    let events = audit_events(&f.env);
    assert_eq!(events.len(), 3, "{events:?}");
    let allowed = &events[0];
    assert_eq!(allowed["actor"], "claude-web");
    assert_eq!(allowed["subject"], "native://app/upstream");
    assert_eq!(allowed["method"], "GET");
    assert_eq!(allowed["host"], format!("127.0.0.1:{}", f.upstream.port));
    assert_eq!(allowed["path"], "/echo", "the query is never recorded");
    assert_eq!(allowed["status"], 200);
    assert_eq!(allowed["outcome"], "allowed");
    assert_eq!(events[1]["outcome"], "denied");
    assert_eq!(events[1]["reason"], "fetch_path_not_allowed");
    assert_eq!(events[2]["actor"], "openclaw-ventas");
    assert_eq!(events[2]["reason"], "secret_not_allowed_for_agent");
    let history = std::fs::read_to_string(state_dir(&f.env).join("history.jsonl")).unwrap();
    assert!(!history.contains("hidden-query"));

    // No file Muster wrote holds the value or a token.
    for root in [state_dir(&f.env), f.env.config_dir()] {
        for entry in walk(&root) {
            let bytes = std::fs::read(&entry).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            assert_no_value(&text);
            assert!(
                !text.contains(&f.web),
                "token stored in {}",
                entry.display()
            );
        }
    }
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 9. Limits
// ---------------------------------------------------------------------------

#[test]
fn response_size_limit_and_timeout_are_enforced() {
    let f = fixture("");
    let server = Server::start(
        &f.env,
        &["--fetch-timeout", "1", "--max-response-bytes", "1024"],
    );
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    let (is_error, envelope, text) = web.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/big")}));
    assert!(is_error, "{text}");
    assert!(
        diag_codes(&envelope).contains(&"fetch_response_too_large".into()),
        "{text}"
    );

    let started = std::time::Instant::now();
    let (is_error, envelope, text) = web.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/slow")}));
    assert!(is_error, "{text}");
    assert!(
        diag_codes(&envelope).contains(&"fetch_timeout".into()),
        "{text}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "gave up before the upstream answered"
    );
    assert_no_value(&text);
}

// ---------------------------------------------------------------------------
// 10. stdio client names
// ---------------------------------------------------------------------------

#[test]
fn stdio_client_names_of_pi_and_hermes_resolve_to_their_adapters() {
    use muster::mcp::client_agent;
    for name in ["pi", "pi-mcp-adapter", "pi-mcp-muster", "pi-coding-agent"] {
        assert_eq!(client_agent(name), Some("pi"), "{name}");
    }
    for name in [
        "hermes",
        "Hermes",
        "hermes-agent",
        "Hermes Agent",
        "hermes_agent",
    ] {
        assert_eq!(client_agent(name), Some("hermes"), "{name}");
    }
    for name in ["pi-impersonator", "not-hermes", "mcp", "pi-mcp-"] {
        assert_eq!(client_agent(name), None, "{name}");
    }
}

// ---------------------------------------------------------------------------
// 11. Allow entries for declared identities
// ---------------------------------------------------------------------------

#[test]
fn allow_accepts_declared_identities_and_suggests_on_a_typo() {
    let env = MusterEnv::new();
    init(&env);
    seed(&env, "app/key", VALUE);
    add_identity(&env, "claude-web");
    let text = std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
    assert!(
        text.contains("remote_agents"),
        "declared in the manifest: {text}"
    );
    assert!(!text.contains("mstr_"), "no credential in the manifest");

    let (out, envelope) = env.run_json(&[
        "--format",
        "json",
        "--yes",
        "secret",
        "allow",
        "native://app/key",
        "--entry",
        "claude-web",
    ]);
    assert!(out.status.success(), "{}", envelope.raw);
    assert_eq!(envelope.result()["allow"], json!(["claude-web"]));

    let (out, envelope) = env.run_json(&[
        "--format",
        "json",
        "--yes",
        "secret",
        "allow",
        "native://app/key",
        "--entry",
        "claude-wbe",
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(
        envelope
            .raw
            .to_string()
            .contains("did you mean `claude-web`"),
        "{}",
        envelope.raw
    );

    let path = env.config_dir().join("muster.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        manifest.replace("allow = [\"claude-web\"]", "allow = [\"claude-wbe\"]"),
    )
    .unwrap();
    let out = env
        .run(&["--format", "json", "--yes", "trust", "resign"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("did you mean `claude-web`"), "{stdout}");
}

// ---------------------------------------------------------------------------
// Review fixes: browsers, malformed input, audit of refused CLI calls
// ---------------------------------------------------------------------------

fn options(url: &str, origin: &str) -> (u16, BTreeMap<String, String>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let request = ureq::http::Request::builder()
        .method("OPTIONS")
        .uri(url)
        .header("Origin", origin)
        .header("Access-Control-Request-Method", "POST")
        .header(
            "Access-Control-Request-Headers",
            "authorization, content-type",
        )
        .body(())
        .unwrap();
    let response = agent.run(request).expect("OPTIONS");
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                v.to_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    (response.status().as_u16(), headers)
}

#[test]
fn an_allowed_browser_origin_passes_the_cors_preflight() {
    let f = fixture("");
    let server = Server::start(&f.env, &["--allow-origin", "https://app.example"]);
    let (status, headers) = options(&server.base, "https://app.example");
    assert_eq!(status, 204, "{headers:?}");
    assert_eq!(
        headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("https://app.example")
    );
    let allowed = headers
        .get("access-control-allow-headers")
        .cloned()
        .unwrap_or_default()
        .to_ascii_lowercase();
    for name in ["authorization", "content-type", "mcp-protocol-version"] {
        assert!(allowed.contains(name), "{allowed}");
    }

    // The real request carries the CORS headers too.
    let reply = post(
        &server.base,
        &[
            ("Origin", "https://app.example".to_owned()),
            ("Authorization", format!("Bearer {}", f.web)),
            ("MCP-Protocol-Version", MODERN.to_owned()),
            ("Mcp-Method", "ping".to_owned()),
        ],
        &json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientInfo": {"name": "browser", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}}}}),
    );
    assert_eq!(reply.status, 200, "{}", reply.raw);
    assert_eq!(
        reply
            .headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("https://app.example")
    );

    // Any other origin is still refused, preflight included.
    let (status, headers) = options(&server.base, "https://evil.example");
    assert_eq!(status, 403);
    assert!(!headers.contains_key("access-control-allow-origin"));
}

#[test]
fn a_url_with_a_multibyte_character_is_refused_and_the_server_keeps_serving() {
    let f = fixture("");
    let server = Server::start(&f.env, &[]);
    let web = Modern {
        url: &server.base,
        token: Some(&f.web),
    };
    // More requests than workers: a panicking worker would leave none.
    for _ in 0..10 {
        let (is_error, _, text) = web.fetch(json!({
            "reference": "native://app/upstream", "url": "abcdefg\u{20ac}x"}));
        assert!(is_error, "{text}");
    }
    let (is_error, _, text) = web.fetch(json!({
        "reference": "native://app/upstream", "url": f.upstream.url("/echo")}));
    assert!(!is_error, "{text}");
}

#[test]
fn a_malformed_header_from_the_cli_is_refused_and_audited() {
    let f = fixture("");
    let url = f.upstream.url("/echo");
    let (out, envelope) = f.env.run_json(&[
        "--format",
        "json",
        "secret",
        "fetch",
        "native://app/upstream",
        "--agent",
        "claude-web",
        "--url",
        &url,
        "--header",
        "NoColonHere",
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", envelope.raw);
    assert!(
        envelope.raw.to_string().contains("fetch_invalid_header"),
        "{}",
        envelope.raw
    );
    assert!(f.upstream.seen().is_empty(), "nothing was sent");
    let events = audit_events(&f.env);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["outcome"], "denied");
    assert_eq!(events[0]["reason"], "fetch_invalid_header");
    assert_eq!(events[0]["actor"], "claude-web");
}
