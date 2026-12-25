//! `muster mcp --http <addr>`: the MCP server over Streamable HTTP for remote
//! agents (Claude web, Hermes, OpenClaw, custom agents).
//!
//! - One endpoint, `POST /mcp`, answered with `application/json`. `GET` and
//!   `DELETE` without a legacy session answer 405; `GET /healthz` is a probe
//!   for the TLS proxy in front.
//! - Dual era. A request with per-request `_meta` is served statelessly per
//!   revision 2026-07-28 (`server/discover`, header/body validation,
//!   `UnsupportedProtocolVersionError`). An `initialize` request opens a
//!   legacy session (2025-11-25 and earlier) bound to the calling identity.
//! - Every request needs `Authorization: Bearer <token>` of an active remote
//!   agent identity; the identity file is read on every request, so a
//!   revocation applies to the next one. Missing or bad tokens get 401 with
//!   a `WWW-Authenticate: Bearer` challenge (RFC 6750).
//! - A present `Origin` header must be on the `--allow-origin` list (403
//!   otherwise), against DNS rebinding from browsers.
//! - Tools are those of the stdio server plus `secret_fetch`; the identity
//!   id is the agent every secret policy is checked for.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tiny_http::{Header, Method, Request, Response};

use crate::broker::local::LocalIdentities;
use crate::context::{Context, Globals};
use crate::errors::MusterError;
use crate::http_listener;
use crate::output::{self, Envelope, Format};
use crate::registry::Params;

use super::{Tool, HTTP_TOOLS, TOOLS};

/// Revisions served statelessly, newest first.
const MODERN_VERSIONS: &[&str] = &["2026-07-28"];
/// Revisions served through an `initialize` session, newest first.
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Request bodies above this are refused (a fetch body plus JSON overhead).
const MAX_BODY: u64 = 4 * 1024 * 1024;
const WORKERS: usize = 8;
const MAX_SESSIONS: usize = 1024;
const SESSION_IDLE: Duration = Duration::from_secs(24 * 3600);

struct Session {
    agent: String,
    client: String,
    seen: Instant,
}

struct Shared {
    globals: Globals,
    identities: LocalIdentities,
    origins: Vec<String>,
    fetch_timeout: Option<i64>,
    max_response_bytes: Option<i64>,
    sessions: Mutex<HashMap<String, Session>>,
}

fn usage(globals: &Globals, err: MusterError) -> i32 {
    if globals.format == Some(Format::Json) {
        let envelope = Envelope::new("mcp", false, Value::Null, vec![err.to_diagnostic()]);
        output::render(&envelope, Format::Json, globals.quiet);
    } else {
        eprintln!("muster mcp: error[{}]: {err}", err.code());
    }
    err.exit_code()
}

/// Serve until interrupted (SIGINT exits 130 from `main`).
pub fn serve(globals: Globals, params: &Params) -> i32 {
    let addr = params.get_string("http").unwrap_or("127.0.0.1:8765");
    if params.get_string("agent").is_some() {
        return usage(
            &globals,
            MusterError::Usage(
                "--agent pins a stdio client; over --http each token is its own identity".into(),
            ),
        );
    }
    if let Err(err) = crate::commands::secret_fetch::limits(&{
        let mut p = Params::default();
        if let Some(t) = params.get_int("fetch-timeout") {
            p.set("timeout", json!(t));
        }
        if let Some(b) = params.get_int("max-response-bytes") {
            p.set("max-response-bytes", json!(b));
        }
        p
    }) {
        return usage(&globals, err);
    }
    let origins: Vec<String> = params
        .get_list("allow-origin")
        .into_iter()
        .map(|o| o.trim_end_matches('/').to_ascii_lowercase())
        .collect();
    let ctx = match Context::new(globals.clone()) {
        Ok(ctx) => ctx,
        Err(err) => return usage(&globals, err),
    };
    let server = match http_listener::serve(addr) {
        Ok(server) => Arc::new(server),
        Err(e) => {
            return usage(
                &globals,
                MusterError::Operational(format!("cannot listen on {addr}: {e}")),
            )
        }
    };
    let bound = server
        .server_addr()
        .to_ip()
        .map_or_else(|| addr.to_owned(), |a| a.to_string());
    eprintln!("muster mcp: serving MCP over Streamable HTTP at http://{bound}/mcp");
    eprintln!(
        "muster mcp: agents authenticate with `Authorization: Bearer <token>` from \
         `muster remote-agent add <id>`; put a TLS proxy such as Caddy in front"
    );
    let shared = Arc::new(Shared {
        globals,
        identities: LocalIdentities::new(&ctx.state_dir),
        origins,
        fetch_timeout: params.get_int("fetch-timeout"),
        max_response_bytes: params.get_int("max-response-bytes"),
        sessions: Mutex::new(HashMap::new()),
    });
    #[cfg(all(target_env = "musl", target_pointer_width = "64"))]
    muster_alloc::return_freed_memory_at_once();
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let server = Arc::clone(&server);
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                for request in server.incoming_requests() {
                    // A bug in one request must not take a worker down with
                    // it; the dropped request is answered 500 by tiny_http.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handle(&shared, request);
                    }));
                }
            })
        })
        .collect();
    for worker in workers {
        let _ = worker.join();
    }
    0
}

struct Reply {
    status: u16,
    body: Option<Value>,
    headers: Vec<(&'static str, String)>,
}

impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
            headers: Vec::new(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            body: None,
            headers: Vec::new(),
        }
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    super::error(id, code, message)
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

/// Request headers a browser client may send (CORS preflight).
const CORS_ALLOW_HEADERS: &str = "Authorization, Content-Type, Accept, MCP-Protocol-Version, \
     Mcp-Method, Mcp-Name, Mcp-Session-Id, Last-Event-ID";
/// Response headers a browser client may read.
const CORS_EXPOSE_HEADERS: &str = "Mcp-Session-Id, MCP-Protocol-Version, WWW-Authenticate";

/// The request's `Origin` when it is one of `--allow-origin`.
fn allowed_origin(shared: &Shared, request: &Request) -> Option<String> {
    let origin = header(request, "Origin")?;
    shared
        .origins
        .contains(&origin.trim_end_matches('/').to_ascii_lowercase())
        .then(|| origin.to_owned())
}

fn handle(shared: &Shared, mut request: Request) {
    let mut reply = route(shared, &mut request);
    if let Some(origin) = allowed_origin(shared, &request) {
        reply = reply
            .header("Access-Control-Allow-Origin", origin)
            .header("Vary", "Origin")
            .header("Access-Control-Expose-Headers", CORS_EXPOSE_HEADERS);
    }
    let body = reply
        .body
        .as_ref()
        .map(Value::to_string)
        .unwrap_or_default();
    let mut response = Response::from_string(body).with_status_code(reply.status);
    if reply.body.is_some() {
        response = response.with_header(
            Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).expect("header"),
        );
    }
    response = response
        .with_header(Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).expect("header"));
    for (name, value) in reply.headers {
        if let Ok(h) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response = response.with_header(h);
        }
    }
    let _ = request.respond(response);
}

fn route(shared: &Shared, request: &mut Request) -> Reply {
    let path = request.url().split('?').next().unwrap_or("").to_owned();
    let method = request.method().clone();
    if path == "/healthz" && method == Method::Get {
        return Reply::json(200, json!({"ok": true}));
    }
    if path != "/mcp" {
        return Reply::json(404, json!({"error": "not found; the MCP endpoint is /mcp"}));
    }
    if let Some(origin) = header(request, "Origin") {
        let origin = origin.trim_end_matches('/').to_ascii_lowercase();
        if !shared.origins.contains(&origin) {
            return Reply::json(
                403,
                json!({"jsonrpc": "2.0", "error": {"code": INVALID_REQUEST,
                    "message": format!("origin {origin} is not allowed; start the server with --allow-origin {origin} if it should be")}}),
            );
        }
    }
    if method == Method::Options {
        // A browser preflight carries no credentials; it only learns what
        // the real request may send. Unknown origins were refused above.
        return Reply::empty(204)
            .header("Allow", "POST, DELETE, OPTIONS")
            .header("Access-Control-Allow-Methods", "POST, DELETE")
            .header("Access-Control-Allow-Headers", CORS_ALLOW_HEADERS)
            .header("Access-Control-Max-Age", "600");
    }
    let agent = match authenticate(shared, request) {
        Ok(agent) => agent,
        Err(reply) => return reply,
    };
    match method {
        Method::Post => {}
        Method::Delete => {
            let Some(id) = header(request, "Mcp-Session-Id") else {
                return Reply::empty(405).header("Allow", "POST");
            };
            let mut sessions = shared.sessions.lock().unwrap_or_else(|e| e.into_inner());
            return match sessions.get(id) {
                Some(s) if s.agent == agent => {
                    sessions.remove(&id.to_owned());
                    Reply::empty(204)
                }
                _ => Reply::empty(404),
            };
        }
        _ => return Reply::empty(405).header("Allow", "POST"),
    }
    let mut raw = Vec::new();
    if request
        .as_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut raw)
        .is_err()
    {
        return Reply::json(
            400,
            rpc_error(Value::Null, PARSE_ERROR, "cannot read the body"),
        );
    }
    if raw.len() as u64 > MAX_BODY {
        return Reply::json(
            413,
            rpc_error(Value::Null, INVALID_REQUEST, "request too large"),
        );
    }
    let message: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => {
            return Reply::json(
                400,
                rpc_error(Value::Null, PARSE_ERROR, &format!("parse error: {e}")),
            )
        }
    };
    if message.is_array() {
        return Reply::json(
            400,
            rpc_error(
                Value::Null,
                INVALID_REQUEST,
                "JSON-RPC batches are not supported",
            ),
        );
    }
    let Some(rpc_method) = message.get("method").and_then(Value::as_str) else {
        return Reply::json(
            400,
            rpc_error(
                message.get("id").cloned().unwrap_or(Value::Null),
                INVALID_REQUEST,
                "expected a JSON-RPC request or notification",
            ),
        );
    };
    let rpc_method = rpc_method.to_owned();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let id = message.get("id").cloned();
    if rpc_method == "initialize" {
        return legacy_initialize(shared, &agent, id, &params);
    }
    if let Some(session) = header(request, "Mcp-Session-Id") {
        let session = session.to_owned();
        return legacy(shared, request, &agent, &session, id, &rpc_method, &params);
    }
    let has_meta = params
        .pointer(&format!("/_meta/{}", META_VERSION.replace('/', "~1")))
        .is_some();
    if has_meta
        || header(request, "MCP-Protocol-Version").is_some_and(|v| MODERN_VERSIONS.contains(&v))
    {
        return modern(shared, request, &agent, id, &rpc_method, &params);
    }
    Reply::json(
        400,
        rpc_error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            &format!(
                "send per-request _meta (protocol {}) or open a session with initialize \
                 (protocols {})",
                MODERN_VERSIONS.join(", "),
                LEGACY_VERSIONS.join(", ")
            ),
        ),
    )
}

fn challenge(error: Option<&str>) -> String {
    match error {
        None => "Bearer realm=\"muster\"".into(),
        Some(description) => format!(
            "Bearer realm=\"muster\", error=\"invalid_token\", error_description=\"{description}\""
        ),
    }
}

fn authenticate(shared: &Shared, request: &Request) -> Result<String, Reply> {
    let unauthorized = |error: Option<&str>, message: &str| {
        Reply::json(
            401,
            json!({"jsonrpc": "2.0", "error": {"code": INVALID_REQUEST, "message": message}}),
        )
        .header("WWW-Authenticate", challenge(error))
    };
    let Some(value) = header(request, "Authorization") else {
        return Err(unauthorized(
            None,
            "missing Authorization: Bearer <token>; create one with `muster remote-agent add <id>`",
        ));
    };
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(str::trim)
        .unwrap_or("");
    if token.is_empty() {
        return Err(unauthorized(
            Some("expected a Bearer token"),
            "expected Authorization: Bearer <token>",
        ));
    }
    match shared.identities.authenticate(token) {
        Ok(Some(agent)) => Ok(agent),
        Ok(None) => Err(unauthorized(
            Some("unknown or revoked token"),
            "the token is unknown or its identity was revoked",
        )),
        Err(e) => Err(Reply::json(
            500,
            rpc_error(
                Value::Null,
                INVALID_REQUEST,
                &format!("cannot check the token: {e}"),
            ),
        )),
    }
}

/// Decode the `=?base64?...?=` sentinel of `Mcp-Name` / `Mcp-Param-*`.
fn decode_header_value(value: &str) -> Option<String> {
    let Some(inner) = value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    else {
        return Some(value.to_owned());
    };
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for c in inner.bytes().filter(|&c| c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(v);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    String::from_utf8(out).ok()
}

fn mismatch(id: Option<Value>, message: String) -> Reply {
    Reply::json(
        400,
        rpc_error(id.unwrap_or(Value::Null), HEADER_MISMATCH, &message),
    )
}

fn all_versions() -> Vec<&'static str> {
    MODERN_VERSIONS
        .iter()
        .chain(LEGACY_VERSIONS)
        .copied()
        .collect()
}

const INSTRUCTIONS: &str =
    "Tools return the same JSON envelope as `muster --format json <command>`. \
    Use secret_fetch to call an HTTP API with a secret you never see: name the secret reference \
    and the request, and Muster attaches the credential. secret_list_meta lists secret \
    references without values. A refusal explains what a human must change.";

fn modern(
    shared: &Shared,
    request: &Request,
    agent: &str,
    id: Option<Value>,
    method: &str,
    params: &Value,
) -> Reply {
    let meta = params.get("_meta");
    let body_version = meta
        .and_then(|m| m.get(META_VERSION))
        .and_then(Value::as_str);
    let Some(header_version) = header(request, "MCP-Protocol-Version") else {
        return mismatch(id, "missing MCP-Protocol-Version header".into());
    };
    let Some(body_version) = body_version else {
        return mismatch(id, format!("missing _meta.{META_VERSION}"));
    };
    if header_version != body_version {
        return mismatch(
            id,
            format!(
                "Header mismatch: MCP-Protocol-Version header value '{header_version}' does not \
                 match body value '{body_version}'"
            ),
        );
    }
    if !MODERN_VERSIONS.contains(&body_version) {
        return Reply::json(
            400,
            json!({"jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "error": {
                "code": UNSUPPORTED_VERSION,
                "message": "Unsupported protocol version",
                "data": {"supported": all_versions(), "requested": body_version},
            }}),
        );
    }
    match header(request, "Mcp-Method") {
        Some(m) if m == method => {}
        Some(m) => {
            return mismatch(
                id,
                format!("Header mismatch: Mcp-Method header value '{m}' does not match body value '{method}'"),
            )
        }
        None => return mismatch(id, "missing Mcp-Method header".into()),
    }
    if method == "tools/call" {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        match header(request, "Mcp-Name").map(decode_header_value) {
            Some(Some(h)) if h == name => {}
            Some(_) => {
                return mismatch(
                    id,
                    format!("Header mismatch: Mcp-Name header does not match body value '{name}'"),
                )
            }
            None => return mismatch(id, "missing Mcp-Name header".into()),
        }
    }
    let Some(id) = id else {
        return Reply::empty(202);
    };
    let client = meta
        .and_then(|m| m.get(META_CLIENT))
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let complete = |mut result: Value| {
        result["resultType"] = json!("complete");
        Reply::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
    };
    match method {
        "server/discover" => complete(json!({
            "supportedVersions": all_versions(),
            "capabilities": {"tools": {}},
            "_meta": {"io.modelcontextprotocol/serverInfo":
                {"name": "muster", "version": env!("CARGO_PKG_VERSION")}},
            "instructions": INSTRUCTIONS,
        })),
        "ping" => complete(json!({})),
        "tools/list" => complete(json!({"tools": tool_list()})),
        "tools/call" => match call(shared, agent, &client, params) {
            Ok(result) => complete(result),
            Err((code, message)) => Reply::json(200, rpc_error(id, code, &message)),
        },
        _ => Reply::json(
            404,
            rpc_error(id, METHOD_NOT_FOUND, &format!("method not found: {method}")),
        ),
    }
}

fn tool_list() -> Vec<Value> {
    TOOLS.iter().chain(HTTP_TOOLS).map(Tool::describe).collect()
}

fn new_session_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn legacy_initialize(shared: &Shared, agent: &str, id: Option<Value>, params: &Value) -> Reply {
    let Some(id) = id else {
        return Reply::json(
            400,
            rpc_error(Value::Null, INVALID_REQUEST, "initialize needs an id"),
        );
    };
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .filter(|v| LEGACY_VERSIONS.contains(v))
        .unwrap_or(LEGACY_VERSIONS[0]);
    let client = params
        .pointer("/clientInfo/name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some(session) = new_session_id() else {
        return Reply::json(
            500,
            rpc_error(id, INVALID_REQUEST, "no randomness for a session"),
        );
    };
    {
        let mut sessions = shared.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|_, s| s.seen.elapsed() < SESSION_IDLE);
        if sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.seen)
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(
            session.clone(),
            Session {
                agent: agent.to_owned(),
                client,
                seen: Instant::now(),
            },
        );
    }
    let result = json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "muster", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    });
    Reply::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
        .header("Mcp-Session-Id", session)
}

#[allow(clippy::too_many_arguments)]
fn legacy(
    shared: &Shared,
    request: &Request,
    agent: &str,
    session: &str,
    id: Option<Value>,
    method: &str,
    params: &Value,
) -> Reply {
    let client = {
        let mut sessions = shared.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match sessions.get_mut(session) {
            // A session belongs to the identity that opened it.
            Some(s) if s.agent == agent => {
                s.seen = Instant::now();
                s.client.clone()
            }
            _ => {
                return Reply::json(
                    404,
                    rpc_error(
                        id.unwrap_or(Value::Null),
                        INVALID_REQUEST,
                        "unknown session; send initialize again",
                    ),
                )
            }
        }
    };
    if let Some(version) = header(request, "MCP-Protocol-Version") {
        if !LEGACY_VERSIONS.contains(&version) {
            return Reply::json(
                400,
                rpc_error(
                    id.unwrap_or(Value::Null),
                    INVALID_REQUEST,
                    &format!("unsupported MCP-Protocol-Version {version} for a session"),
                ),
            );
        }
    }
    let Some(id) = id else {
        return Reply::empty(202);
    };
    let outcome = match method {
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_list()})),
        "tools/call" => call(shared, agent, &client, params),
        _ => Err((METHOD_NOT_FOUND, format!("method not found: {method}"))),
    };
    Reply::json(
        200,
        match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => rpc_error(id, code, &message),
        },
    )
}

fn call(
    shared: &Shared,
    agent: &str,
    client: &str,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let tool = Tool::find(name, true)
        .ok_or_else(|| (INVALID_PARAMS, format!("unknown tool: `{name}`")))?;
    let empty = Value::Object(Map::new());
    let mut arguments = tool
        .arguments(params.get("arguments").unwrap_or(&empty))
        .map_err(|message| (INVALID_PARAMS, message))?;
    if tool.name == "secret_fetch" {
        if let Some(t) = shared.fetch_timeout {
            arguments.set("timeout", json!(t));
        }
        if let Some(b) = shared.max_response_bytes {
            arguments.set("max-response-bytes", json!(b));
        }
    }
    let envelope = super::run_tool(&shared.globals, tool, &arguments, Some(agent), Some(client));
    Ok(json!({
        "content": [{"type": "text", "text": output::json_text(&envelope)}],
        "isError": !envelope.ok,
    }))
}
