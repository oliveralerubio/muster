use crate::support;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// tiny_http switches to chunked transfer encoding for bodies over 32 KiB.
/// Works on bytes: a chunk may end in the middle of a character.
fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut rest = raw;
    let mut body = Vec::new();
    loop {
        let line_end = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size line");
        let size_line = std::str::from_utf8(&rest[..line_end]).unwrap();
        let size_hex = size_line.split(';').next().unwrap().trim();
        let size = usize::from_str_radix(size_hex, 16).expect("hex chunk size");
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        body.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    body
}

struct Ui {
    child: Child,
    token: String,
    address: String,
}

impl Ui {
    fn start(env: &support::MusterEnv) -> Self {
        // Doctor probes agents on PATH; use only this simulated machine's executables.
        env.link_system_exe("git");
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("muster"));
        command
            .args(["ui", "--no-open", "--port", "0"])
            .stdin(Stdio::null());
        Self::launch(env, command)
    }

    /// Like [`Ui::start`], on a terminal whose keyboard is the child's stdin.
    #[cfg(target_os = "linux")]
    fn start_on_a_terminal(env: &support::MusterEnv) -> Self {
        env.link_system_exe("git");
        let muster = assert_cmd::cargo::cargo_bin("muster");
        let mut command = Command::new("/usr/bin/script");
        command
            .arg("-qec")
            .arg(format!("'{}' ui --no-open --port 0", muster.display()))
            .arg("/dev/null")
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::piped());
        Self::launch(env, command)
    }

    fn launch(env: &support::MusterEnv, mut command: Command) -> Self {
        command
            .env("HOME", env.home.path())
            .env("XDG_CONFIG_HOME", env.home.path().join(".config"))
            .env("XDG_STATE_HOME", env.home.path().join(".local/state"))
            .env("XDG_DATA_HOME", env.home.path().join(".local/share"))
            .env("XDG_CACHE_HOME", env.home.path().join(".cache"))
            .env("PATH", &env.bin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, _) in std::env::vars() {
            if key.starts_with("MUSTER_") {
                command.env_remove(key);
            }
        }
        let mut child = command.spawn().expect("start muster ui");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read UI startup line");
        if line.is_empty() {
            let output = child.wait_with_output().expect("collect failed UI output");
            panic!(
                "muster ui must start and print its URL; exit={:?}, stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let (url, address) = parse_url(line.trim());
        let token = url.split("token=").nth(1).expect("URL token").to_string();
        // The line is the contract; a terminal goes on writing after it.
        std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
        Self {
            child,
            token,
            address,
        }
    }

    fn request(
        &mut self,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(&self.address).expect("connect to UI localhost");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let body = body.unwrap_or("");
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.address
        )
        .unwrap();
        if let Some(cookie) = cookie {
            write!(stream, "Cookie: {cookie}\r\n").unwrap();
        }
        if !body.is_empty() {
            write!(
                stream,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            )
            .unwrap();
        }
        write!(stream, "\r\n{body}").unwrap();
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .expect("read HTTP response");
        let end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP headers");
        let head = std::str::from_utf8(&response[..end]).expect("UTF-8 headers");
        let content = &response[end + 4..];
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let chunked = head.lines().any(|line| {
            line.to_ascii_lowercase()
                .replace(' ', "")
                .starts_with("transfer-encoding:chunked")
        });
        let content = if chunked {
            decode_chunked(content)
        } else {
            content.to_vec()
        };
        let content = String::from_utf8(content).expect("UTF-8 body");
        (status, head.to_string(), content)
    }

    fn authorized(&mut self, path: &str) -> (u16, String, String) {
        self.request("GET", &format!("{path}?token={}", self.token), None, None)
    }

    /// Consume the one-time token and return the session cookie for later calls.
    fn session(&mut self) -> String {
        let (_, headers, _) = self.authorized("/");
        headers
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
            .expect("session cookie")
            .split_once(':')
            .unwrap()
            .1
            .trim()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_url(url: &str) -> (String, String) {
    let url = url.trim_start_matches('{').trim_end_matches('}');
    let url = url
        .split('"')
        .find(|part| part.starts_with("http://127.0.0.1:"))
        .unwrap_or(url);
    assert!(
        url.starts_with("http://127.0.0.1:"),
        "UI URL must bind localhost: {url}"
    );
    let authority = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    (url.to_string(), authority.to_string())
}

#[test]
fn ui_binds_localhost_and_uses_one_time_token_and_session_cookie() {
    let env = support::MusterEnv::new();
    let mut ui = Ui::start(&env);
    let (status, _, _) = ui.request("GET", "/", None, None);
    assert_eq!(status, 401);
    let (status, headers, _) = ui.authorized("/");
    assert_eq!(status, 200);
    let cookie = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .expect("session cookie")
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (status, _, _) = ui.request("GET", &format!("/?token={}", ui.token), None, None);
    assert_eq!(status, 401);
    let (status, _, _) = ui.request("GET", "/", Some(&cookie), None);
    assert_eq!(status, 200);
}

#[test]
fn ui_assets_have_no_external_origins() {
    let env = support::MusterEnv::new();
    let mut ui = Ui::start(&env);
    let (status, _, html) = ui.authorized("/");
    assert_eq!(status, 200);
    let assets = html;
    for attribute in ["src=\"", "href=\"", "@import ", "url("] {
        let mut rest = assets.as_str();
        while let Some((_, tail)) = rest.split_once(attribute) {
            let value = tail.split(['\"', '\'', ')', ' ', ';']).next().unwrap_or("");
            assert!(
                !value.starts_with("http://") && !value.starts_with("https://")
                    || value.starts_with("http://127.0.0.1"),
                "external asset URL: {value}"
            );
            rest = tail;
        }
    }
    assert!(!assets.is_empty());
}

#[test]
fn ui_status_api_matches_cli_status() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (_, cli) = env.run_json(&["--format", "json", "status"]);
    let mut ui = Ui::start(&env);
    let (status, _, body) = ui.authorized("/api/status");
    assert_eq!(status, 200);
    let api: Value = serde_json::from_str(&body).expect("status API JSON");
    assert_eq!(api["result"].clone(), cli.result().clone());
}

#[test]
fn ui_effective_api_matches_cli_effective() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (_, cli) = env.run_json(&["--format", "json", "effective"]);
    let mut ui = Ui::start(&env);
    let (status, _, body) = ui.authorized("/api/effective");
    assert_eq!(status, 200);
    let api: Value = serde_json::from_str(&body).expect("effective API JSON");
    assert_eq!(api["result"], *cli.result());
}

#[test]
fn ui_doctor_uses_only_the_simulated_machine_path() {
    let env = support::MusterEnv::new();
    env.link_system_exe("git");
    env.fake_exe("claude", "echo '2.1.0 (Claude Code)'");
    env.run_isolated(&["--yes", "init"]).assert().success();

    let mut ui = Ui::start(&env);
    let (status, _, body) = ui.authorized("/api/doctor");
    assert_eq!(status, 200);
    let api: Value = serde_json::from_str(&body).expect("doctor API JSON");
    let diagnostics = api["diagnostics"].as_array().unwrap();
    for agent in ["codex", "opencode", "antigravity"] {
        assert!(
            diagnostics
                .iter()
                .any(|d| d["code"] == "missing_binary" && d["path"] == agent),
            "{agent} is absent from the simulated machine"
        );
    }
    assert!(!diagnostics
        .iter()
        .any(|d| d["code"] == "missing_binary" && d["path"] == "claude"));
    assert_eq!(api["ok"], true);
}

/// A secret manager that hangs. Returns the file it creates once it runs, and
/// the one that lets it end (it gives up alone if the test does).
fn hanging_secret_manager(env: &support::MusterEnv) -> (PathBuf, PathBuf) {
    for tool in ["touch", "sleep"] {
        env.link_system_exe(tool);
    }
    let (started, gate) = (env.path().join("started"), env.path().join("gate"));
    env.fake_exe(
        "op",
        &format!(
            "touch '{}'\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 600 ]; do sleep 0.1; n=$((n+1)); done\necho 2.30.0",
            started.display(),
            gate.display()
        ),
    );
    (started, gate)
}

/// Send a request without waiting for its reply.
fn send(ui: &Ui, cookie: &str, method: &str, path: &str, body: &str) -> TcpStream {
    let mut stream = TcpStream::connect(&ui.address).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nCookie: {cookie}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        ui.address,
        body.len()
    )
    .unwrap();
    stream
}

fn receive(mut stream: TcpStream) -> String {
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

fn wait_for(file: &Path) {
    while !file.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The panel answers quick reads while a command runs, and a change sent
/// meanwhile still waits for that command. Nothing here is timed: the slow
/// command ends only once the quick answers have arrived.
#[test]
fn ui_quick_reads_do_not_wait_for_a_running_command() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (started, gate) = hanging_secret_manager(&env);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let manifest = env.config_dir().join("muster.toml");

    let slow = send(&ui, &cookie, "GET", "/api/secret/check", "");
    wait_for(&started);
    let set = r#"{"name":"queued","toml":"","confirm":true}"#;
    let change = send(&ui, &cookie, "POST", "/api/profile/set", set);

    for path in [
        "/",
        "/style.css",
        "/app.js",
        "/api/onboarding",
        "/api/machines",
    ] {
        let (status, _, body) = ui.request("GET", path, Some(&cookie), None);
        assert_eq!(status, 200, "{path}: {body}");
    }
    // Checked before anything waits: a bad request is refused at once.
    let (status, _, _) = ui.request("GET", "/api/status", None, None);
    assert_eq!(status, 401);
    assert!(
        !std::fs::read_to_string(&manifest)
            .unwrap()
            .contains("queued"),
        "a change never runs next to another command"
    );

    std::fs::write(&gate, "").unwrap();
    assert!(receive(slow).starts_with("HTTP/1.1 200"));
    let change = receive(change);
    assert!(change.starts_with("HTTP/1.1 200"), "{change}");
    let (_, _, body) = ui.request("GET", "/api/profiles", Some(&cookie), None);
    assert!(body.contains("queued"), "{body}");
}

/// The text of a request, for connections that send several at once.
fn request_text(ui: &Ui, headers: &str, method: &str, path: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        ui.address,
        body.len()
    )
}

/// The status codes of the replies on `stream`, up to the one that closes it.
fn codes(stream: TcpStream) -> Vec<u16> {
    let mut raw = Vec::new();
    let mut stream = stream;
    stream.read_to_end(&mut raw).unwrap();
    String::from_utf8_lossy(&raw)
        .split("HTTP/1.1 ")
        .skip(1)
        .map(|reply| reply[..3].parse().unwrap())
        .collect()
}

/// Several requests sent at once on one connection are answered in their
/// order. The ones behind a slow command wait for it without holding up any
/// other connection, whatever their reply is.
#[test]
fn ui_pipelined_requests_wait_without_holding_up_the_panel() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (started, gate) = hanging_secret_manager(&env);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let slow = send(&ui, &cookie, "GET", "/api/secret/check", "");
    wait_for(&started);

    let signed = format!("Cookie: {cookie}\r\nContent-Type: application/json\r\n");
    let set = r#"{"name":"piped","toml":"","confirm":true}"#;
    let requests = [
        request_text(&ui, &signed, "GET", "/api/status", ""),
        request_text(&ui, &signed, "GET", "/style.css", ""),
        request_text(&ui, &signed, "GET", "/nope", ""),
        request_text(&ui, "", "GET", "/api/status", ""),
        // Reading this body writes `100 Continue` first.
        request_text(
            &ui,
            &format!("{signed}Expect: 100-continue\r\n"),
            "POST",
            "/api/profile/set",
            set,
        ),
        request_text(&ui, &signed, "GET", "/api/profile?name=piped", ""),
        request_text(
            &ui,
            &format!("{signed}Connection: close\r\n"),
            "GET",
            "/api/machines",
            "",
        ),
    ];
    let mut piped = TcpStream::connect(&ui.address).unwrap();
    piped.write_all(requests.concat().as_bytes()).unwrap();

    for _ in 0..10 {
        for path in ["/style.css", "/api/machines", "/nope"] {
            let (status, _, _) = ui.request("GET", path, Some(&cookie), None);
            assert_eq!(status, if path == "/nope" { 404 } else { 200 });
        }
    }
    std::fs::write(&gate, "").unwrap();
    assert!(receive(slow).starts_with("HTTP/1.1 200"));
    assert_eq!(codes(piped), [200, 200, 404, 401, 100, 200, 200, 200]);
}

/// Changes run in the order they came, also when one is sent behind a slow
/// command on its own connection and the next on another.
#[test]
fn ui_changes_keep_their_order_across_connections() {
    // With `Expect`, the panel cannot read the body before its turn.
    for expect in ["", "Expect: 100-continue\r\n"] {
        let env = support::MusterEnv::new();
        env.run(&["--yes", "init"]).assert().success();
        env.run(&["--yes", "profile", "set", "p", "--toml", ""])
            .assert()
            .success();
        let (started, gate) = hanging_secret_manager(&env);
        let mut ui = Ui::start(&env);
        let cookie = ui.session();
        let signed = format!("Cookie: {cookie}\r\nContent-Type: application/json\r\n");

        let mut first = TcpStream::connect(&ui.address).unwrap();
        let slow = request_text(&ui, &signed, "GET", "/api/secret/check", "");
        first.write_all(slow.as_bytes()).unwrap();
        wait_for(&started);
        let set = r#"{"name":"p","toml":"","confirm":true}"#;
        let last = format!("{signed}{expect}Connection: close\r\n");
        let set = request_text(&ui, &last, "POST", "/api/profile/set", set);
        first.write_all(set.as_bytes()).unwrap();
        // Two sockets are read in no fixed order: let the first one arrive.
        std::thread::sleep(Duration::from_millis(300));
        let rm = r#"{"name":"p","confirm":true}"#;
        let second = send(&ui, &cookie, "POST", "/api/profile/rm", rm);
        std::thread::sleep(Duration::from_millis(300));

        std::fs::write(&gate, "").unwrap();
        let replies = codes(first);
        assert_eq!(replies.last(), Some(&200), "{replies:?}");
        let second = receive(second);
        assert!(second.starts_with("HTTP/1.1 200"), "{second}");
        let (_, _, profiles) = ui.request("GET", "/api/profiles", Some(&cookie), None);
        let profiles: Value = serde_json::from_str(&profiles).unwrap();
        let left = profiles["result"]["profiles"].as_array().unwrap();
        assert!(left.iter().all(|p| p["name"] != "p"), "set overtook rm");
    }
}

/// A client that sends many requests behind a slow one and stops reading: a
/// change that came before them still runs.
#[test]
fn ui_a_client_that_stops_reading_does_not_hold_up_an_earlier_change() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (started, gate) = hanging_secret_manager(&env);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let signed = format!("Cookie: {cookie}\r\n");

    let mut deaf = TcpStream::connect(&ui.address).unwrap();
    let slow = request_text(&ui, &signed, "GET", "/api/secret/check", "");
    deaf.write_all(slow.as_bytes()).unwrap();
    wait_for(&started);
    let set = r#"{"name":"earlier","toml":"","confirm":true}"#;
    let change = send(&ui, &cookie, "POST", "/api/profile/set", set);
    change
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    // Two sockets are read in no fixed order: let the change arrive.
    std::thread::sleep(Duration::from_millis(300));
    let script = request_text(&ui, &signed, "GET", "/app.js", "");
    deaf.write_all(script.repeat(200).as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(300));

    std::fs::write(&gate, "").unwrap();
    let change = receive(change);
    assert!(change.starts_with("HTTP/1.1 200"), "{change}");
}

/// Requests that wait are kept as they came: their replies are built one at a
/// time, not all in memory at once.
#[cfg(target_os = "linux")]
#[test]
fn ui_waiting_requests_do_not_hold_their_replies_in_memory() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (started, gate) = hanging_secret_manager(&env);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let signed = format!("Cookie: {cookie}\r\n");
    let peak = format!("/proc/{}/status", ui.child.id());
    let peak = || -> u64 {
        let status = std::fs::read_to_string(&peak).unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };

    let mut greedy = TcpStream::connect(&ui.address).unwrap();
    let slow = request_text(&ui, &signed, "GET", "/api/secret/check", "");
    greedy.write_all(slow.as_bytes()).unwrap();
    wait_for(&started);
    let before = peak();
    let script = request_text(&ui, &signed, "GET", "/app.js", "");
    greedy.write_all(script.repeat(3000).as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let grown = (peak() - before) / 1024;
    // Built at once, the replies would take about 400 MB.
    assert!(grown < 100, "{grown} MB more");

    // The client goes away, and the panel goes on.
    drop(greedy);
    std::fs::write(&gate, "").unwrap();
    let (status, _, _) = ui.request("GET", "/style.css", Some(&cookie), None);
    assert_eq!(status, 200);
}

/// A page that moved on gives up the reads of its earlier view loads, the ones
/// that wait and the ones that only arrive now. Never a change, nor a read whose
/// reply would have to wait for another one of its connection.
#[test]
fn ui_a_page_that_moves_on_gives_up_its_reads_only() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (started, gate) = hanging_secret_manager(&env);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let slow = send(&ui, &cookie, "GET", "/api/secret/check", "");
    wait_for(&started);

    let signed = format!("Cookie: {cookie}\r\nContent-Type: application/json\r\n");
    let first = format!("{signed}X-Muster-Load: page/1\r\n");
    let second = format!("{signed}X-Muster-Load: page/2\r\n");
    let last = |headers: &str| format!("{headers}Connection: close\r\n");
    let connect = |text: &str| {
        let mut stream = TcpStream::connect(&ui.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        stream
    };
    let set = r#"{"name":"kept","toml":"","confirm":true}"#;
    let change = connect(&request_text(
        &ui,
        &last(&first),
        "POST",
        "/api/profile/set",
        set,
    ));
    // The old read stands behind one that is not given up.
    let piped = connect(
        &(request_text(&ui, &signed, "GET", "/api/plan", "")
            + &request_text(&ui, &last(&first), "GET", "/api/status", "")),
    );
    let waiting = connect(&request_text(
        &ui,
        &last(&first),
        "GET",
        "/api/effective",
        "",
    ));
    // Queued before the page moves on: the sockets are read in no fixed order.
    std::thread::sleep(Duration::from_millis(300));

    let moved = connect(&request_text(
        &ui,
        &last(&second),
        "GET",
        "/api/machines",
        "",
    ));
    assert_eq!(codes(moved), [200]);
    assert_eq!(
        codes(waiting),
        [409],
        "answered while the command still runs"
    );
    let late = connect(&request_text(&ui, &last(&first), "GET", "/api/status", ""));
    assert_eq!(codes(late), [409]);
    let other = connect(&request_text(&ui, &last(&signed), "GET", "/style.css", ""));
    assert_eq!(codes(other), [200]);

    std::fs::write(&gate, "").unwrap();
    assert!(receive(slow).starts_with("HTTP/1.1 200"));
    assert_eq!(codes(change), [200], "a change is never given up");
    assert_eq!(
        codes(piped),
        [200, 200],
        "behind a wanted one it still runs"
    );
}

/// Ctrl-D ends the panel once the running command has answered, whatever else
/// waits: a connection with several requests, or one that never reads.
#[cfg(target_os = "linux")]
#[test]
fn ui_ctrl_d_never_waits_for_a_reply() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (started, gate) = hanging_secret_manager(&env);
    let mut ui = Ui::start_on_a_terminal(&env);
    let cookie = ui.session();
    let slow = send(&ui, &cookie, "GET", "/api/secret/check", "");
    wait_for(&started);

    let signed = format!("Cookie: {cookie}\r\n");
    let mut piped = TcpStream::connect(&ui.address).unwrap();
    let status = request_text(&ui, &signed, "GET", "/api/status", "");
    let style = request_text(&ui, &signed, "GET", "/style.css", "");
    piped.write_all((status + &style).as_bytes()).unwrap();
    // More than the system keeps for a client that does not read.
    let mut deaf = TcpStream::connect(&ui.address).unwrap();
    let script = request_text(&ui, &signed, "GET", "/app.js", "");
    deaf.write_all(script.repeat(200).as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(300));

    let mut keyboard = ui.child.stdin.take().unwrap();
    keyboard.write_all(b"\x04").unwrap();
    keyboard.flush().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(ui.child.try_wait().unwrap().is_none(), "a command runs");
    std::fs::write(&gate, "").unwrap();
    assert!(receive(slow).starts_with("HTTP/1.1 200"));
    for _ in 0..300 {
        if let Some(status) = ui.child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the panel still runs 30 s after Ctrl-D");
}

/// What each quick route answers.
fn quick_answers(ui: &mut Ui, cookie: &str) -> Vec<(String, String)> {
    [
        "agents",
        "machines",
        "members",
        "groups",
        "profiles",
        "profile?name=p",
        "mcp-servers",
        "schedule",
        "history",
        "proposals",
        "connections",
        "connection/providers",
        "skills/files?name=demo",
        "skills/file?name=demo&path=SKILL.md",
    ]
    .iter()
    .map(|route| {
        let path = format!("/api/{route}");
        let (status, _, body) = ui.request("GET", &path, Some(cookie), None);
        assert_eq!(status, 200, "{path}: {body}");
        (path, body)
    })
    .collect()
}

/// Beside a running command a quick read skips the guard. It must answer as it
/// does alone, also in a repo from before signed fleet states, which neither
/// way migrates.
#[test]
fn ui_quick_reads_answer_the_same_beside_a_running_command() {
    for legacy in [false, true] {
        let env = support::MusterEnv::new();
        env.run(&["--yes", "init"]).assert().success();
        env.run(&["--yes", "profile", "set", "p", "--toml", ""])
            .assert()
            .success();
        let skill = env.config_dir().join("skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        let state = env.config_dir().join("fleet.state.json");
        if legacy {
            std::fs::remove_file(&state).unwrap();
            std::fs::remove_file(env.path().join(".local/state/muster/trust.json")).unwrap();
        }
        let (started, gate) = hanging_secret_manager(&env);
        let mut ui = Ui::start(&env);
        let cookie = ui.session();

        let alone = quick_answers(&mut ui, &cookie);
        let slow = send(&ui, &cookie, "GET", "/api/secret/check", "");
        wait_for(&started);
        assert_eq!(quick_answers(&mut ui, &cookie), alone, "legacy: {legacy}");
        std::fs::write(&gate, "").unwrap();
        assert!(receive(slow).starts_with("HTTP/1.1 200"));
        assert_eq!(state.exists(), !legacy, "a read never migrates the repo");
    }
}

#[test]
fn ui_secret_reveal_requires_confirmation_and_is_recorded() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let sentinel = "ui-test-secret-never-leak";
    env.run(&["--yes", "secret", "add", "ui/test", "--value-stdin"])
        .write_stdin(sentinel)
        .assert()
        .success();
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, _, body) = ui.request(
        "POST",
        "/api/secret/reveal",
        Some(&cookie),
        Some(r#"{"name":"ui/test"}"#),
    );
    assert!(status == 400 || status == 403);
    assert!(!body.contains(sentinel));
    for path in ["/api/status", "/api/doctor", "/api/secrets", "/api/history"] {
        let (_, _, body) = ui.request("GET", path, Some(&cookie), None);
        assert!(!body.contains(sentinel), "secret leaked from {path}");
    }
    let (status, _, body) = ui.request(
        "POST",
        "/api/secret/reveal",
        Some(&cookie),
        Some(r#"{"name":"ui/test","confirm":true}"#),
    );
    assert_eq!(status, 200);
    assert!(body.contains(sentinel));
    let (_, _, history) = ui.request("GET", "/api/history", Some(&cookie), None);
    assert!(
        history.contains("reveal") || history.contains("secret"),
        "reveal must appear in history"
    );
}

#[test]
fn ui_secret_reveal_rejects_env_scheme() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, _, body) = ui.request(
        "POST",
        "/api/secret/reveal",
        Some(&cookie),
        Some(r#"{"name":"env://PATH","confirm":true}"#),
    );
    assert_eq!(status, 400);
    assert!(body.contains("cannot reveal"));
}

#[test]
fn web_reject_routes_remove_pending_requests_with_session_cookie() {
    let owner = support::MusterEnv::new();
    let joiner = support::MusterEnv::new();
    owner
        .run(&["--yes", "init", "--machine", "owner-laptop"])
        .assert()
        .success();
    let config = owner.config_dir();
    let config_str = config.to_str().unwrap();
    // A pending machine enrollment request, written through the shared repo.
    joiner
        .run(&[
            "--format",
            "json",
            "--config",
            config_str,
            "enroll",
            "--name",
            "web-laptop",
        ])
        .assert()
        .success();
    // A pending member invitation.
    owner
        .run(&[
            "--format", "json", "--config", config_str, "member", "add", "webbie",
        ])
        .assert()
        .success();
    assert!(config.join("enroll/web-laptop.toml").exists());

    let mut ui = Ui::start(&owner);
    let cookie = ui.session();

    // Without confirm the write is refused.
    let (status, _, _) = ui.request(
        "POST",
        "/api/member/reject",
        Some(&cookie),
        Some(r#"{"name":"webbie"}"#),
    );
    assert_eq!(status, 400);
    let (status, _, body) = ui.request(
        "POST",
        "/api/member/reject",
        Some(&cookie),
        Some(r#"{"name":"webbie","confirm":true}"#),
    );
    assert_eq!(status, 200);
    let response: Value = serde_json::from_str(&body).expect("member reject JSON");
    assert_eq!(response["result"]["rejected"], "webbie", "{response}");
    assert_eq!(response["result"]["kind"], "member", "{response}");
    assert!(
        response["cli"].as_str().unwrap().contains("member reject"),
        "{response}"
    );

    let (status, _, body) = ui.request(
        "POST",
        "/api/reject",
        Some(&cookie),
        Some(r#"{"name":"web-laptop","confirm":true}"#),
    );
    assert_eq!(status, 200);
    let response: Value = serde_json::from_str(&body).expect("machine reject JSON");
    assert_eq!(response["result"]["rejected"], "web-laptop", "{response}");
    assert_eq!(response["result"]["kind"], "machine", "{response}");
    assert!(
        response["cli"].as_str().unwrap().contains("muster reject"),
        "{response}"
    );
    assert!(!config.join("enroll/web-laptop.toml").exists());

    let (_, members) = owner.run_json(&["--format", "json", "member", "list"]);
    assert!(
        !members.raw.to_string().contains("webbie"),
        "{}",
        members.raw
    );
}

#[test]
fn ui_machines_api_lists_pending_enrollment_requests_for_the_panel() {
    let owner = support::MusterEnv::new();
    let joiner = support::MusterEnv::new();
    owner
        .run(&["--yes", "init", "--machine", "owner-laptop"])
        .assert()
        .success();
    let config = owner.config_dir();
    let config_str = config.to_str().unwrap();
    joiner
        .run(&[
            "--format",
            "json",
            "--config",
            config_str,
            "enroll",
            "--name",
            "ui-pending-laptop",
        ])
        .assert()
        .success();

    let mut ui = Ui::start(&owner);
    let cookie = ui.session();
    let (status, _, body) = ui.request("GET", "/api/machines", Some(&cookie), None);
    assert_eq!(status, 200);
    let api: Value = serde_json::from_str(&body).expect("machines API JSON");
    let pending = api["result"]["pending"]
        .as_array()
        .expect("the machines route must serve a pending array");
    let entry = pending
        .iter()
        .find(|p| p["name"] == "ui-pending-laptop")
        .expect("the pending machine request must be served to the UI");
    assert_eq!(entry["approvals_received"], 0, "{entry}");
    assert_eq!(entry["approvals_required"], 1, "{entry}");
    assert!(entry["platform"].as_str().is_some(), "{entry}");
    assert!(entry["version"].as_str().is_some(), "{entry}");
}

#[test]
fn ui_action_responses_include_equivalent_cli_command() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let (_, headers, _) = ui.authorized("/");
    let cookie = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (status, _, body) = ui.request("POST", "/api/sync", Some(&cookie), Some("{}"));
    assert_eq!(status, 200);
    let response: Value = serde_json::from_str(&body).expect("action JSON");
    assert!(
        response["cli"]
            .as_str()
            .is_some_and(|cli| cli.contains("muster")),
        "action response must include CLI equivalent: {response}"
    );
}

#[test]
fn ui_dashboard_smoke_and_color_scheme_support() {
    let env = support::MusterEnv::new();
    let mut ui = Ui::start(&env);
    let (status, headers, html) = ui.authorized("/");
    assert_eq!(status, 200);
    let cookie = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(
        html.to_ascii_lowercase().contains("panel")
            || html.to_ascii_lowercase().contains("dashboard")
    );
    let (status, _, css) = ui.request("GET", "/style.css", Some(&cookie), None);
    assert_eq!(status, 200);
    assert!(
        css.contains("prefers-color-scheme"),
        "CSS must support light/dark system theme"
    );
}

#[test]
fn web_secret_add_and_rotate_encrypt_values_and_do_not_leak() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let payload =
        serde_json::json!({"path":"web/token", "value":"web-sentinel-initial", "confirm":true})
            .to_string();
    assert_eq!(
        ui.request("POST", "/api/secret/add", None, Some(&payload))
            .0,
        401
    );
    let (_, headers, _) = ui.authorized("/");
    let cookie = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    for (action, value) in [
        ("add", "web-sentinel-initial"),
        ("rotate", "web-sentinel-rotated"),
    ] {
        let path = format!("/api/secret/{action}");
        let unconfirmed = serde_json::json!({"path":"web/token", "value":value}).to_string();
        let (status, _, response) = ui.request("POST", &path, Some(&cookie), Some(&unconfirmed));
        assert_eq!(status, 400);
        assert!(!response.contains(value));
        let payload =
            serde_json::json!({"path":"web/token", "value":value, "confirm":true}).to_string();
        let (status, _, response) = ui.request("POST", &path, Some(&cookie), Some(&payload));
        assert_eq!(status, 200);
        assert!(!response.contains(value));
        let response: Value = serde_json::from_str(&response).unwrap();
        assert!(response["cli"].as_str().unwrap().contains("--value-stdin"));
        let (output, revealed) = env.run_json(&[
            "--format",
            "json",
            "--yes",
            "secret",
            "get",
            "native://web/token",
            "--reveal",
        ]);
        assert!(output.status.success());
        assert!(revealed
            .result()
            .as_str()
            .is_some_and(|actual| actual == value));
        let encrypted = std::fs::read(env.config_dir().join("vault/web.age")).unwrap();
        assert!(!String::from_utf8_lossy(&encrypted).contains(value));
        let (_, _, history) = ui.request("GET", "/api/history", Some(&cookie), None);
        assert!(!history.contains(value));
        assert!(history.contains(&format!("secret.{action}")));
        let audit =
            std::fs::read_to_string(env.path().join(".local/state/muster/history.jsonl")).unwrap();
        assert!(!audit.contains(value));
    }
}

#[test]
fn web_secret_writes_reject_stdin_and_oversize_bodies() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let (_, headers, html) = ui.authorized("/");
    assert!(html.contains("type=\"password\" autocomplete=\"new-password\""));
    let cookie = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = serde_json::json!({"name":"token", "group":"web", "value":"test-input", "value-stdin":true, "confirm":true}).to_string();
    assert_eq!(
        ui.request("POST", "/api/secret/add", Some(&cookie), Some(&body))
            .0,
        400
    );
    let body =
        serde_json::json!({"name":"token", "group":"web", "value":"test-input", "confirm":true})
            .to_string();
    assert_eq!(
        ui.request("POST", "/api/secret/add", Some(&cookie), Some(&body))
            .0,
        200
    );
    let body = serde_json::json!({"path":"web/token", "value":"x".repeat(65536), "confirm":true})
        .to_string();
    assert_eq!(
        ui.request("POST", "/api/secret/rotate", Some(&cookie), Some(&body))
            .0,
        413
    );
    assert_eq!(
        ui.request("GET", "/api/secret/add", Some(&cookie), None).0,
        405
    );
}

// Shared helpers for the edit-route tests below.
fn ui_session_cookie(ui: &mut Ui) -> String {
    let (_, headers, _) = ui.authorized("/");
    headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

fn ui_post(ui: &mut Ui, cookie: &str, path: &str, body: &Value) -> (u16, Value) {
    let (status, _, content) = ui.request("POST", path, Some(cookie), Some(&body.to_string()));
    let json: Value = serde_json::from_str(&content).unwrap_or(Value::Null);
    (status, json)
}

#[test]
fn web_profile_edit_previews_diff_then_saves_and_removes() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let manifest = || std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
    let profile_toml = "[agents.models]\nclaude = \"sonnet\"\n\n[mcp.docs]\nurl = \"https://docs.example/mcp\"\n[mcp.docs.headers]\nAuthorization = \"native://app/docs-token\"\n";

    // Unknown profile: the show route answers 400 until it exists.
    assert_eq!(
        ui.request(
            "GET",
            "/api/profile?name=dev&toml=true",
            Some(&cookie),
            None
        )
        .0,
        400
    );

    // Preview: dry run returns a diff and writes nothing.
    let before = manifest();
    let (status, preview) = ui_post(
        &mut ui,
        &cookie,
        "/api/profile/set",
        &serde_json::json!({"name": "dev", "toml": profile_toml, "dry_run": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(preview["ok"], true, "{preview}");
    assert!(preview["result"]["diff"]
        .as_str()
        .unwrap()
        .contains("+[agents.models]"));
    assert!(preview["cli"]
        .as_str()
        .unwrap()
        .contains("muster profile set dev"));
    assert!(preview["cli"].as_str().unwrap().contains("--dry-run"));
    assert_eq!(manifest(), before, "preview must not write");

    // Saving needs confirm: true, like the CLI needs --yes.
    let (status, refused) = ui_post(
        &mut ui,
        &cookie,
        "/api/profile/set",
        &serde_json::json!({"name": "dev", "toml": profile_toml}),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(manifest(), before, "unconfirmed save must not write");

    // Save: applies after confirmation.
    let (status, saved) = ui_post(
        &mut ui,
        &cookie,
        "/api/profile/set",
        &serde_json::json!({"name": "dev", "toml": profile_toml, "confirm": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(saved["ok"], true, "{saved}");
    let after = manifest();
    assert!(after.contains("[profiles.dev"), "{after}");
    // Secret references are stored as references, verbatim.
    assert!(after.contains("native://app/docs-token"), "{after}");

    // The edit form loads the profile back as TOML.
    let (status, _, shown) = ui.request(
        "GET",
        "/api/profile?name=dev&toml=true",
        Some(&cookie),
        None,
    );
    assert_eq!(status, 200);
    let shown: Value = serde_json::from_str(&shown).unwrap();
    assert!(shown["result"]["toml"].as_str().unwrap().contains("sonnet"));
    let (_, _, list) = ui.request("GET", "/api/profiles", Some(&cookie), None);
    assert!(list.contains("dev"));

    // Missing parameters are usage errors (exit 2 → 400).
    let (status, _) = ui_post(
        &mut ui,
        &cookie,
        "/api/profile/set",
        &serde_json::json!({"toml": "x = 1\n"}),
    );
    assert_eq!(status, 400);

    // Removal needs the confirmation flag, like the CLI needs --yes.
    let (status, _) = ui_post(
        &mut ui,
        &cookie,
        "/api/profile/rm",
        &serde_json::json!({"name": "dev"}),
    );
    assert_eq!(status, 400);
    let (status, removed) = ui_post(
        &mut ui,
        &cookie,
        "/api/profile/rm",
        &serde_json::json!({"name": "dev", "confirm": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(removed["result"]["removed"], "dev");
    assert!(!manifest().contains("[profiles.dev"));
}

#[test]
fn web_mcp_server_routes_add_list_and_rm() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let manifest = || std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();

    let (status, _, empty) = ui.request("GET", "/api/mcp-servers", Some(&cookie), None);
    assert_eq!(status, 200);
    let empty: Value = serde_json::from_str(&empty).unwrap();
    assert_eq!(empty["result"]["servers"].as_array().unwrap().len(), 0);

    // Preview first: a dry run with a diff and no write.
    let before = manifest();
    let (status, preview) = ui_post(
        &mut ui,
        &cookie,
        "/api/mcp-server/add",
        &serde_json::json!({"name": "context", "command": "npx", "args": ["-y", "@modelcontextprotocol/server-context"], "env": ["API_KEY=native://app/api-key"], "dry_run": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(preview["ok"], true, "{preview}");
    assert!(preview["result"]["diff"]
        .as_str()
        .unwrap()
        .contains("+command = \"npx\""));
    assert_eq!(manifest(), before, "preview must not write");

    // Saving needs confirm: true, like the CLI needs --yes.
    let (status, refused) = ui_post(
        &mut ui,
        &cookie,
        "/api/mcp-server/add",
        &serde_json::json!({"name": "context", "command": "npx", "args": ["-y", "@modelcontextprotocol/server-context"], "env": ["API_KEY=native://app/api-key"]}),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(manifest(), before, "unconfirmed save must not write");

    let (status, saved) = ui_post(
        &mut ui,
        &cookie,
        "/api/mcp-server/add",
        &serde_json::json!({"name": "context", "command": "npx", "args": ["-y", "@modelcontextprotocol/server-context"], "env": ["API_KEY=native://app/api-key"], "confirm": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(saved["ok"], true, "{saved}");
    assert!(saved["cli"]
        .as_str()
        .unwrap()
        .contains("muster mcp-server add context"));
    let after = manifest();
    assert!(after.contains("[mcp.context]"), "{after}");
    assert!(
        after.contains("API_KEY = \"native://app/api-key\""),
        "{after}"
    );

    let (status, _, listed) = ui.request("GET", "/api/mcp-servers", Some(&cookie), None);
    assert_eq!(status, 200);
    assert!(listed.contains("context"));
    assert!(listed.contains("stdio"));

    // Wrong method and invalid server definitions fail cleanly.
    assert_eq!(
        ui.request("GET", "/api/mcp-server/add", Some(&cookie), None)
            .0,
        405
    );
    let (status, _) = ui_post(
        &mut ui,
        &cookie,
        "/api/mcp-server/add",
        &serde_json::json!({"name": "broken", "confirm": true}),
    );
    assert_eq!(status, 422, "neither command nor url is a config error");

    // Removal mirrors the CLI: confirm required, then gone.
    let (status, _) = ui_post(
        &mut ui,
        &cookie,
        "/api/mcp-server/rm",
        &serde_json::json!({"name": "context"}),
    );
    assert_eq!(status, 400);
    let (status, removed) = ui_post(
        &mut ui,
        &cookie,
        "/api/mcp-server/rm",
        &serde_json::json!({"name": "context", "confirm": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(removed["result"]["removed"], "context");
    assert!(!manifest().contains("[mcp.context]"));
}

#[test]
fn web_schedule_routes_report_enable_and_disable() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);

    let (status, _, status_body) = ui.request("GET", "/api/schedule", Some(&cookie), None);
    assert_eq!(status, 200);
    let status_json: Value = serde_json::from_str(&status_body).unwrap();
    assert_eq!(status_json["result"]["enabled"], false);

    // The manual backend is deterministic in tests (no systemd or launchd).
    // Applying needs confirm, like the CLI needs --yes.
    let (status, refused) = ui_post(
        &mut ui,
        &cookie,
        "/api/schedule/enable",
        &serde_json::json!({"interval": 30, "backend": "manual"}),
    );
    assert_eq!(status, 400, "{refused}");
    let (status, enabled) = ui_post(
        &mut ui,
        &cookie,
        "/api/schedule/enable",
        &serde_json::json!({"interval": 30, "backend": "manual", "confirm": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert_eq!(enabled["result"]["backend"], "manual");
    assert!(enabled["cli"]
        .as_str()
        .unwrap()
        .contains("muster schedule enable"));

    let (status, disabled) = ui_post(
        &mut ui,
        &cookie,
        "/api/schedule/disable",
        &serde_json::json!({"confirm": true}),
    );
    assert_eq!(status, 200);
    assert_eq!(disabled["ok"], true, "{disabled}");
    let (_, _, status_body) = ui.request("GET", "/api/schedule", Some(&cookie), None);
    let status_json: Value = serde_json::from_str(&status_body).unwrap();
    assert_eq!(status_json["result"]["enabled"], false);

    // Self-update is opted into from this machine's terminal only (ADR 0006).
    for key in ["self-update", "self_update"] {
        let mut body = serde_json::json!({"backend": "manual", "confirm": true});
        body[key] = Value::Bool(true);
        let (status, refused) = ui_post(&mut ui, &cookie, "/api/schedule/enable", &body);
        assert_eq!(status, 400, "{key}: {refused}");
        assert!(
            refused.to_string().contains("unknown parameter"),
            "{refused}"
        );
    }
}

#[test]
fn web_profile_set_rejects_from_file_in_both_spellings() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let manifest = || std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
    let before = manifest();

    // A local file an attacker would like the panel to read for them.
    let outside = env.path().join("outside.toml");
    std::fs::write(&outside, "[agents]\nenabled = [\"claude\"]\n").unwrap();

    // The route takes inline `toml` text only: both `from-file` and the
    // normalized `from_file` spelling are unknown parameters (400), whatever
    // the body's `confirm` says, and the file is never read.
    for key in ["from-file", "from_file"] {
        let body = serde_json::json!({
            "name": "dev",
            key: outside.to_str().unwrap(),
            "confirm": true,
        });
        let (status, reply) = ui_post(&mut ui, &cookie, "/api/profile/set", &body);
        assert_eq!(status, 400, "{key}: {reply}");
        assert!(
            !reply.to_string().contains("claude"),
            "{key} leaked file content: {reply}"
        );
        assert_eq!(manifest(), before, "{key} must not write");
    }

    // The same file through the CLI keeps working.
    let (out, set) = env.run_json(&[
        "--format",
        "json",
        "--yes",
        "profile",
        "set",
        "dev",
        "--from-file",
        outside.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", set.raw);
    assert!(manifest().contains("[profiles.dev"), "{}", manifest());
}

#[test]
fn web_mcp_server_edit_of_unchanged_values_round_trips_to_an_empty_diff() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let manifest = || std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();

    // Values that comma-splitting used to corrupt.
    let body = serde_json::json!({
        "name": "context",
        "command": "npx",
        "args": ["-y", "--cache=/tmp/a,b", "@modelcontextprotocol/server-context"],
        "env": ["MSG=hello, world", "API_KEY=native://app/api-key"],
        "confirm": true,
    });
    let (status, saved) = ui_post(&mut ui, &cookie, "/api/mcp-server/add", &body);
    assert_eq!(status, 200, "{saved}");
    let stored = manifest();

    // The edit form loads the server back (what the panel puts in the form).
    let (status, _, listed) = ui.request("GET", "/api/mcp-servers", Some(&cookie), None);
    assert_eq!(status, 200);
    let listed: Value = serde_json::from_str(&listed).unwrap();
    let server = &listed["result"]["servers"][0];
    assert_eq!(server["name"], "context");
    assert_eq!(server["server"]["env"]["MSG"], "hello, world");
    assert_eq!(server["server"]["args"][1], "--cache=/tmp/a,b");

    // Re-adding exactly the shown values (the edit→save flow) must be a
    // no-op: an empty diff and a byte-identical manifest.
    let again = serde_json::json!({
        "name": server["name"],
        "command": server["server"]["command"],
        "args": server["server"]["args"],
        "env": server["server"]["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap()))
            .collect::<Vec<_>>(),
        "dry_run": true,
    });
    let (status, preview) = ui_post(&mut ui, &cookie, "/api/mcp-server/add", &again);
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["result"]["diff"], "", "unchanged edit → empty diff");
    let mut apply = again;
    apply["dry_run"] = Value::Bool(false);
    apply["confirm"] = Value::Bool(true);
    let (status, applied) = ui_post(&mut ui, &cookie, "/api/mcp-server/add", &apply);
    assert_eq!(status, 200, "{applied}");
    assert_eq!(
        manifest(),
        stored,
        "saving an unchanged server must not touch the manifest"
    );
}

#[test]
fn ui_frontend_assets_render_deep_flatten_and_navigation_guard() {
    let env = support::MusterEnv::new();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let (status, _, js) = ui.request("GET", "/app.js", Some(&cookie), None);
    assert_eq!(status, 200);
    assert!(
        js.contains(".flat(Infinity)"),
        "render() must deeply flatten blocks with flat(Infinity) so nested arrays do not stringify as [object ...]"
    );
    assert!(
        js.contains("flatMap"),
        "profiles() must build planBlocks flat"
    );
    assert!(
        js.contains("navToken"),
        "app.js must track navigation token to guard against tab-switch races"
    );
    assert!(
        js.contains("token !== navToken"),
        "show() and view renderers must guard with token !== navToken before rendering"
    );
}

#[test]
fn web_provider_routes_add_select_list_remove_but_do_not_launch_login() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let (status, added) = ui_post(
        &mut ui,
        &cookie,
        "/api/provider/add",
        &serde_json::json!({"id":"gateway","kind":"anthropic","base-url":"https://example.invalid","default-model":"example","key":"env://EXAMPLE_KEY","confirm":true}),
    );
    assert_eq!(status, 200);
    assert_eq!(added["ok"], true);
    let (status, selected) = ui_post(
        &mut ui,
        &cookie,
        "/api/provider/use",
        &serde_json::json!({"id":"gateway","agent":"claude","confirm":true}),
    );
    assert_eq!(status, 200);
    assert_eq!(selected["result"]["agent"], "claude");
    let (status, _, listed) = ui.request("GET", "/api/providers", Some(&cookie), None);
    assert_eq!(status, 200);
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["result"]["providers"][0]["key"], "env://EXAMPLE_KEY");
    assert_eq!(
        listed["result"]["providers"][0]["selected_agents"],
        serde_json::json!(["claude"])
    );
    let (status, _) = ui_post(
        &mut ui,
        &cookie,
        "/api/provider/login",
        &serde_json::json!({"id":"claude","confirm":true}),
    );
    assert_eq!(status, 404);
    let (status, removed) = ui_post(
        &mut ui,
        &cookie,
        "/api/provider/rm",
        &serde_json::json!({"id":"gateway","confirm":true}),
    );
    assert_eq!(status, 200);
    assert_eq!(removed["result"]["removed"], "gateway");
    let (_, _, listed) = ui.request("GET", "/api/providers", Some(&cookie), None);
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["result"]["providers"], serde_json::json!([]));
}

#[test]
fn secret_approval_requires_a_human_and_leases_expire_and_revoke() {
    use serde_json::json;
    let env = support::MusterEnv::new();
    env.run(&["init", "--yes"]).assert().success();
    let value = "lease-test-private-value";
    env.run(&["secret", "add", "app/key", "--value-stdin"])
        .write_stdin(value)
        .assert()
        .success();
    let manifest = env.config_dir().join("muster.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[secrets.'native://app/key']\nallow = ['claude']\napproval = 'each'\napproval_ttl = '15m'\n");
    std::fs::write(&manifest, &text).unwrap();
    env.run(&["trust", "resign", "--yes"]).assert().success();
    let state = env.path().join(".local/state/muster");
    let store_path = state.join("secret-leases.json");
    let reveal = [
        "secret",
        "get",
        "native://app/key",
        "--agent",
        "claude",
        "--reveal",
        "--yes",
        "--format",
        "json",
    ];
    for _ in 0..2 {
        let (out, envelope) = env.run_json(&reveal);
        assert_eq!(out.status.code(), Some(5));
        assert!(!String::from_utf8_lossy(&out.stdout).contains(value));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(value));
        assert!(envelope
            .diagnostics()
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "secret_approval_required"
                && d["suggestion"]
                    .as_str()
                    .unwrap()
                    .starts_with("muster secret approve ")));
    }
    let (_, requests) = env.run_json(&["secret", "requests", "--format", "json"]);
    assert_eq!(requests.result().as_array().unwrap().len(), 1);
    let first = requests.result()[0]["id"].as_str().unwrap();
    env.run(&["secret", "approve", first, "--yes"])
        .assert()
        .code(5);
    let denied = env
        .run(&[
            "secret",
            "get",
            "native://app/key",
            "--agent",
            "codex",
            "--reveal",
            "--yes",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&denied.stdout).contains("secret_not_allowed_for_agent"));
    assert!(!String::from_utf8_lossy(&denied.stdout).contains(value));

    let mut ui = Ui::start(&env);
    let payload = json!({"id": first, "confirm": true}).to_string();
    assert_eq!(
        ui.request("POST", "/api/secret/approve", None, Some(&payload))
            .0,
        401
    );
    let cookie = ui.session();
    let unconfirmed = json!({"id": first}).to_string();
    assert_ne!(
        ui.request(
            "POST",
            "/api/secret/approve",
            Some(&cookie),
            Some(&unconfirmed)
        )
        .0,
        200
    );
    let too_long = json!({"id": first, "ttl":"25h", "confirm":true}).to_string();
    assert_ne!(
        ui.request(
            "POST",
            "/api/secret/approve",
            Some(&cookie),
            Some(&too_long)
        )
        .0,
        200
    );
    for cycle in 0..3 {
        let (_, _, body) = ui.request("GET", "/api/secret/requests", Some(&cookie), None);
        let pending: Value = serde_json::from_str(&body).unwrap();
        let id = pending["result"][0]["id"].as_str().unwrap();
        let payload = json!({"id":id, "confirm":true}).to_string();
        let (status, _, body) =
            ui.request("POST", "/api/secret/approve", Some(&cookie), Some(&payload));
        assert_eq!(status, 200, "{body}");
        assert!(!body.contains(value));
        let approved: Value = serde_json::from_str(&body).unwrap();
        let lease_id = approved["result"]["id"].as_str().unwrap();
        let (out, envelope) = env.run_json(&reveal);
        assert!(out.status.success(), "{}", envelope.raw);
        assert_eq!(envelope.result(), value);
        let stored = std::fs::read_to_string(&store_path).unwrap();
        assert!(!stored.contains(value));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&store_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        if cycle == 0 {
            std::fs::write(&manifest, text.replace("allow = ['claude']", "allow = []")).unwrap();
            env.run(&["trust", "resign", "--yes"]).assert().success();
            let (out, envelope) = env.run_json(&reveal);
            assert_eq!(out.status.code(), Some(5));
            assert!(envelope
                .diagnostics()
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "secret_not_allowed_for_agent"));
            std::fs::write(&manifest, &text).unwrap();
            env.run(&["trust", "resign", "--yes"]).assert().success();
            let mut data: Value = serde_json::from_str(&stored).unwrap();
            data["leases"][0]["expires_at"] = json!(1);
            std::fs::write(&store_path, data.to_string()).unwrap();
        } else if cycle == 1 {
            env.run(&["secret", "revoke", lease_id, "--yes"])
                .assert()
                .success();
        } else {
            let payload = json!({"all":true, "confirm":true}).to_string();
            let (status, _, body) =
                ui.request("POST", "/api/secret/revoke", Some(&cookie), Some(&payload));
            assert_eq!(status, 200, "{body}");
        }
        let (out, envelope) = env.run_json(&reveal);
        assert_eq!(out.status.code(), Some(5), "{}", envelope.raw);
    }
    let (_, pending) = env.run_json(&["secret", "requests", "--format", "json"]);
    let id = pending.result()[0]["id"].as_str().unwrap();
    let payload = json!({"id": id, "confirm": true}).to_string();
    assert_eq!(
        ui.request("POST", "/api/secret/deny", Some(&cookie), Some(&payload))
            .0,
        200
    );
    let (_, requests) = env.run_json(&["secret", "requests", "--format", "json"]);
    assert_eq!(requests.result(), &json!([]));
    // `--yes` alone never satisfies a per-use approval policy: an unnamed
    // caller is refused instead of bypassing the lease.
    let bare = env
        .run(&["secret", "get", "native://app/key", "--reveal", "--yes"])
        .output()
        .unwrap();
    assert_eq!(bare.status.code(), Some(5));
    assert!(!String::from_utf8_lossy(&bare.stdout).contains(value));
    let events = muster::audit::events(&state).unwrap();
    for action in [
        "secret.request",
        "secret.approve",
        "secret.reveal",
        "secret.revoke",
        "secret.deny",
    ] {
        let matching: Vec<_> = events.iter().filter(|e| e["action"] == action).collect();
        assert!(!matching.is_empty(), "missing {action}");
        assert!(matching.iter().all(|e| e["actor"].is_string()));
    }
    assert!(events
        .iter()
        .any(|e| e["action"] == "secret.request" && e["actor"] == "claude"));
    assert!(events
        .iter()
        .any(|e| e["action"] == "secret.reveal" && e["actor"] == "claude"));
    assert!(!serde_json::to_string(&events).unwrap().contains(value));
}

#[test]
fn ui_why_api_matches_cli() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    std::fs::write(env.config_dir().join("AGENTS.md"), "Searchable rule\n").unwrap();
    let (_, cli) = env.run_json(&["--format", "json", "why", "Searchable"]);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, _, body) = ui.request("GET", "/api/why?text=Searchable", Some(&cookie), None);
    assert_eq!(status, 200);
    let api: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(api["result"], *cli.result());
}

#[test]
fn web_toggle_routes_match_cli() {
    let env = support::MusterEnv::new();
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(env.config_dir().join("muster.toml"), "version = 1\n").unwrap();
    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let manifest = || std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();

    // Unconfirmed calls are refused like the CLI without --yes, and write nothing.
    let before = manifest();
    for path in ["/api/disable", "/api/enable"] {
        let (status, body) = ui_post(
            &mut ui,
            &cookie,
            path,
            &serde_json::json!({"item":"skill:pdf"}),
        );
        assert_eq!(status, 400, "{path}: {body}");
        assert_eq!(
            manifest(),
            before,
            "{path}: unconfirmed toggle must not write"
        );
    }
    // `project` is not accepted: the panel may not toggle arbitrary paths.
    let (status, body) = ui_post(
        &mut ui,
        &cookie,
        "/api/disable",
        &serde_json::json!({"item":"skill:pdf", "project":"/tmp", "confirm":true}),
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body["diagnostics"]
            .to_string()
            .contains("unknown parameter"),
        "{body}"
    );
    assert_eq!(manifest(), before, "project must stay hidden");

    let (status, body) = ui_post(
        &mut ui,
        &cookie,
        "/api/disable",
        &serde_json::json!({"item":"skill:pdf", "confirm":true}),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["action"], "disable");
    let (status, body) = ui_post(
        &mut ui,
        &cookie,
        "/api/enable",
        &serde_json::json!({"item":"skill:pdf", "confirm":true}),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["action"], "enable");
}

#[test]
fn usage_api_matches_cli() {
    let env = support::MusterEnv::new();
    let dir = env.path().join(".claude/projects/example");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("session.jsonl"), "{\"type\":\"assistant\",\"timestamp\":\"2099-01-01T00:00:00Z\",\"sessionId\":\"session\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"Skill\",\"input\":{\"skill\":\"review\"}}]}}\n").unwrap();
    let (_, cli) = env.run_json(&["--format", "json", "usage"]);
    assert_eq!(cli.result()["items"][0]["name"], "review");
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, _, body) = ui.request("GET", "/api/usage", Some(&cookie), None);
    assert_eq!(status, 200);
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["result"], *cli.result());
}

#[test]
fn usage_api_rejects_project_and_max_file_bytes() {
    let env = support::MusterEnv::new();
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    for query in ["project=/tmp", "max-file-bytes=1"] {
        let (status, _, body) =
            ui.request("GET", &format!("/api/usage?{query}"), Some(&cookie), None);
        assert_eq!(status, 400, "{query}: {body}");
        assert!(body.contains("unknown parameter"), "{query}: {body}");
    }
}

#[test]
fn ui_sessions_persist_across_restarts_on_the_same_port() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, _, body) = ui.request("GET", "/api/status", Some(&cookie), None);
    assert_eq!(status, 200);
    assert!(body.contains("\"ok\":true"));

    let port: u16 = ui.address.split(':').nth(1).unwrap().parse().unwrap();
    let _ = ui.child.kill();
    let _ = ui.child.wait();

    let mut command = Command::new(assert_cmd::cargo::cargo_bin("muster"));
    command
        .args(["ui", "--no-open", "--port", &port.to_string()])
        .env("HOME", env.home.path())
        .env("XDG_CONFIG_HOME", env.home.path().join(".config"))
        .env("XDG_STATE_HOME", env.home.path().join(".local/state"))
        .env("XDG_DATA_HOME", env.home.path().join(".local/share"))
        .env("XDG_CACHE_HOME", env.home.path().join(".cache"))
        .env("PATH", &env.bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, _) in std::env::vars() {
        if key.starts_with("MUSTER_") {
            command.env_remove(key);
        }
    }
    let mut child = command.spawn().expect("restart muster ui");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read startup line");

    let mut restarted = Ui {
        child,
        token: String::new(),
        address: format!("127.0.0.1:{port}"),
    };
    let (status, _, body) = restarted.request("GET", "/api/status", Some(&cookie), None);
    assert_eq!(status, 200);
    assert!(body.contains("\"ok\":true"));
}

#[test]
fn ui_second_invocation_hands_off_fresh_login_to_running_server() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&env);
    let port: u16 = ui.address.split(':').nth(1).unwrap().parse().unwrap();

    let mut second = Command::new(assert_cmd::cargo::cargo_bin("muster"));
    second
        .args(["ui", "--no-open", "--port", &port.to_string()])
        .env("HOME", env.home.path())
        .env("XDG_CONFIG_HOME", env.home.path().join(".config"))
        .env("XDG_STATE_HOME", env.home.path().join(".local/state"))
        .env("XDG_DATA_HOME", env.home.path().join(".local/share"))
        .env("XDG_CACHE_HOME", env.home.path().join(".cache"))
        .env("PATH", &env.bin);
    for (key, _) in std::env::vars() {
        if key.starts_with("MUSTER_") {
            second.env_remove(key);
        }
    }
    let output = second.output().expect("second invocation");
    assert!(
        output.status.success(),
        "exit={:?}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let handed_token = stdout
        .split("token=")
        .nth(1)
        .expect("URL token")
        .trim()
        .to_string();

    let (status, headers, _) = ui.request("GET", &format!("/?token={handed_token}"), None, None);
    assert_eq!(status, 200);
    let cookie = headers
        .lines()
        .find(|h| h.to_ascii_lowercase().starts_with("set-cookie:"))
        .expect("Set-Cookie header on handed-off login")
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let (status, _, body) = ui.request("GET", "/api/status", Some(&cookie), None);
    assert_eq!(status, 200);
    assert!(body.contains("\"ok\":true"));

    let (status, _, _) = ui.request("GET", &format!("/?token={handed_token}"), None, None);
    assert_eq!(status, 401);
}

#[test]
fn web_skill_file_edit_and_pin_enforce_confirmation_and_confinement() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    env.run(&[
        "--yes",
        "skill",
        "add",
        "demo",
        "--description",
        "A demo skill",
    ])
    .assert()
    .success();

    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);

    // List files
    let (status, _, body) = ui.request("GET", "/api/skills/files?name=demo", Some(&cookie), None);
    assert_eq!(status, 200);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["result"]["name"], "demo");
    assert_eq!(json["result"]["files"][0]["path"], "SKILL.md");

    // Read SKILL.md
    let (status, _, body) = ui.request(
        "GET",
        "/api/skills/file?name=demo&path=SKILL.md",
        Some(&cookie),
        None,
    );
    assert_eq!(status, 200);
    let json: Value = serde_json::from_str(&body).unwrap();
    assert!(json["result"]["content"]
        .as_str()
        .unwrap()
        .contains("name: demo"));

    // Traversal is blocked with 400, whether or not the target exists
    for path in ["../../muster.toml", "../../nonexistent-file"] {
        let (status, _, body) = ui.request(
            "GET",
            &format!("/api/skills/file?name=demo&path={path}"),
            Some(&cookie),
            None,
        );
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains("path escapes the skill directory"), "{body}");
    }

    // Write without confirm is refused with 400
    let (status, refused) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/file",
        &serde_json::json!({
            "name": "demo",
            "path": "SKILL.md",
            "content": "---\nname: demo\ndescription: Modified\n---\nbody\n",
        }),
    );
    assert_eq!(status, 400);
    assert_eq!(refused["ok"], false);

    // Write with confirm: true succeeds
    let (status, written) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/file",
        &serde_json::json!({
            "name": "demo",
            "path": "SKILL.md",
            "content": "---\nname: demo\ndescription: Modified\n---\nbody\n",
            "confirm": true,
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(written["ok"], true);

    // Editing an own skill re-pins it, so it is not flagged modified
    let (status, _, body) = ui.request("GET", "/api/skills", Some(&cookie), None);
    assert_eq!(status, 200);
    let json: Value = serde_json::from_str(&body).unwrap();
    let skill = json["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "demo")
        .unwrap();
    assert_eq!(skill["modified"], false);

    // Pinning re-hashes and clears modified state
    let (status, pinned) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/pin",
        &serde_json::json!({ "name": "demo", "confirm": true }),
    );
    assert_eq!(status, 200);
    assert_eq!(pinned["ok"], true);

    let (status, _, body) = ui.request("GET", "/api/skills", Some(&cookie), None);
    assert_eq!(status, 200);
    let json: Value = serde_json::from_str(&body).unwrap();
    let skill = json["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "demo")
        .unwrap();
    assert_eq!(skill["modified"], false);
}

#[cfg(unix)]
#[test]
fn web_skill_files_reject_symlink_escapes_with_400() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    env.run(&["--yes", "skill", "add", "my-skill", "--description", "d"])
        .assert()
        .success();
    let skills = env.config_dir().join("skills");
    std::os::unix::fs::symlink("/", skills.join("esc")).unwrap();
    std::os::unix::fs::symlink("/nonexistent", skills.join("my-skill/dangling")).unwrap();

    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);

    // A skill directory symlinked to `/` is refused on read and write.
    let (status, _, body) = ui.request(
        "GET",
        "/api/skills/file?name=esc&path=etc/passwd",
        Some(&cookie),
        None,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("path escapes the skill directory"), "{body}");
    let (status, refused) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/file",
        &serde_json::json!({"name": "esc", "path": "tmp-muster-probe", "content": "x", "confirm": true}),
    );
    assert_eq!(status, 400, "{refused}");
    assert!(!std::path::Path::new("/tmp-muster-probe").exists());

    // A dangling symlink inside a skill is never written through.
    let (status, refused) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/file",
        &serde_json::json!({"name": "my-skill", "path": "dangling", "content": "x", "confirm": true}),
    );
    assert_eq!(status, 400, "{refused}");
    assert!(!std::path::Path::new("/nonexistent").exists());
}

#[test]
fn web_skill_import_matches_cli_and_rejects_path_param() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();

    let claude_skills = env.home.path().join(".claude/skills/local-tool");
    std::fs::create_dir_all(&claude_skills).unwrap();
    let skill_md = "---
name: local-tool
description: Test tool
---
Hello.
";
    std::fs::write(claude_skills.join("SKILL.md"), skill_md).unwrap();

    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);

    for key in ["path", "dir", "file", "source_path"] {
        let (status, reply) = ui_post(
            &mut ui,
            &cookie,
            "/api/skills/import",
            &serde_json::json!({
                "name": "local-tool",
                key: "/etc/passwd",
                "confirm": true,
            }),
        );
        assert_eq!(status, 400, "{key}: {reply}");
        assert!(
            reply
                .to_string()
                .contains(&format!("unknown parameter '{key}'")),
            "{key}: {reply}"
        );
    }

    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/import",
        &serde_json::json!({
            "name": "local-tool",
            "confirm": true,
        }),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["name"], "local-tool");
    assert_eq!(reply["result"]["origin"], "local");
    assert!(
        reply["cli"]
            .as_str()
            .is_some_and(|cli| cli.contains("muster skill import local-tool")),
        "action response must include CLI equivalent: {reply}"
    );

    assert!(env.config_dir().join("skills/local-tool/SKILL.md").exists());
}

#[test]
fn web_skill_import_all_and_auto_update_routes_match_cli() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let dir = env.home.path().join(".claude/skills/local-tool");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: local-tool\ndescription: Test tool\n---\nHello.\n",
    )
    .unwrap();

    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);

    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/import",
        &serde_json::json!({"all": true, "dry_run": true}),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["result"]["imported"][0]["name"], "local-tool");
    assert!(!env.config_dir().join("skills/local-tool").exists());

    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/import",
        &serde_json::json!({"all": true, "confirm": true}),
    );
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply["cli"]
            .as_str()
            .is_some_and(|cli| cli.contains("muster skill import --all")),
        "{reply}"
    );
    assert!(env.config_dir().join("skills/local-tool/SKILL.md").exists());

    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/auto-update",
        &serde_json::json!({"state": "on", "confirm": true}),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["result"]["auto_update"], true);
    assert!(
        reply["cli"]
            .as_str()
            .is_some_and(|cli| cli.contains("muster skill auto-update on")),
        "{reply}"
    );
    let manifest = std::fs::read_to_string(env.config_dir().join("muster.toml")).unwrap();
    assert!(manifest.contains("auto_update = true"), "{manifest}");

    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/skills/auto-update",
        &serde_json::json!({"state": "off", "path": "/etc", "confirm": true}),
    );
    assert_eq!(status, 400, "{reply}");
}

#[test]
fn ui_sync_on_first_use_surfaces_the_security_error_and_accepts_expect_signer() {
    let remote_dir = tempfile::TempDir::new().unwrap();
    let remote = remote_dir.path().join("central.git");
    let git_ok = |args: &[&str]| {
        assert!(Command::new("git").args(args).status().unwrap().success());
    };
    git_ok(&[
        "init",
        "--bare",
        "--quiet",
        "--initial-branch=main",
        remote.to_str().unwrap(),
    ]);
    let alice = support::MusterEnv::new();
    alice.run(&["--yes", "init"]).assert().success();
    alice
        .run(&["sync", "--remote", remote.to_str().unwrap()])
        .assert()
        .success();
    let signer = support::fleet_signer(&alice.config_dir());

    // A machine that cloned the repo by hand and has never pinned a fleet.
    let bob = support::MusterEnv::new();
    git_ok(&[
        "clone",
        "--quiet",
        remote.to_str().unwrap(),
        bob.config_dir().to_str().unwrap(),
    ]);
    let mut ui = Ui::start(&bob);
    let cookie = ui.session();

    let (status, _, body) = ui.request("POST", "/api/sync", Some(&cookie), Some("{}"));
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("--expect-signer"), "{body}");
    assert!(
        body.contains("SHA256:"),
        "the fingerprint is surfaced: {body}"
    );
    assert!(!bob.path().join(".local/state/muster/trust.json").exists());

    let request = format!("{{\"expect_signer\": \"{signer}\"}}");
    let (status, _, body) = ui.request("POST", "/api/sync", Some(&cookie), Some(&request));
    assert_eq!(status, 200, "{body}");
    assert!(bob.path().join(".local/state/muster/trust.json").exists());
}

fn web_json(
    ui: &mut Ui,
    method: &str,
    path: &str,
    cookie: &str,
    body: Option<&str>,
) -> (u16, Value) {
    let (status, _, text) = ui.request(method, path, Some(cookie), body);
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[test]
fn a_plan_can_count_the_unchanged_files_instead_of_listing_them() {
    let env = support::MusterEnv::new();
    let cfg = env.config_dir();
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("muster.toml"),
        "version = 1\n[agents]\nenabled = ['claude']\n[agents.subagents]\nsource = 'subagents'\n",
    )
    .unwrap();
    std::fs::write(cfg.join("AGENTS.md"), "Rule one\n").unwrap();
    let agents = cfg.join("subagents");
    std::fs::create_dir_all(&agents).unwrap();
    for n in 0..60 {
        let text = format!("---\nname: helper-{n}\ndescription: Helps\n---\n\nHelp.\n");
        std::fs::write(agents.join(format!("helper-{n}.md")), text).unwrap();
    }
    env.run(&["--yes", "sync"]).assert().success();
    std::fs::write(cfg.join("AGENTS.md"), "Rule two\n").unwrap();

    let (_, cli) = env.run_json(&["--format", "json", "plan"]);
    let (_, short) = env.run_json(&["--format", "json", "plan", "--unchanged", "0"]);
    env.run(&["plan", "--unchanged=-1"]).assert().code(2);
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let mut plan = |query: &str| {
        let (status, _, body) =
            ui.request("GET", &format!("/api/plan{query}"), Some(&cookie), None);
        assert_eq!(status, 200, "{body}");
        let value: Value = serde_json::from_str(&body).unwrap();
        (body.len(), value["result"].clone())
    };
    let (full_bytes, full) = plan("");
    assert_eq!(full, *cli.result(), "the plain route is the CLI's plan");
    let files = full["agents"][0]["files"].as_array().unwrap();
    let (changed, unchanged): (Vec<Value>, Vec<Value>) =
        files.iter().cloned().partition(|f| f["changed"] == true);
    assert!(!changed.is_empty() && unchanged.len() >= 60, "{full}");

    let (bytes, counted) = plan("?unchanged=0");
    assert!(bytes * 4 < full_bytes, "{bytes} of {full_bytes} bytes");
    assert_eq!(counted, *short.result());
    assert_eq!(counted["changes"], full["changes"]);
    assert_eq!(counted["agents"][0]["files"], Value::from(changed.clone()));
    assert_eq!(counted["agents"][0]["unchanged"], unchanged.len());

    let (_, some) = plan("?unchanged=7");
    let kept = some["agents"][0]["files"].as_array().unwrap();
    assert_eq!(kept.len(), changed.len() + 7);
    assert!(unchanged[..7].iter().all(|f| kept.contains(f)));
    assert_eq!(some["agents"][0]["unchanged"], unchanged.len());

    let (status, _, _) = ui.request("GET", "/api/plan?unchanged=x", Some(&cookie), None);
    assert_eq!(status, 400);
}

#[test]
fn history_is_a_registry_command_matching_the_web_route() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    env.run(&["--yes", "secret", "add", "hist/one", "--value-stdin"])
        .write_stdin("history-dummy-1")
        .assert()
        .success();
    let (out, cli) = env.run_json(&["--format", "json", "history"]);
    assert!(out.status.success(), "{}", cli.raw);
    assert_eq!(cli.command(), "history");
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, web) = web_json(&mut ui, "GET", "/api/history", &cookie, None);
    assert_eq!(status, 200);
    assert_eq!(web["command"], "history");
    assert_eq!(web["result"], *cli.result());
    assert_eq!(web["cli"], "muster rollback <generation>");
    assert!(web["result"]["events"].as_array().is_some());
    assert!(web["result"]["generations"].as_array().is_some());
}

/// State with 30 generations and 200 events, plus one torn log line that
/// `history` has always skipped. Generation 23 is a copied folder whose file
/// still says 1: folders, not files, number the generations.
fn long_history(env: &support::MusterEnv) -> std::path::PathBuf {
    env.run(&["--yes", "init"]).assert().success();
    let state = env.path().join(".local/state/muster");
    for n in 1..=30 {
        let dir = state.join(format!("generations/{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let generation = json!({
            "number": if n == 23 { 1 } else { n }, "created_at": "2026-12-01T10:00:00Z", "kind": "apply",
            "files": {}, "approved": {}, "backups": [],
        });
        std::fs::write(dir.join("generation.json"), generation.to_string()).unwrap();
    }
    let mut log = String::from("{\"at\":\"2026{\"at\":\"2026-12-01T10:00:00Z\"}\n");
    for n in 1..=200 {
        let event = json!({
            "at": "2026-12-01T10:00:00Z", "action": "secret.get",
            "subject": format!("app/{n}"), "actor": "box",
        });
        log += &format!("{event}\n");
    }
    std::fs::write(state.join("history.jsonl"), log).unwrap();
    state
}

#[test]
fn text_history_opens_only_the_generations_it_prints() {
    let env = support::MusterEnv::new();
    let state = long_history(&env);
    // Reading any generation below the ten newest would fail the command.
    for n in 1..=20 {
        std::fs::write(state.join(format!("generations/{n}/generation.json")), "{").unwrap();
    }
    let out = env.run(&["history"]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("  #30   2026-12-01 10:00  apply  0 file(s)\n  #29 "));
    assert!(
        text.contains("  #21 ") && !text.contains("  #20 "),
        "{text}"
    );
    assert!(text.contains("app/191 by box\n") && !text.contains("app/190 "));
    // 20 generations and 190 events; the torn line is not an event.
    assert!(text.contains("\n210 older entries hidden; "), "{text}");

    let out = env.run(&["history", "--limit", "15"]).output().unwrap();
    assert!(!out.status.success(), "a corrupt generation is not hidden");
}

#[test]
fn limited_history_is_bounded_and_its_pages_reach_every_item() {
    let env = support::MusterEnv::new();
    long_history(&env);
    let (_, full) = env.run_json(&["--format", "json", "history"]);
    let full = full.result().clone();
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let mut get = |query: &str| {
        let path = format!("/api/history?{query}");
        let (status, web) = web_json(&mut ui, "GET", &path, &cookie, None);
        assert_eq!(status, 200, "{web}");
        web["result"].clone()
    };
    let first = get("limit=8");
    assert_eq!(first["total"], json!({ "generations": 30, "events": 200 }));
    assert_eq!(first["commits"], full["commits"]);
    for list in ["generations", "events"] {
        let mut page = first.clone();
        let mut pages = Vec::new();
        loop {
            let items = page[list].as_array().unwrap().clone();
            assert!(items.len() <= 8, "{page}");
            pages.push(items);
            let Some(cursor) = page["older"][list].as_str() else {
                break;
            };
            page = get(&format!("limit=8&before={}", cursor.replace(':', "%3A")));
        }
        let paged: Vec<Value> = pages.into_iter().rev().flatten().collect();
        let mut all = full[list].as_array().unwrap().clone();
        if list == "generations" {
            for generation in &mut all {
                let generation = generation.as_object_mut().unwrap();
                let files = generation.remove("files").unwrap();
                generation.insert("file_count".into(), files.as_array().unwrap().len().into());
            }
        }
        assert_eq!(paged, all);
    }
}

#[test]
fn history_rejects_paging_it_cannot_do() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    for args in [
        &["--limit", "0"][..],
        &["--limit", "5", "--before", "events:1"],
        &["--format", "json", "--before", "events:1"],
        &["--format", "json", "--limit", "5", "--before", "secrets:1"],
        &["--format", "json", "--limit", "5", "--before", "events:-1"],
    ] {
        let out = env.run(&[&["history"], args].concat()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn web_secret_write_matches_cli_stdin_write() {
    let cli_env = support::MusterEnv::new();
    cli_env.run(&["--yes", "init"]).assert().success();
    cli_env
        .run(&["--yes", "secret", "add", "same/token", "--value-stdin"])
        .write_stdin("parity-dummy-1")
        .assert()
        .success();
    let web_env = support::MusterEnv::new();
    web_env.run(&["--yes", "init"]).assert().success();
    let mut ui = Ui::start(&web_env);
    let cookie = ui.session();
    let body = r#"{"path":"same/token","value":"parity-dummy-1","confirm":true}"#;
    let (status, web) = web_json(&mut ui, "POST", "/api/secret/add", &cookie, Some(body));
    assert_eq!(status, 200);
    let audit = |env: &support::MusterEnv| -> Vec<(String, String)> {
        std::fs::read_to_string(env.path().join(".local/state/muster/history.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|v| {
                (
                    v["action"].as_str().unwrap().to_owned(),
                    v["subject"].as_str().unwrap().to_owned(),
                )
            })
            .filter(|(a, _)| a == "secret.add")
            .collect()
    };
    assert_eq!(audit(&cli_env), audit(&web_env));
    assert_eq!(web["result"]["reference"], "native://same/token");
    // Same handler, same diagnostics: a duplicate add fails identically.
    let (status, again) = web_json(&mut ui, "POST", "/api/secret/add", &cookie, Some(body));
    assert_eq!(status, 400);
    let dup = cli_env
        .run(&[
            "--format",
            "json",
            "--yes",
            "secret",
            "add",
            "same/token",
            "--value-stdin",
        ])
        .write_stdin("parity-dummy-1")
        .output()
        .unwrap();
    let dup: Value = serde_json::from_slice(&dup.stdout).unwrap();
    assert_eq!(again["diagnostics"], dup["diagnostics"]);
}

#[test]
fn secret_value_never_appears_in_schema_history_or_cli_line() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let (_, schema) = env.run_json(&["--format", "json", "schema"]);
    let add = schema.result()["commands"]
        .as_array()
        .cloned()
        .or_else(|| schema.result().as_array().cloned())
        .unwrap()
        .into_iter()
        .find(|c| c["name"] == "secret.add")
        .unwrap();
    assert!(add["params"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "value" && p["kind"] == "secret"));
    // The CLI has no --value flag: values never travel in argv.
    env.run(&["secret", "add", "x/y", "--value", "nope"])
        .assert()
        .failure();
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let sentinel = "registry-sentinel-777";
    let body = format!(r#"{{"path":"leak/check","value":"{sentinel}","confirm":true}}"#);
    let (_, _, text) = ui.request("POST", "/api/secret/add", Some(&cookie), Some(&body));
    assert!(!text.contains(sentinel));
    for path in ["/api/history", "/api/secrets"] {
        let (_, _, text) = ui.request("GET", path, Some(&cookie), None);
        assert!(!text.contains(sentinel));
    }
    // Invalid shapes keep their status.
    for (body, expected) in [
        (r#"{"path":"a/b","confirm":true}"#, 400),
        (r#"{"path":"a/b","value":5,"confirm":true}"#, 400),
        (r#"{"path":"a/b","value":"v"}"#, 400),
    ] {
        let (status, _, text) = ui.request("POST", "/api/secret/add", Some(&cookie), Some(body));
        assert_eq!(status, expected, "{body}");
        assert!(!text.contains("\"v\""));
    }
}

#[test]
fn web_import_agents_route_matches_cli() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    let claude = env.home.path().join(".claude");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(claude.join("CLAUDE.md"), "Be kind.\n").unwrap();

    let mut ui = Ui::start(&env);
    let cookie = ui_session_cookie(&mut ui);
    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/import/agents",
        &serde_json::json!({"agent": "claude", "dry_run": true}),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["result"]["instructions"][0]["action"], "add");
    assert!(!env.config_dir().join("AGENTS.md").exists());

    let (status, reply) = ui_post(
        &mut ui,
        &cookie,
        "/api/import/agents",
        &serde_json::json!({"agent": ["claude"], "confirm": true}),
    );
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply["cli"]
            .as_str()
            .is_some_and(|cli| cli.contains("muster import agents")),
        "{reply}"
    );
    assert_eq!(
        std::fs::read_to_string(env.config_dir().join("AGENTS.md")).unwrap(),
        "Be kind.\n"
    );
}

/// A reference file that is not UTF-8 makes reading it fail: the managed
/// skill would then count as an unmanaged one.
#[test]
fn ui_onboarding_does_not_read_skill_contents() {
    let env = support::MusterEnv::new();
    env.run(&["--yes", "init"]).assert().success();
    for skill in [
        env.config_dir().join("skills/mine"),
        env.home.path().join(".claude/skills/mine"),
    ] {
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: mine\ndescription: Mine\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(skill.join("blob.bin"), [0xff]).unwrap();
    }
    let mut ui = Ui::start(&env);
    let cookie = ui.session();
    let (status, _, body) = ui.request("GET", "/api/onboarding", Some(&cookie), None);
    assert_eq!(status, 200, "{body}");
    let reply: Value = serde_json::from_str(&body).expect("onboarding JSON");
    assert_eq!(reply["result"]["unmanaged_skills_count"], 0, "{reply}");
    assert_eq!(reply["result"]["has_agent_config"], true, "{reply}");
}

#[test]
fn ui_onboarding_uninitialized_initialized_remote_and_team_mode_without_leaks() {
    // 1. Uninitialized HOME: /api/onboarding returns HTTP 200 with initialized=false
    //    and requires authentication (401 without session, 405 on POST).
    let env = support::MusterEnv::new();
    let mut ui = Ui::start(&env);
    assert_eq!(ui.request("GET", "/api/onboarding", None, None).0, 401);
    let cookie = ui.session();
    assert_eq!(
        ui.request("POST", "/api/onboarding", Some(&cookie), Some("{}"))
            .0,
        405
    );
    let (status, _, body) = ui.request("GET", "/api/onboarding", Some(&cookie), None);
    assert_eq!(status, 200, "{body}");
    let uninit: Value = serde_json::from_str(&body).expect("onboarding JSON");
    assert_eq!(uninit["ok"], true, "{uninit}");
    let r = &uninit["result"];
    assert_eq!(r["initialized"], false);
    assert_eq!(r["config_path"], env.config_dir().display().to_string());
    assert_eq!(r["has_remote"], false);
    assert!(r["remote_url"].is_null());
    assert!(r["signer_fingerprint"].is_null());
    assert_eq!(r["machine_count"], 0);
    assert_eq!(r["team_mode"], false);
    assert_eq!(r["has_synced"], false);
    assert_eq!(r["schedule_enabled"], false);
    assert_eq!(r["unmanaged_skills_count"], 0);
    assert_eq!(r["has_agent_config"], false);

    // 2. Freshly initialized solo fleet: initialized=true, machine_count=1,
    //    signer_fingerprint populated, no remote, no team mode, no agent config yet.
    let (_, init_out) = env.run_json(&["--format", "json", "--yes", "init"]);
    let recovery_key = init_out.result()["recovery_key"]
        .as_str()
        .expect("init returns recovery key")
        .to_owned();
    let signing_key_hex =
        std::fs::read_to_string(env.path().join(".local/state/muster/signing.key"))
            .expect("signing key exists")
            .trim()
            .to_owned();

    let (status, _, body) = ui.request("GET", "/api/onboarding", Some(&cookie), None);
    assert_eq!(status, 200, "{body}");
    let solo: Value = serde_json::from_str(&body).expect("solo onboarding JSON");
    let r = &solo["result"];
    assert_eq!(r["initialized"], true);
    assert_eq!(r["has_remote"], false);
    assert!(r["remote_url"].is_null());
    let fp = r["signer_fingerprint"]
        .as_str()
        .expect("signer_fingerprint present after init");
    assert!(fp.starts_with("SHA256:") && fp.len() == 7 + 64, "{fp}");
    assert_eq!(r["machine_count"], 1);
    assert_eq!(r["team_mode"], false);
    assert_eq!(r["has_synced"], false);
    assert_eq!(r["unmanaged_skills_count"], 0);
    assert_eq!(r["has_agent_config"], false);
    assert!(
        !body.contains(&recovery_key),
        "recovery key must never leak"
    );
    assert!(
        !body.contains("AGE-SECRET-KEY"),
        "age secret must never leak"
    );
    assert!(
        !body.contains(&signing_key_hex),
        "private signing key must never leak"
    );

    // 3. A failed first sync to a nonexistent remote writes sync-status.json with
    //    result="error"; /api/onboarding must still report has_synced=false.
    env.run(&[
        "--yes",
        "sync",
        "--remote",
        "file:///nonexistent-muster-onboarding-remote-does-not-exist",
    ])
    .assert()
    .failure();
    assert!(env
        .path()
        .join(".local/state/muster/sync-status.json")
        .is_file());
    let (status, _, body) = ui.request("GET", "/api/onboarding", Some(&cookie), None);
    assert_eq!(status, 200, "{body}");
    let after_failed_sync: Value = serde_json::from_str(&body).expect("failed sync JSON");
    assert_eq!(after_failed_sync["result"]["has_remote"], true);
    assert_eq!(
        after_failed_sync["result"]["has_synced"], false,
        "failed sync must not mark has_synced true"
    );

    // Clear the unreachable remote before running a local sync.
    let status_git = Command::new("git")
        .args([
            "-C",
            env.config_dir().to_str().unwrap(),
            "remote",
            "remove",
            "origin",
        ])
        .status()
        .expect("git remote remove");
    assert!(status_git.success());

    // 4. Configure a secret, create an unmanaged skill on disk, add AGENTS.md,
    //    sync locally, configure a remote with credentials, and invite a team member.
    let secret_sentinel = "onboarding-vault-secret-999";
    env.run(&["--yes", "secret", "add", "app/token", "--value-stdin"])
        .write_stdin(secret_sentinel)
        .assert()
        .success();

    // Unmanaged skill on disk for Claude.
    let unmanaged_dir = env.home.path().join(".claude/skills/disk-helper");
    std::fs::create_dir_all(&unmanaged_dir).unwrap();
    std::fs::write(
        unmanaged_dir.join("SKILL.md"),
        "---\nname: disk-helper\ndescription: helper on disk\n---\nBody\n",
    )
    .unwrap();

    // Shared instructions file in config repo.
    std::fs::write(env.config_dir().join("AGENTS.md"), "# Shared rules\n").unwrap();

    // Run local sync so sync-status.json reports result="ok" and generation 1 exists.
    env.run(&["--yes", "sync"]).assert().success();

    // Add a remote-helper URL with embedded userinfo and query token.
    let cred_password = "super-secret-git-token-xyz";
    let status_git = Command::new("git")
        .args([
            "-C",
            env.config_dir().to_str().unwrap(),
            "remote",
            "add",
            "origin",
            &format!(
                "https::https://alice:{cred_password}@example.invalid/org/fleet.git?token=leakme"
            ),
        ])
        .status()
        .expect("git remote add");
    assert!(status_git.success());

    // Invite a team member to activate team mode.
    env.run(&["--yes", "member", "add", "bob"])
        .assert()
        .success();

    let (status, _, body) = ui.request("GET", "/api/onboarding", Some(&cookie), None);
    assert_eq!(status, 200, "{body}");
    let team: Value = serde_json::from_str(&body).expect("team onboarding JSON");
    let r = &team["result"];
    assert_eq!(r["initialized"], true);
    assert_eq!(r["has_remote"], true);
    assert_eq!(
        r["remote_url"],
        "https::https://example.invalid/org/fleet.git"
    );
    assert_eq!(r["team_mode"], true);
    assert_eq!(r["has_synced"], true);
    assert_eq!(r["has_agent_config"], true);
    assert!(
        r["unmanaged_skills_count"].as_u64().unwrap_or(0) >= 1,
        "expected unmanaged skill on disk: {r}"
    );
    assert!(!body.contains(cred_password), "remote password leaked");
    assert!(!body.contains("leakme"), "remote query token leaked");
    assert!(!body.contains(secret_sentinel), "vault secret leaked");
    assert!(!body.contains(&recovery_key), "recovery key leaked");
    assert!(!body.contains("AGE-SECRET-KEY"), "age secret key leaked");
    assert!(!body.contains(&signing_key_hex), "signing key leaked");

    // 5. Verify SCP-like SSH remotes with '@' and ':' in the path and `ssh+git://`
    //    remotes preserve their exact account/host/path verbatim.
    for remote in [
        "git@example.invalid:repo@release.git",
        "example.invalid:repo@release:tag.git",
        "ssh+git://git@example.invalid/org/repo.git",
    ] {
        let status_git = Command::new("git")
            .args([
                "-C",
                env.config_dir().to_str().unwrap(),
                "remote",
                "set-url",
                "origin",
                remote,
            ])
            .status()
            .expect("git remote set-url");
        assert!(status_git.success());
        let (status, _, body) = ui.request("GET", "/api/onboarding", Some(&cookie), None);
        assert_eq!(status, 200, "{body}");
        let res: Value = serde_json::from_str(&body).expect("ssh onboarding JSON");
        assert_eq!(res["result"]["remote_url"], remote);
    }
}
