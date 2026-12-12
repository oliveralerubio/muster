//! "Connect with ..." OAuth connections, end to end: the real `muster` CLI
//! against a local fake OAuth provider that issues codes, verifies PKCE,
//! rotates refresh tokens and answers `invalid_grant`.

use crate::fake_oauth;
use crate::support;

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use fake_oauth::{browse, AuthorizeMode, FakeOAuth, CLIENT_ID, CLIENT_SECRET};
use serde_json::Value;
use support::MusterEnv;

/// Longer than the fake's 1-second token lifetime.
const PAST_EXPIRY: Duration = Duration::from_millis(1300);

struct Setup {
    env: MusterEnv,
    fake: FakeOAuth,
    /// Every stdout and stderr byte any muster command printed.
    printed: std::cell::RefCell<Vec<u8>>,
}

impl Setup {
    fn new(revocation: bool) -> Self {
        let env = MusterEnv::new();
        let out = env
            .run(&["--format", "json", "init", "--yes"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let fake = FakeOAuth::start();
        let dir = state_dir(&env).join("connections");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("providers.toml"),
            fake.provider_toml("fake", revocation),
        )
        .unwrap();
        let setup = Self {
            env,
            fake,
            printed: Default::default(),
        };
        let out = setup
            .env
            .run(&[
                "--format",
                "json",
                "connection",
                "app",
                "fake",
                "--value-stdin",
            ])
            .write_stdin(format!("{CLIENT_ID}\n{CLIENT_SECRET}\n"))
            .output()
            .unwrap();
        setup.keep(&out);
        assert!(
            out.status.success(),
            "connection app: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        setup
    }

    fn keep(&self, out: &Output) {
        let mut printed = self.printed.borrow_mut();
        printed.extend_from_slice(&out.stdout);
        printed.extend_from_slice(&out.stderr);
    }

    /// `muster --format json <args>`, its envelope recorded.
    fn json(&self, args: &[&str]) -> (Output, Value) {
        let mut full = vec!["--format", "json"];
        full.extend_from_slice(args);
        let out = self.env.run(&full).output().unwrap();
        self.keep(&out);
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: not JSON ({e}): {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out, envelope)
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (out, envelope) = self.json(args);
        assert!(
            out.status.success() && envelope["ok"] == true,
            "{args:?}: {envelope}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        envelope["result"].clone()
    }

    /// `muster connection add fake --no-browser <extra>`, with this test
    /// playing the user's browser.
    fn connect(&self, extra: &[&str]) -> Connected {
        let mut args = vec![
            "--format",
            "json",
            "connection",
            "add",
            "fake",
            "--no-browser",
            "--timeout",
            "30",
        ];
        args.extend_from_slice(extra);
        let mut child = spawn(&self.env, &args, &[]);
        let (lines, stderr) = drain_stderr(&mut child);
        let url = wait_for_url(&lines, &self.fake.base());
        let callback = browse(&url);
        let connected = finish(child, stderr, url, callback);
        let mut printed = self.printed.borrow_mut();
        printed.extend_from_slice(&connected.stdout);
        printed.extend_from_slice(connected.stderr.as_bytes());
        connected
    }

    fn manifest(&self) -> String {
        std::fs::read_to_string(self.env.config_dir().join("muster.toml")).unwrap()
    }

    fn token_files(&self) -> Vec<PathBuf> {
        let dir = state_dir(&self.env).join("connections/tokens");
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "age"))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn assert_never_printed(&self, needle: &str) {
        let printed = self.printed.borrow();
        assert!(
            !contains(&printed, needle.as_bytes()),
            "a command printed `{needle}`"
        );
    }
}

struct Connected {
    envelope: Value,
    stdout: Vec<u8>,
    stderr: String,
    authorize_url: String,
    callback: (u16, String),
}

impl Connected {
    fn ok(&self) -> bool {
        self.envelope["ok"] == true
    }

    fn error(&self) -> (String, String) {
        let d = &self.envelope["diagnostics"][0];
        (
            d["code"].as_str().unwrap_or_default().to_owned(),
            format!("{} {}", d["message"], d["suggestion"]),
        )
    }
}

fn state_dir(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster")
}

/// A std child process with the same isolation as `MusterEnv::run`.
fn spawn(env: &MusterEnv, args: &[&str], vars: &[(&str, &str)]) -> Child {
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("muster"));
    let path = env.path_var();
    cmd.args(args)
        .env("HOME", env.path())
        .env("XDG_CONFIG_HOME", env.path().join(".config"))
        .env("XDG_STATE_HOME", env.path().join(".local/state"))
        .env("XDG_DATA_HOME", env.path().join(".local/share"))
        .env("XDG_CACHE_HOME", env.path().join(".cache"))
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, _) in std::env::vars() {
        if k.starts_with("MUSTER_") || k == "CLAUDECODE" || k == "CODEX_THREAD_ID" {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in vars {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn muster")
}

fn drain_stderr(child: &mut Child) -> (mpsc::Receiver<String>, std::thread::JoinHandle<String>) {
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut all = String::new();
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            all.push_str(&line);
            all.push('\n');
            let _ = tx.send(line);
        }
        all
    });
    (rx, handle)
}

fn wait_for_url(lines: &mpsc::Receiver<String>, base: &str) -> String {
    let prefix = format!("{base}/authorize?");
    loop {
        let line = lines
            .recv_timeout(Duration::from_secs(30))
            .expect("muster printed no authorization URL on stderr");
        if let Some(at) = line.find(&prefix) {
            return line[at..].split_whitespace().next().unwrap().to_owned();
        }
    }
}

fn finish(
    mut child: Child,
    stderr: std::thread::JoinHandle<String>,
    authorize_url: String,
    callback: (u16, String),
) -> Connected {
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child.wait().unwrap();
    let stderr = stderr.join().unwrap();
    let envelope: Value = serde_json::from_slice(&stdout).unwrap_or_else(|e| {
        panic!(
            "connection add printed no envelope ({e}): {}{stderr}",
            String::from_utf8_lossy(&stdout)
        )
    });
    Connected {
        envelope,
        stdout,
        stderr,
        authorize_url,
        callback,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Every regular file under `root` whose bytes contain `needle`.
fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                if let Ok(bytes) = std::fs::read(&path) {
                    if contains(&bytes, needle.as_bytes()) {
                        found.push(path);
                    }
                }
            }
        }
    }
    found
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn diag_code(envelope: &Value) -> String {
    envelope["diagnostics"][0]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn is_base64url(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// 1. Full connection: S256 PKCE and state in the authorization URL, the code
//    exchanged for tokens, tokens encrypted on disk, and a renewal that
//    leaves the config repository and the signed fleet state untouched.
#[test]
fn connect_uses_pkce_and_state_and_keeps_tokens_encrypted() {
    let s = Setup::new(true);
    s.fake.state().expires_in = Some(1);
    let connected = s.connect(&[]);
    assert!(
        connected.ok(),
        "{}\n{}",
        connected.envelope,
        connected.stderr
    );
    assert_eq!(connected.callback.0, 200, "{}", connected.callback.1);
    assert!(!connected.authorize_url.contains(CLIENT_SECRET));

    let state = s.fake.state();
    let query = &state.authorize_queries[0];
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["client_id"], CLIENT_ID);
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["code_challenge"].len(), 43);
    assert!(is_base64url(&query["code_challenge"]));
    assert!(query["state"].len() >= 32 && is_base64url(&query["state"]));
    assert!(query["redirect_uri"].starts_with("http://127.0.0.1:"));
    assert!(query["redirect_uri"].ends_with("/callback"));
    assert_eq!(query["scope"], "read write");
    // The fake redeemed the code only after checking the S256 verifier.
    assert_eq!(state.code_exchanges, 1);
    let access = state.issued_access[0].clone();
    let refresh = state.issued_refresh[0].clone();
    drop(state);

    for secret in [&access, &refresh, &CLIENT_SECRET.to_owned()] {
        assert_eq!(
            files_containing(&s.env.path(), secret),
            Vec::<PathBuf>::new()
        );
    }
    assert_eq!(s.token_files().len(), 1);
    let manifest = s.manifest();
    assert!(
        manifest.contains("[secrets.\"oauth://fake\"]"),
        "{manifest}"
    );
    assert!(manifest.contains("service = \"fake\""), "{manifest}");

    let listed = s.ok(&["connection", "list"]);
    let fake = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "fake")
        .expect("fake connection listed");
    assert_eq!(fake["state"], "active");
    assert_eq!(fake["service"], "fake");
    assert_eq!(fake["reference"], "oauth://fake");

    let config = s.env.config_dir();
    let head = git(&config, &["rev-parse", "HEAD"]);
    let status = git(&config, &["status", "--porcelain"]);
    let fleet = std::fs::read(config.join("fleet.state.json")).unwrap();

    std::thread::sleep(PAST_EXPIRY);
    s.ok(&["secret", "check", "oauth://fake"]);
    assert_eq!(s.fake.state().refresh_requests, 1);

    assert_eq!(git(&config, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&config, &["status", "--porcelain"]), status);
    assert_eq!(
        std::fs::read(config.join("fleet.state.json")).unwrap(),
        fleet
    );
    let state = s.fake.state();
    for secret in state.issued_access.iter().chain(&state.issued_refresh) {
        assert_eq!(
            files_containing(&s.env.path(), secret),
            Vec::<PathBuf>::new()
        );
        s.assert_never_printed(secret);
    }
}

// 2. A forged state, a callback without a code, and a provider error leave
//    no connection behind and explain what happened.
#[test]
fn bad_callbacks_create_no_connection_and_explain_why() {
    let s = Setup::new(true);
    for (mode, code, words) in [
        (AuthorizeMode::WrongState, "oauth_state_mismatch", "state"),
        (AuthorizeMode::NoCode, "oauth_missing_code", "code"),
        (AuthorizeMode::Denied, "oauth_denied", "access_denied"),
    ] {
        s.fake.state().authorize_mode = mode;
        let connected = s.connect(&[]);
        assert!(
            !connected.ok(),
            "{mode:?} must fail: {}",
            connected.envelope
        );
        let (got, message) = connected.error();
        assert_eq!(got, code, "{mode:?}: {}", connected.envelope);
        assert!(message.contains(words), "{mode:?}: {message}");
        assert!(
            message.contains("muster connection add fake"),
            "{mode:?} must say how to retry: {message}"
        );
        assert_ne!(
            connected.callback.0, 200,
            "the browser page must show the failure"
        );
    }
    assert_eq!(s.fake.state().code_exchanges, 0);
    assert!(!s.manifest().contains("oauth://fake"));
    assert!(s.token_files().is_empty());
    assert_eq!(s.ok(&["connection", "list"]), serde_json::json!([]));
}

// 3. An expired access token is renewed when used; a rotated refresh token
//    is stored (the second renewal only works with the new one).
#[test]
fn expired_token_is_refreshed_on_use_and_rotated_refresh_token_is_kept() {
    let s = Setup::new(true);
    {
        let mut state = s.fake.state();
        state.expires_in = Some(1);
        state.rotate_refresh = true;
    }
    assert!(s.connect(&[]).ok());
    std::thread::sleep(PAST_EXPIRY);
    s.ok(&["secret", "check", "oauth://fake"]);
    assert_eq!(s.fake.state().refresh_requests, 1);
    assert_eq!(
        s.fake.state().issued_refresh.len(),
        2,
        "the fake rotated it"
    );

    std::thread::sleep(PAST_EXPIRY);
    s.ok(&["secret", "check", "oauth://fake"]);
    assert_eq!(s.fake.state().refresh_requests, 2);
    let listed = s.ok(&["connection", "list"]);
    assert_eq!(listed[0]["state"], "active", "{listed}");
    assert!(listed[0]["refreshed_at"].is_string(), "{listed}");
}

// 4. Concurrent uses of an expired token make one renewal request.
#[test]
fn concurrent_uses_of_an_expired_token_refresh_once() {
    let s = Setup::new(true);
    {
        let mut state = s.fake.state();
        state.expires_in = Some(1);
        state.refresh_delay = Duration::from_millis(800);
    }
    assert!(s.connect(&[]).ok());
    std::thread::sleep(PAST_EXPIRY);
    let children: Vec<Child> = (0..4)
        .map(|_| {
            spawn(
                &s.env,
                &["--format", "json", "secret", "check", "oauth://fake"],
                &[],
            )
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(s.fake.state().refresh_requests, 1);
}

// 5. `invalid_grant` marks the connection "needs reconnect", tells the human
//    what to do, and is not retried; connecting again recovers it.
#[test]
fn invalid_grant_needs_reconnect_and_is_not_retried() {
    let s = Setup::new(true);
    s.fake.state().expires_in = Some(1);
    assert!(s.connect(&[]).ok());
    s.fake.state().reject_refresh = true;
    std::thread::sleep(PAST_EXPIRY);
    for _ in 0..2 {
        let (out, envelope) = s.json(&["secret", "check", "oauth://fake"]);
        assert!(!out.status.success());
        assert_eq!(
            diag_code(&envelope),
            "connection_needs_reconnect",
            "{envelope}"
        );
        let text = envelope["diagnostics"][0].to_string();
        assert!(text.contains("muster connection add fake"), "{text}");
        assert!(
            text.contains("invalid_grant") || text.contains("rejected"),
            "{text}"
        );
    }
    assert_eq!(s.fake.state().refresh_requests, 1);
    let listed = s.ok(&["connection", "list"]);
    assert_eq!(listed[0]["state"], "needs_reconnect", "{listed}");
    assert!(listed[0]["message"]
        .as_str()
        .is_some_and(|m| m.contains("muster connection add fake")));

    {
        let mut state = s.fake.state();
        state.reject_refresh = false;
        state.expires_in = Some(3600);
    }
    assert!(s.connect(&[]).ok());
    assert_eq!(s.ok(&["connection", "list"])[0]["state"], "active");
}

// 6. Disconnecting calls the revocation endpoint when there is one and
//    deletes the tokens.
#[test]
fn disconnect_revokes_at_the_provider_and_deletes_tokens() {
    let s = Setup::new(true);
    assert!(s.connect(&[]).ok());
    let refresh = s.fake.state().issued_refresh[0].clone();
    let result = s.ok(&["connection", "rm", "fake", "--yes"]);
    assert_eq!(result["revoked"], true, "{result}");
    assert!(s.fake.state().revoked.contains(&refresh));
    assert!(s.token_files().is_empty());
    assert!(!s.manifest().contains("oauth://fake"));
    assert_eq!(s.ok(&["connection", "list"]), serde_json::json!([]));

    let without = Setup::new(false);
    assert!(without.connect(&[]).ok());
    let result = without.ok(&["connection", "rm", "fake", "--yes"]);
    assert_eq!(result["revoked"], false, "{result}");
    assert_eq!(without.fake.state().revoke_requests, 0);
    assert!(without.token_files().is_empty());
}

// 7. The OAuth app's client secret never appears in argv, stdout, stderr,
//    logs or any plaintext file, though the provider receives it.
#[test]
fn client_secret_never_reaches_argv_stdout_or_logs() {
    let s = Setup::new(true);
    // There is no argument that could carry it.
    let (out, _) = s.json(&["connection", "app", "fake", "--client-secret", "x"]);
    assert_eq!(out.status.code(), Some(2));
    let schema = s.ok(&["schema"]);
    let spec = schema["commands"]
        .as_array()
        .or_else(|| schema.as_array())
        .unwrap()
        .iter()
        .find(|c| c["name"] == "connection.app")
        .expect("connection.app in schema")
        .clone();
    let strings: Vec<&str> = spec["params"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["kind"] == "string")
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(strings, ["service"]);

    // The browser is launched with the authorization URL only.
    let browser_log = s.env.path().join("browser-argv.txt");
    s.env.fake_exe(
        "fake-browser",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n",
            browser_log.display()
        ),
    );
    let browser = s.env.bin.join("fake-browser");
    let mut child = spawn(
        &s.env,
        &[
            "--format",
            "json",
            "connection",
            "add",
            "fake",
            "--timeout",
            "30",
        ],
        &[("MUSTER_BROWSER", browser.to_str().unwrap())],
    );
    let (_lines, stderr) = drain_stderr(&mut child);
    let url = loop {
        if let Ok(text) = std::fs::read_to_string(&browser_log) {
            if let Some(line) = text.lines().find(|l| l.contains("/authorize?")) {
                break line.to_owned();
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!url.contains(CLIENT_SECRET));
    let callback = browse(&url);
    let connected = finish(child, stderr, url, callback);
    s.keep(&Output {
        status: std::process::ExitStatus::default(),
        stdout: connected.stdout.clone(),
        stderr: connected.stderr.clone().into_bytes(),
    });
    assert!(connected.ok(), "{}", connected.envelope);
    s.ok(&["connection", "list"]);
    s.ok(&["connection", "providers"]);
    s.ok(&["secret", "check", "oauth://fake"]);
    s.ok(&["connection", "rm", "fake", "--yes"]);

    assert!(
        s.fake.state().client_secrets_seen >= 1,
        "the provider got it"
    );
    s.assert_never_printed(CLIENT_SECRET);
    assert_eq!(
        files_containing(&s.env.path(), CLIENT_SECRET),
        Vec::<PathBuf>::new()
    );
    let history = std::fs::read_to_string(state_dir(&s.env).join("history.jsonl")).unwrap();
    assert!(history.contains("connection.connect"), "{history}");
    assert!(!history.contains(CLIENT_SECRET));
}

// 8. A connection obeys `allow` and `approval` like any secret, and its
//    token is never revealed, not even once a lease is granted.
#[test]
fn connection_obeys_allow_and_approval_like_any_secret() {
    let s = Setup::new(true);
    let connected = s.connect(&["--allow", "claude", "--approval", "each"]);
    assert!(connected.ok(), "{}", connected.envelope);
    let manifest = s.manifest();
    assert!(manifest.contains("allow = [\"claude\"]"), "{manifest}");
    assert!(manifest.contains("approval = \"each\""), "{manifest}");
    let access = s.fake.state().issued_access[0].clone();

    let get = |agent: &str| {
        s.json(&[
            "secret",
            "get",
            "oauth://fake",
            "--agent",
            agent,
            "--reveal",
            "--yes",
        ])
    };
    let (out, envelope) = get("codex");
    assert!(!out.status.success());
    assert_eq!(
        diag_code(&envelope),
        "secret_not_allowed_for_agent",
        "{envelope}"
    );

    let (out, envelope) = get("claude");
    assert!(!out.status.success());
    assert_eq!(
        diag_code(&envelope),
        "secret_approval_required",
        "{envelope}"
    );

    // The human approves the request (as `muster secret approve` would).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let leases = serde_json::json!({
        "requests": [],
        "leases": [{
            "id": "lease-1",
            "reference": "oauth://fake",
            "agent": "claude",
            "granted_at": now,
            "expires_at": now + 600,
            "granted_by": "human",
        }],
    });
    std::fs::write(
        state_dir(&s.env).join("secret-leases.json"),
        leases.to_string(),
    )
    .unwrap();
    let (out, envelope) = get("claude");
    assert!(!out.status.success(), "{envelope}");
    assert_eq!(
        diag_code(&envelope),
        "connection_token_not_revealable",
        "{envelope}"
    );

    let (out, envelope) = s.json(&[
        "secret",
        "run",
        "--agent",
        "claude",
        "--env",
        "TOKEN=oauth://fake",
        "--yes",
        "--",
        "sh",
        "-c",
        "echo $TOKEN",
    ]);
    assert!(!out.status.success(), "{envelope}");
    assert_eq!(
        diag_code(&envelope),
        "connection_token_not_revealable",
        "{envelope}"
    );
    s.assert_never_printed(&access);
}

// 9. `secret_fetch` with a connection reference calls the API with the
//    current access token (renewed first when it expired), and neither the
//    access token nor the refresh token reaches the agent.
#[test]
fn secret_fetch_uses_the_current_connection_token_without_showing_it() {
    let s = Setup::new(true);
    s.fake.state().expires_in = Some(1);
    assert!(s.connect(&["--allow", "claude"]).ok());
    // The fake provider is not in the broker's service catalog: it needs a
    // usage rule, like any API outside the catalog.
    let path = s.env.config_dir().join("muster.toml");
    let mut manifest = std::fs::read_to_string(&path).unwrap();
    let port = s.fake.port;
    manifest.push_str(&format!(
        "\n[secrets.\"oauth://fake\".fetch]\nhosts = [\"127.0.0.1:{port}\"]\nmethods = [\"GET\"]\npaths = [\"/api/**\"]\nprivate_network = true\n"
    ));
    std::fs::write(&path, manifest).unwrap();
    s.ok(&["trust", "resign", "--yes"]);
    std::thread::sleep(PAST_EXPIRY);

    let url = format!("{}/api/user", s.fake.base());
    let result = s.ok(&[
        "secret",
        "fetch",
        "oauth://fake",
        "--agent",
        "claude",
        "--url",
        &url,
    ]);
    assert_eq!(result["status"], 200, "{result}");
    assert!(result.to_string().contains("octo-fake"), "{result}");
    let state = s.fake.state();
    assert_eq!(
        state.refresh_requests, 1,
        "the expired token was renewed once"
    );
    assert_eq!(state.api_bearers.last(), state.issued_access.last());
    let (access, refresh) = (state.issued_access.clone(), state.issued_refresh.clone());
    drop(state);
    for token in access.iter().chain(&refresh) {
        s.assert_never_printed(token);
    }
    // Outside the rule nothing is sent, and other agents are refused.
    let other = format!("{}/token", s.fake.base());
    let (_, envelope) = s.json(&[
        "secret",
        "fetch",
        "oauth://fake",
        "--agent",
        "claude",
        "--url",
        &other,
    ]);
    assert_eq!(envelope["ok"], false, "{envelope}");
    let (_, envelope) = s.json(&[
        "secret",
        "fetch",
        "oauth://fake",
        "--agent",
        "codex",
        "--url",
        &url,
    ]);
    assert_eq!(
        diag_code(&envelope),
        "secret_not_allowed_for_agent",
        "{envelope}"
    );
    assert_eq!(s.fake.state().api_bearers.len(), 1);

    // With `approval = "each"`, an approval granted for one project does not
    // cover a fetch outside it.
    set_policy_line(&s, "oauth://fake", "approval", "\"each\"");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let leases = serde_json::json!({
        "requests": [],
        "leases": [{
            "id": "lease-1", "reference": "oauth://fake", "agent": "claude",
            "project": "other-project", "granted_at": now, "expires_at": now + 600,
            "granted_by": "human",
        }],
    });
    std::fs::write(
        state_dir(&s.env).join("secret-leases.json"),
        leases.to_string(),
    )
    .unwrap();
    let (_, envelope) = s.json(&[
        "secret",
        "fetch",
        "oauth://fake",
        "--agent",
        "claude",
        "--url",
        &url,
    ]);
    assert_eq!(
        diag_code(&envelope),
        "secret_approval_required",
        "{envelope}"
    );
    assert_eq!(s.fake.state().api_bearers.len(), 1);
}

/// Set `key = value` in the `[secrets."<reference>"]` table of muster.toml and
/// sign the change, as an admin editing the declaration would.
fn set_policy_line(s: &Setup, reference: &str, key: &str, value: &str) {
    let path = s.env.config_dir().join("muster.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    let header = format!("[secrets.\"{reference}\"]\n");
    let start = manifest.find(&header).unwrap() + header.len();
    let end = manifest[start..]
        .find("\n[")
        .map_or(manifest.len(), |i| start + i + 1);
    let mut table: Vec<String> = manifest[start..end]
        .lines()
        .filter(|l| !l.starts_with(&format!("{key} =")))
        .map(str::to_owned)
        .collect();
    table.insert(0, format!("{key} = {value}"));
    let updated = format!(
        "{}{}\n{}",
        &manifest[..start],
        table.join("\n"),
        &manifest[end..]
    );
    std::fs::write(&path, updated).unwrap();
    s.ok(&["trust", "resign", "--yes"]);
}

// 9b. A declaration whose `service` was changed after connecting never sends
//     the stored provider's token to the other provider's hosts.
#[test]
fn secret_fetch_refuses_a_token_from_another_provider() {
    let s = Setup::new(true);
    assert!(s.connect(&["--allow", "claude"]).ok());
    let path = s.env.config_dir().join("muster.toml");
    let port = s.fake.port;
    let mut manifest = std::fs::read_to_string(&path).unwrap();
    manifest.push_str(&format!(
        "\n[secrets.\"oauth://fake\".fetch]\nhosts = [\"127.0.0.1:{port}\"]\nprivate_network = true\n"
    ));
    std::fs::write(&path, manifest).unwrap();
    set_policy_line(&s, "oauth://fake", "service", "\"other\"");
    let url = format!("{}/api/user", s.fake.base());
    let (_, envelope) = s.json(&[
        "secret",
        "fetch",
        "oauth://fake",
        "--agent",
        "claude",
        "--url",
        &url,
    ]);
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert!(
        envelope.to_string().contains("declared for `other`"),
        "{envelope}"
    );
    assert!(s.fake.state().api_bearers.is_empty(), "nothing was sent");
}

// 12. A provider that echoes what it received in its error text (the refresh
//     token, the PKCE verifier, the client secret) never gets those values
//     printed or stored in a readable message.
#[test]
fn provider_error_text_never_reveals_tokens_or_the_client_secret() {
    let s = Setup::new(true);
    {
        let mut state = s.fake.state();
        state.echo_secrets_in_errors = true;
        state.reject_exchange = true;
    }
    let failed = s.connect(&[]);
    assert!(!failed.ok());
    let verifier = s.fake.state().last_verifier.clone();
    assert!(verifier.len() >= 43);
    s.assert_never_printed(&verifier);
    s.assert_never_printed(CLIENT_SECRET);
    assert!(
        failed.envelope.to_string().contains("<redacted>"),
        "{}",
        failed.envelope
    );

    {
        let mut state = s.fake.state();
        state.reject_exchange = false;
        state.expires_in = Some(1);
    }
    assert!(s.connect(&[]).ok());
    let refresh = s.fake.state().issued_refresh[0].clone();
    s.fake.state().reject_refresh = true;
    std::thread::sleep(PAST_EXPIRY);
    let (_, envelope) = s.json(&["secret", "check", "oauth://fake"]);
    assert_eq!(
        diag_code(&envelope),
        "connection_needs_reconnect",
        "{envelope}"
    );
    s.ok(&["connection", "list"]);
    let text = s
        .env
        .run(&["--format", "text", "connection", "list"])
        .output()
        .unwrap();
    assert!(text.status.success());
    s.keep(&text);
    // The reason is stored with the record; it must be redacted there too.
    assert!(String::from_utf8_lossy(&text.stdout).contains("<redacted>"));
    s.assert_never_printed(&refresh);
    s.assert_never_printed(CLIENT_SECRET);
}

// 13. Two overlapping attempts for the same connection id with different
//     providers: the second cannot take over the first connection's
//     declaration (and its allow list) or its tokens.
#[test]
fn overlapping_attempts_cannot_swap_a_connections_provider() {
    let s = Setup::new(true);
    let dir = state_dir(&s.env).join("connections");
    let mut catalog = std::fs::read_to_string(dir.join("providers.toml")).unwrap();
    catalog.push_str(&s.fake.provider_toml("other", true));
    std::fs::write(dir.join("providers.toml"), catalog).unwrap();
    s.env
        .run(&["connection", "app", "other", "--value-stdin"])
        .write_stdin(format!("{CLIENT_ID}\n{CLIENT_SECRET}\n"))
        .assert()
        .success();

    let start = |service: &str, id: &str, extra: &[&str]| {
        let mut args = vec![
            "--format",
            "json",
            "connection",
            "add",
            service,
            "--id",
            id,
            "--no-browser",
            "--timeout",
            "30",
        ];
        args.extend_from_slice(extra);
        let mut child = spawn(&s.env, &args, &[]);
        let (lines, stderr) = drain_stderr(&mut child);
        let url = wait_for_url(&lines, &s.fake.base());
        (child, stderr, url)
    };
    let (first, first_err, first_url) = start("fake", "shared", &["--allow", "claude"]);
    let (second, second_err, second_url) = start("other", "shared", &[]);
    let callback = browse(&first_url);
    let first = finish(first, first_err, first_url, callback);
    assert!(first.ok(), "{}", first.envelope);
    let callback = browse(&second_url);
    let second = finish(second, second_err, second_url, callback);
    assert!(!second.ok(), "{}", second.envelope);
    assert_eq!(
        second.error().0,
        "connection_service_conflict",
        "{}",
        second.envelope
    );

    let manifest = s.manifest();
    assert!(manifest.contains("service = \"fake\""), "{manifest}");
    assert!(!manifest.contains("service = \"other\""), "{manifest}");
    let listed = s.ok(&["connection", "list"]);
    assert_eq!(listed[0]["service"], "fake", "{listed}");
    assert_eq!(listed[0]["state"], "active", "{listed}");
    // The losing attempt's grant is revoked, the first one's tokens still work.
    {
        let state = s.fake.state();
        assert!(state.revoked.contains(&state.issued_refresh[1]));
        assert!(!state.revoked.contains(&state.issued_refresh[0]));
    }

    // Same race, but the declaration is changed to the second provider while
    // its attempt waits: the stored tokens still belong to the first one, so
    // the second attempt is refused too.
    let (pending, pending_err, pending_url) = start("other", "swap", &[]);
    assert!(s.connect(&["--id", "swap", "--allow", "claude"]).ok());
    let path = s.env.config_dir().join("muster.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    let at = manifest.find("\"oauth://swap\"").unwrap();
    let (head, tail) = manifest.split_at(at);
    let tail = tail.replacen("service = \"fake\"", "service = \"other\"", 1);
    std::fs::write(&path, format!("{head}{tail}")).unwrap();
    s.ok(&["trust", "resign", "--yes"]);
    let callback = browse(&pending_url);
    let pending = finish(pending, pending_err, pending_url, callback);
    assert!(!pending.ok(), "{}", pending.envelope);
    assert_eq!(
        pending.error().0,
        "connection_service_conflict",
        "{}",
        pending.envelope
    );
    let listed = s.ok(&["connection", "list"]);
    let swap = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "swap")
        .unwrap();
    assert_eq!(swap["service"], "fake", "{listed}");
}

// 11. The renewal logic runs against an in-memory token store with no files,
//     so another persistence (Cloud's PostgreSQL) can plug in.
mod in_memory {
    use super::fake_oauth::{FakeOAuth, CLIENT_ID, CLIENT_SECRET};
    use muster::connections::oauth::{self, OAuthApp};
    use muster::connections::{
        self, AppCredentials, Catalog, Connections, MemoryTokenStore, NoEvents, TokenRecord,
        TokenStatus, TokenStore,
    };
    use muster::errors::MusterError;
    use muster::secrets::SecretValue;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;

    struct StaticApp;
    impl AppCredentials for StaticApp {
        fn app(&self, service: &str) -> Result<OAuthApp, MusterError> {
            assert_eq!(service, "fake");
            Ok(OAuthApp {
                client_id: SecretValue::new(CLIENT_ID.into()),
                client_secret: Some(SecretValue::new(CLIENT_SECRET.into())),
            })
        }
    }

    static NOW: AtomicI64 = AtomicI64::new(0);
    fn clock() -> i64 {
        NOW.load(Ordering::SeqCst)
    }

    #[test]
    fn refresh_logic_works_with_an_in_memory_token_store() {
        let fake = FakeOAuth::start();
        {
            let mut state = fake.state();
            state.expires_in = Some(3600);
            state.refresh_delay = Duration::from_millis(400);
        }
        let catalog = Catalog::with_extra_toml(&fake.provider_toml("fake", true)).unwrap();
        let spec = catalog.get("fake").unwrap().clone();
        let app = StaticApp.app("fake").unwrap();
        let store = MemoryTokenStore::default();
        NOW.store(1_000_000, Ordering::SeqCst);

        // The flow Cloud uses with its own redirect URI: no loopback listener.
        let redirect = "https://cloud.example/oauth/callback";
        let scopes = vec!["read".to_owned()];
        let request = oauth::authorization_request(&spec, &app, redirect, &scopes).unwrap();
        assert!(request.url.contains("code_challenge_method=S256"));
        let agent: ureq::Agent = ureq::config::Config::builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let response = agent.get(&request.url).call().unwrap();
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let query = super::fake_oauth::parse_query(location.split_once('?').unwrap().1);
        assert_eq!(query["state"], request.state.expose());
        let tokens =
            oauth::exchange_code(&spec, &app, &query["code"], &request.verifier, redirect).unwrap();
        store
            .save(&TokenRecord::from_response(
                "work",
                "fake",
                tokens,
                &scopes,
                clock(),
            ))
            .unwrap();

        let events = NoEvents;
        let connections = Connections {
            catalog: &catalog,
            apps: &StaticApp,
            tokens: &store,
            events: &events,
            clock,
        };
        assert!(
            connections::credential_for(&connections, "native://app/api")
                .unwrap()
                .is_none()
        );
        let first = connections::credential_for(&connections, "oauth://work")
            .unwrap()
            .unwrap();
        assert_eq!(first.expose(), fake.state().issued_access[0]);
        assert_eq!(
            fake.state().refresh_requests,
            0,
            "a valid token is not refreshed"
        );

        // An hour later the token has expired: four concurrent uses, one refresh.
        NOW.fetch_add(3600, Ordering::SeqCst);
        let tokens: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        connections::credential_for(&connections, "oauth://work")
                            .unwrap()
                            .unwrap()
                            .expose()
                            .to_owned()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(fake.state().refresh_requests, 1);
        let renewed = fake.state().issued_access[1].clone();
        assert!(tokens.iter().all(|t| *t == renewed));
        let record = store.load("work").unwrap().unwrap();
        assert_eq!(
            record.refresh_token.unwrap().expose(),
            fake.state().issued_refresh[1],
            "the rotated refresh token is stored"
        );

        // A dead grant: one request, then "needs reconnect" without retrying.
        fake.state().reject_refresh = true;
        NOW.fetch_add(7200, Ordering::SeqCst);
        for _ in 0..3 {
            let err = connections::credential_for(&connections, "oauth://work").unwrap_err();
            assert_eq!(err.code(), "connection_needs_reconnect", "{err}");
        }
        assert_eq!(fake.state().refresh_requests, 2);
        assert_eq!(
            store.load("work").unwrap().unwrap().status,
            TokenStatus::NeedsReconnect
        );
    }
}

#[test]
fn temporary_connection_never_renews_and_requires_provider_expiry() {
    let s = Setup::new(true);
    for expiry in [None, Some(3601)] {
        s.fake.state().expires_in = expiry;
        let connected = s.connect(&["--temporary"]);
        assert!(!connected.ok());
        assert!(connected.error().1.contains("3600"));
        assert!(s.token_files().is_empty());
    }
    s.fake.state().expires_in = Some(1);
    let connected = s.connect(&["--temporary"]);
    assert!(connected.ok());
    assert_eq!(connected.envelope["result"]["refreshable"], false);
    std::thread::sleep(PAST_EXPIRY);
    let (_, result) = s.json(&["secret", "check", "oauth://fake"]);
    assert!(!result["ok"].as_bool().unwrap());
    assert_eq!(s.fake.state().refresh_requests, 0);
}
