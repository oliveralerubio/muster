//! The web admin interface behind `muster ui`.
//!
//! - Listens on 127.0.0.1 only. Startup prints `http://127.0.0.1:<port>/?token=<t>`;
//!   the one-time token is consumed by the first request that presents it and
//!   exchanged for an HttpOnly, SameSite=Strict session cookie. Everything else
//!   without a valid session answers 401.
//! - Every asset is embedded in the binary; the CSP allows only this origin.
//! - The API is an explicit table (`ROUTES`) over the registry: each route runs
//!   its command through `cli::execute`, exactly like the CLI, and returns the
//!   envelope plus `cli`, the equivalent command line. Reads are GET, changes
//!   POST; confirmations need `{"confirm": true}` (the CLI's `--yes`).
//!   Profile and MCP-server edits post the same TOML text and KEY=VALUE lists
//!   the CLI accepts; the command stores them verbatim, so secret references
//!   stay references and no secret value ever needs to be sent.
//! - `POST /api/secret/reveal {"name", "confirm": true}` is the only path that
//!   returns a secret value, and it is recorded in the local history first.
//! - `POST /api/secret/add|rotate` accepts `path`, `value` and `confirm: true`.
//!   The value is moved into the registry's zeroizing secret slot (the CLI fills
//!   the same slot from stdin via `--value-stdin`) and the normal `secret.add` /
//!   `secret.rotate` handler runs; it never reaches ordinary parameters, the
//!   `cli` footer, responses or history.
//! - Two threads answer. The loop checks every request, reads its body and
//!   answers what is quick and only reads (assets, sign-in and `QUICK`).
//!   Everything else runs on one worker, one command at a time and in the order
//!   it came (`Queue`), so a slow command never holds up a quick read. A request
//!   sent behind an unanswered one of its own connection goes to the worker too,
//!   whatever it is: the loop never waits for another reply.

use std::collections::{HashSet, VecDeque};
use std::io::{IsTerminal, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};
use tiny_http::{Header, Method, Request, Response};

use crate::context::{Context, Globals};
use crate::errors::MusterError;
use crate::http_listener;
use crate::output::{Envelope, Format};
use crate::registry::{self, CommandSpec, ParamKind, Params};
use crate::secrets::SecretValue;

const INDEX_HTML: &str = include_str!("assets/index.html");
const STYLE_CSS: &str = include_str!("assets/style.css");
const APP_JS: &str = include_str!("assets/app.js");

const COOKIE: &str = "muster_session";
/// `<page>/<number>`: which view load of which open page asks. A page that
/// sends a higher number has given up what its earlier loads asked for.
const LOAD_HEADER: &str = "X-Muster-Load";
/// Open pages remembered, and the longest name one may have.
const MAX_PAGES: usize = 64;
const MAX_PAGE_NAME: usize = 32;
const MAX_BODY: u64 = 64 * 1024;
/// `POST /api/skills/file` carries a whole file (up to 256 KB, JSON-escaped).
const MAX_FILE_BODY: u64 = 600 * 1024;

/// Port `muster ui` uses unless `--port` says otherwise, so a browser tab
/// keeps pointing at the same address across restarts.
pub const DEFAULT_PORT: u16 = 47821;

/// State files (all 0600, in the state dir):
/// - `ui-instance.json`: port and config of the running server, so a second
///   `muster ui` can find it instead of failing with "address in use".
/// - `ui-login-token`: a one-time login a second invocation leaves for the
///   running server (valid for `HANDOFF_TTL`, consumed on use).
/// - `ui-sessions`: accepted session cookies, so open tabs survive a restart.
const INSTANCE_FILE: &str = "ui-instance.json";
const LOGIN_FILE: &str = "ui-login-token";
const SESSIONS_FILE: &str = "ui-sessions";
const HANDOFF_TTL: Duration = Duration::from_secs(600);
const MAX_SESSIONS: usize = 32;
const SESSION_MAX_AGE: u64 = 30 * 24 * 60 * 60;

/// One API route: `GET|POST /api/<path>` runs `command`. Commands that read
/// stdin, bootstrap identities or start servers (`init`, `ui`, `mcp`) are
/// absent. Secret writes use a dedicated body-only path; values only leave
/// through the audited `secret/reveal` route.
struct Route {
    path: &'static str,
    command: &'static str,
    post: bool,
    /// Parameters this route does not accept (e.g. `doctor --fix` on GET, or
    /// `profile set --from-file`, which must never read local files).
    hidden: &'static [&'static str],
    /// Footer shown instead of the command's own line, when a different
    /// command is the useful next step (history points at `rollback`).
    cli_hint: Option<&'static str>,
}

const fn get(path: &'static str, command: &'static str) -> Route {
    Route {
        path,
        command,
        post: false,
        hidden: &[],
        cli_hint: None,
    }
}

const fn post(path: &'static str, command: &'static str) -> Route {
    Route {
        path,
        command,
        post: true,
        hidden: &[],
        cli_hint: None,
    }
}

const ROUTES: &[Route] = &[
    get("status", "status"),
    get("why", "why"),
    get("effective", "effective"),
    get("agents", "agents"),
    get("machines", "machine.list"),
    get("members", "member.list"),
    get("groups", "group.list"),
    get("profiles", "profile.list"),
    get("providers", "provider.list"),
    Route {
        hidden: &["value-stdin", "prompt", "reason"],
        ..post("provider/add", "provider.add")
    },
    post("provider/rm", "provider.rm"),
    post("provider/use", "provider.use"),
    get("profile", "profile.show"),
    get("secrets", "secret.list"),
    // Edits an allow policy through the same signed-publication circuit as
    // the CLI (`secret.allow` → `trust::commit`); the panel never writes
    // muster.toml directly.
    post("secret/allow", "secret.allow"),
    get("secret/requests", "secret.requests"),
    get("secret/leases", "secret.leases"),
    post("secret/approve", "secret.approve"),
    post("secret/deny", "secret.deny"),
    post("secret/revoke", "secret.revoke"),
    // Remote agent identities. `add` returns the one-time token in its result
    // (shown once by the panel); only its hash is stored.
    get("remote-agents", "remote-agent.list"),
    post("remote-agent/add", "remote-agent.add"),
    post("remote-agent/revoke", "remote-agent.revoke"),
    Route {
        cli_hint: Some("muster rollback <generation>"),
        ..get("history", "history")
    },
    get("plan", "plan"),
    get("proposals", "proposal.list"),
    get("mcp-servers", "mcp-server.list"),
    get("schedule", "schedule.status"),
    Route {
        hidden: &["fix"],
        ..get("doctor", "doctor")
    },
    post("doctor", "doctor"),
    post("sync", "sync"),
    post("rollback", "rollback"),
    post("approve", "approve"),
    post("reject", "reject"),
    post("revoke", "revoke"),
    post("machine/assign", "machine.assign"),
    post("machine/sync", "machine.sync"),
    post("machine/rm", "machine.rm"),
    post("member/add", "member.add"),
    post("member/approve", "member.approve"),
    post("member/reject", "member.reject"),
    post("member/role", "member.role"),
    post("member/profile", "member.profile"),
    post("member/rm", "member.rm"),
    post("group/create", "group.create"),
    post("group/grant", "group.grant"),
    post("group/revoke", "group.revoke"),
    // `--from-file` would let a POST read arbitrary local files; the panel
    // edits profiles only through the inline `--toml` text.
    Route {
        hidden: &["from-file"],
        ..post("profile/set", "profile.set")
    },
    post("profile/rm", "profile.rm"),
    post("mcp-server/add", "mcp-server.add"),
    post("mcp-server/rm", "mcp-server.rm"),
    post("secret/rm", "secret.rm"),
    Route {
        hidden: &["value-stdin", "prompt", "reason"],
        ..post("secret/add", "secret.add")
    },
    Route {
        hidden: &["value-stdin", "prompt", "reason"],
        ..post("secret/rotate", "secret.rotate")
    },
    post("proposal/create", "proposal.create"),
    post("proposal/accept", "proposal.accept"),
    get("skills", "skill.list"),
    // `--project` and `--max-file-bytes` would let the panel probe arbitrary
    // directories and force unbounded transcript reads.
    Route {
        hidden: &["project", "max-file-bytes"],
        ..get("usage", "usage")
    },
    post("skills/check", "skill.check"),
    post("skills/add", "skill.add"),
    post("skills/update", "skill.update"),
    post("skills/rm", "skill.rm"),
    post("skills/pin", "skill.pin"),
    post("skills/customize", "skill.customize"),
    post("skills/auto-update", "skill.auto-update"),
    // The panel names an agent and a skill; the command resolves the folder
    // itself, so a request can never point it at an arbitrary directory.
    post("skills/import", "skill.import"),
    // Reads only the agents' own user-scope files, never a path from the request.
    post("import/agents", "import.agents"),
    get("skills/files", "skill.files"),
    get("skills/file", "skill.file.get"),
    post("skills/file", "skill.file.set"),
    get("secret/check", "secret.check"),
    get("connections", "connection.list"),
    get("connection/providers", "connection.providers"),
    post("connection/rm", "connection.rm"),
    // Self-update is opted into from this machine's terminal only (ADR 0006).
    Route {
        hidden: &["self-update"],
        ..post("schedule/enable", "schedule.enable")
    },
    post("schedule/disable", "schedule.disable"),
    // `--project` would let the panel edit any directory's `muster.toml`;
    // the panel toggles only the shared configuration.
    Route {
        hidden: &["project"],
        ..post("enable", "enable")
    },
    Route {
        hidden: &["project"],
        ..post("disable", "disable")
    },
];
/// The reads answered while a command runs. Each one was checked: it is quick
/// (`history` grows with its log), changes no file, asks no secret manager,
/// waits for no lock, and the guard does not verify the fleet state for it.
/// Every other route waits its turn on the worker.
const QUICK: &[&str] = &[
    "agents",
    "machines",
    "members",
    "groups",
    "profiles",
    "profile",
    "mcp-servers",
    "schedule",
    "history",
    "proposals",
    "connections",
    "connection/providers",
    "skills/files",
    "skills/file",
];

/// Reads, and apart from them changes, that may wait for the worker. A read past
/// that is refused; a change never is: the loop itself waits. One browser holds
/// about six requests open, so it cannot get there.
const MAX_WAITING: usize = 64;
/// Stack of the threads that run commands: what the main thread of a CLI run gets.
const STACK: usize = 8 * 1024 * 1024;
/// How long the end of the panel waits for the last replies to be read.
const LAST_REPLIES: Duration = Duration::from_secs(2);

/// Reference schemes the panel may reveal. `env://` is excluded: it would read
/// the panel process's own environment.
const REVEAL_SCHEMES: &[&str] = &["native", "op", "bws", "doppler", "infisical"];

/// Body keys that map to global flags rather than command parameters.
const CONFIRM: &str = "confirm";
const DRY_RUN: &str = "dry_run";

/// Serve until SIGINT (or end of input on an interactive stdin).
///
/// `port` is `None` for "the default": `DEFAULT_PORT`, falling back to a random
/// port when another program holds it. If a `muster ui` for this same config
/// already serves the port, nothing new is started: a fresh one-time login for
/// the running server is printed (and opened) instead.
pub fn serve(ctx: &Context, port: Option<u16>, open: bool) -> Result<Value, MusterError> {
    let wanted = port.unwrap_or(DEFAULT_PORT);
    let server = match http_listener::serve(("127.0.0.1", wanted)) {
        Ok(server) => server,
        Err(bind_error) => {
            if running_instance(&ctx.state_dir, &ctx.config_dir, wanted) {
                return hand_off(ctx, wanted, open);
            }
            if port.is_some() {
                return Err(MusterError::Operational(format!(
                    "cannot listen on 127.0.0.1:{wanted}: {bind_error}"
                )));
            }
            ctx.progress(&format!(
                "Port {wanted} is in use by another program; using a random port."
            ));
            http_listener::serve(("127.0.0.1", 0u16))
                .map_err(|e| MusterError::Operational(format!("cannot listen on 127.0.0.1: {e}")))?
        }
    };
    let port = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .ok_or_else(|| MusterError::Operational("server has no TCP address".into()))?;
    let token = random_hex()?;
    let url = format!("http://127.0.0.1:{port}/?token={token}");
    let _ = crate::lock::create_private_dir(&ctx.state_dir);
    let _ = write_private(
        &ctx.state_dir.join(INSTANCE_FILE),
        &json!({ "port": port, "pid": std::process::id(), "config": ctx.config_dir }).to_string(),
    );

    announce(ctx, &url, port, &token, false);
    ctx.progress("Muster UI is running; press Ctrl-C to stop.");
    if open {
        open_browser(&url);
    }

    #[cfg(all(target_env = "musl", target_pointer_width = "64"))]
    muster_alloc::return_freed_memory_at_once();
    let server = Arc::new(server);
    let queue = Arc::new(Queue::default());
    if std::io::stdin().is_terminal() {
        // Ctrl-D ends the session like Ctrl-C does, once the running command ends.
        let end = End(Arc::clone(&server), Arc::clone(&queue));
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            drop(end);
        });
    }

    let api = Arc::new(Api {
        config_dir: ctx.config_dir.clone(),
        state_dir: ctx.state_dir.clone(),
        attempts: Arc::default(),
    });
    let mut ui = Ui {
        port,
        token: Some(token),
        sessions: load_sessions(&ctx.state_dir),
        api: Arc::clone(&api),
        queue: Arc::clone(&queue),
    };
    start("commands", &server, &queue, move |_, queue| {
        queue.work(&api);
    })?;
    start("requests", &server, &queue, move |server, queue| {
        while let (Ok(request), false) = (server.recv(), queue.stopped()) {
            ui.handle(request);
        }
    })?;
    let ended = queue.wait_until_over();
    // The clients still waiting see the panel go away when the process ends.
    // Dropped here, each request would get an empty reply, which a view shows as
    // no data, and a client that does not read could hold up the end.
    std::mem::forget((server, queue));
    let _ = std::fs::remove_file(ctx.state_dir.join(INSTANCE_FILE));
    ended.map(|()| Value::Null)
}

/// Ends the panel when dropped: a thread of it finished, or the user is done.
struct End(Arc<tiny_http::Server>, Arc<Queue>);

impl Drop for End {
    fn drop(&mut self) {
        self.1.stop();
        self.0.unblock();
    }
}

/// Run `body` on a thread of its own; the panel ends when it does.
fn start(
    name: &str,
    server: &Arc<tiny_http::Server>,
    queue: &Arc<Queue>,
    body: impl FnOnce(&tiny_http::Server, &Queue) + Send + 'static,
) -> Result<(), MusterError> {
    let end = End(Arc::clone(server), Arc::clone(queue));
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(STACK)
        .spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| body(&end.0, &end.1));
            let panicked = std::panic::catch_unwind(run).is_err();
            end.1.finished(panicked);
        })
        .map(|_| ())
        .map_err(|e| MusterError::Operational(format!("cannot start a thread: {e}")))
}

/// Print the login line (`url` alone as text, standard envelope as JSON).
fn announce(ctx: &Context, url: &str, port: u16, token: &str, handoff: bool) {
    let line = match ctx.format {
        Format::Json => {
            let envelope = Envelope::new(
                "ui",
                true,
                json!({ "url": url, "port": port, "token": token, "handoff": handoff }),
                Vec::new(),
            );
            serde_json::to_string(&envelope).expect("envelope serializes")
        }
        Format::Text => url.to_owned(),
    };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

/// A server for this config is answering on `port` (not merely a busy port):
/// the instance file names this port and config, and the listener says it is
/// a `muster ui`.
fn running_instance(state_dir: &Path, config_dir: &Path, port: u16) -> bool {
    let Ok(text) = std::fs::read_to_string(state_dir.join(INSTANCE_FILE)) else {
        return false;
    };
    let Ok(info) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    info["port"].as_u64() == Some(u64::from(port))
        && info["config"].as_str().map(Path::new) == Some(config_dir)
        && probe_muster(port)
}

/// Ask the listener on `port` (without credentials) whether it is a Muster UI.
fn probe_muster(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let mut reply = String::new();
    stream.write_all(request.as_bytes()).is_ok()
        && stream.read_to_string(&mut reply).is_ok()
        && reply.contains("`muster ui`")
}

/// Leave a one-time login for the running server and return its URL/JSON result.
fn hand_off(ctx: &Context, port: u16, open: bool) -> Result<Value, MusterError> {
    let token = random_hex()?;
    crate::lock::create_private_dir(&ctx.state_dir)?;
    write_private(&ctx.state_dir.join(LOGIN_FILE), &token)
        .map_err(|e| MusterError::Operational(format!("cannot hand off the login: {e}")))?;
    let url = format!("http://127.0.0.1:{port}/?token={token}");
    ctx.progress(&format!(
        "Muster UI is already running on port {port}; this is a fresh login for it."
    ));
    if open {
        open_browser(&url);
    }
    let data = json!({ "url": url, "port": port, "token": token, "handoff": true });
    Ok(crate::commands::text::human(ctx, data, |_| url))
}

/// Write `contents` to `path` with mode 0600, atomically.
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(contents.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Sessions saved by an earlier run (32 lowercase hex characters per line).
fn load_sessions(state_dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(state_dir.join(SESSIONS_FILE)).unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|l| l.len() == 32 && l.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .collect()
}

/// What only the loop touches: who may ask, and where the request goes.
struct Ui {
    port: u16,
    /// The one-time login token; `None` once used.
    token: Option<String>,
    sessions: Vec<String>,
    api: Arc<Api>,
    queue: Arc<Queue>,
}

/// Runs commands, for the loop and for the worker.
struct Api {
    config_dir: PathBuf,
    state_dir: PathBuf,
    /// OAuth connection attempts started from the panel, by attempt id:
    /// `{"state": "pending"}` until the browser comes back, then the outcome.
    attempts: Arc<Mutex<Vec<(String, Value)>>>,
}

/// Most connection attempts the panel remembers.
const MAX_ATTEMPTS: usize = 16;

struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
}

impl Reply {
    fn json(status: u16, value: Value) -> Self {
        Self::new(status, "application/json", value.to_string())
    }

    fn new(status: u16, content_type: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type,
            body: body.into(),
        }
    }

    fn error(status: u16, message: &str) -> Self {
        Self::json(status, json!({ "ok": false, "error": message }))
    }
}

/// What a checked request asks for.
enum Work {
    /// Nothing more: the reply is known.
    Reply(Reply),
    Onboarding,
    Attempt(Map<String, Value>),
    Command(Call),
    Reveal(Map<String, Value>),
    Connect(Map<String, Value>),
    /// A POST to this route whose body the loop could not read: the client waits
    /// for `100 Continue`, which cannot leave before the earlier replies.
    Unread(String),
}

impl From<Reply> for Work {
    fn from(reply: Reply) -> Self {
        Self::Reply(reply)
    }
}

struct Call {
    route: &'static Route,
    params: Vec<(String, Value)>,
    flags: Flags,
    secret: Option<SecretValue>,
}

impl Work {
    /// Whether the loop may answer it while a command runs.
    fn is_quick(&self) -> bool {
        match self {
            Self::Reply(_) | Self::Onboarding | Self::Attempt(_) => true,
            Self::Command(call) => !call.route.post && QUICK.contains(&call.route.path),
            Self::Reveal(_) | Self::Connect(_) | Self::Unread(_) => false,
        }
    }

    /// Whether it is a command that only reads: a GET.
    fn is_read(&self) -> bool {
        matches!(self, Self::Command(call) if !call.route.post)
    }

    /// Whether one run answers both: the same GET with the same parameters.
    fn is_same_read(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Command(a), Self::Command(b))
            if self.is_read() && other.is_read()
                && a.route.path == b.route.path && a.params == b.params && a.flags == b.flags)
    }

    /// Whether it may change something: a POST.
    fn is_change(&self) -> bool {
        !self.is_quick() && !self.is_read()
    }
}

/// What to run and the requests it answers. Only a GET answers more than one.
struct Job {
    work: Work,
    askers: Vec<Asker>,
}

/// A request and the session cookie its reply sets.
struct Asker {
    request: Request,
    cookie: Option<String>,
}

impl Asker {
    fn client(&self) -> Client {
        client(&self.request)
    }
}

impl Job {
    fn is_from(&self, client: Client) -> bool {
        self.askers.iter().any(|a| a.client() == client)
    }
}

/// The connection a request came on. Replies leave it in the order of its
/// requests: writing one waits until every earlier one is written.
type Client = Option<SocketAddr>;

fn client(request: &Request) -> Client {
    request.remote_addr().copied()
}

/// The commands waiting for the worker, in the order they came.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    changed: Condvar,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    /// A command runs now.
    running: bool,
    /// Whose reply the worker computes or writes now.
    answering: Vec<Client>,
    /// The open pages and the newest view load each has asked for, the page that
    /// asked last at the end.
    pages: VecDeque<(String, u64)>,
    stopped: bool,
    /// Threads of the panel that ended, and whether one panicked.
    ended: usize,
    panicked: bool,
}

impl QueueState {
    /// Whether an earlier request of `client` waits for the worker's answer.
    fn owes(&self, client: Client) -> bool {
        self.answering.contains(&client) || self.jobs.iter().any(|j| j.is_from(client))
    }

    /// Which job is next: the oldest, except that a quick one goes first, as on
    /// the loop, once every earlier request of its connection is answered. So
    /// no change ever overtakes another.
    fn turn(&self) -> usize {
        let mut seen = HashSet::new();
        let free = |job: &Job| {
            let mut first = true;
            for asker in &job.askers {
                first &= seen.insert(asker.client());
            }
            first && job.work.is_quick()
        };
        self.jobs.iter().position(free).unwrap_or(0)
    }
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, state: MutexGuard<'a, QueueState>) -> MutexGuard<'a, QueueState> {
        self.changed.wait(state).unwrap_or_else(|e| e.into_inner())
    }

    /// Whether an earlier request of `client` is not answered yet. Only the loop
    /// adds work, so on the loop a `false` stays true until it does.
    fn owes(&self, client: Client) -> bool {
        self.lock().owes(client)
    }

    /// Nothing runs and nothing waits; stays true like [`Queue::owes`].
    fn idle(&self) -> bool {
        let state = self.lock();
        state.answering.is_empty() && state.jobs.is_empty()
    }

    fn stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Give a request its place, in the order of arrival, or give it back when
    /// the loop can answer it now. When too many wait, a read is refused and a
    /// change makes the loop wait.
    ///
    /// A GET that already waits is not run twice, unless a change waits behind
    /// it: the answer must show that change. Nor when a request of the same
    /// connection waits behind it, which has to be answered first.
    fn push(&self, mut work: Work, asker: Asker) -> Option<(Work, Asker)> {
        let mut state = self.lock();
        let at_once =
            |state: &QueueState, work: &Work| work.is_quick() && !state.owes(asker.client());
        let waiting = |state: &QueueState, kind: fn(&Work) -> bool| -> usize {
            let jobs = state.jobs.iter().filter(|j| kind(&j.work));
            jobs.map(|j| j.askers.len()).sum()
        };
        if work.is_change() {
            while !state.stopped && waiting(&state, Work::is_change) >= MAX_WAITING {
                state = self.wait(state);
            }
        } else if work.is_read()
            && !at_once(&state, &work)
            && waiting(&state, Work::is_read) >= MAX_WAITING
        {
            work = Reply::error(503, "too many requests are waiting; try again").into();
        }
        if at_once(&state, &work) {
            return Some((work, asker));
        }
        let same_run = state
            .jobs
            .iter_mut()
            .rev()
            .take_while(|job| !job.work.is_change() && !job.is_from(asker.client()))
            .find(|job| job.work.is_same_read(&work));
        match same_run {
            Some(job) => job.askers.push(asker),
            None => state.jobs.push_back(Job {
                work,
                askers: vec![asker],
            }),
        }
        self.changed.notify_all();
        None
    }

    /// `page` asks for its view load `number`. Whether it has gone past that load
    /// already: nobody would see the answer. Otherwise the reads it still waits
    /// for from earlier loads are given up, except one behind another request of
    /// its connection: its reply would have to wait. Never a change.
    fn gone_past(&self, page: &str, number: u64) -> bool {
        let mut gone: Vec<Asker> = Vec::new();
        let mut state = self.lock();
        let known = state.pages.iter().position(|(p, _)| p == page);
        let newest = known
            .and_then(|i| state.pages.remove(i))
            .map_or(number, |(_, seen)| seen.max(number));
        state.pages.push_back((page.to_owned(), newest));
        if state.pages.len() > MAX_PAGES {
            state.pages.pop_front();
        }
        if number < newest {
            return true;
        }
        let mut owed: HashSet<Client> = state.answering.iter().copied().collect();
        for job in &mut state.jobs {
            let read = job.work.is_read();
            for asker in std::mem::take(&mut job.askers) {
                let old = view_load(&asker.request).is_some_and(|(p, n)| p == page && n < number);
                if owed.insert(asker.client()) && read && old {
                    gone.push(asker);
                } else {
                    job.askers.push(asker);
                }
            }
        }
        state.jobs.retain(|job| !job.askers.is_empty());
        drop(state);
        self.changed.notify_all();
        for asker in gone {
            respond(asker.request, &given_up(), asker.cookie.as_deref());
        }
        false
    }

    /// The next job, once there is one; `None` after [`Queue::stop`].
    fn next(&self) -> Option<Job> {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return None;
            }
            let turn = state.turn();
            if let Some(job) = state.jobs.remove(turn) {
                state.running = !matches!(job.work, Work::Unread(_));
                state.answering = job.askers.iter().map(Asker::client).collect();
                self.changed.notify_all();
                return Some(job);
            }
            state = self.wait(state);
        }
    }

    /// Run the jobs one after another until [`Queue::stop`].
    fn work(&self, api: &Api) {
        while let Some(mut job) = self.next() {
            if let (Work::Unread(name), [asker]) = (&job.work, &mut job.askers[..]) {
                // A client may never send its body: nothing runs meanwhile, and
                // the end of the panel does not wait for it.
                job.work = api.post(name, &mut asker.request);
                let mut state = self.lock();
                state.running = !state.stopped;
                if state.stopped {
                    std::mem::forget(job);
                    return;
                }
            }
            let reply = api.run(job.work, false);
            self.lock().running = false;
            self.changed.notify_all();
            for asker in job.askers {
                respond(asker.request, &reply, asker.cookie.as_deref());
            }
            self.lock().answering.clear();
        }
    }

    /// Start nothing more.
    fn stop(&self) {
        self.lock().stopped = true;
        self.changed.notify_all();
    }

    /// A thread of the panel ended.
    fn finished(&self, panicked: bool) {
        let mut state = self.lock();
        state.ended += 1;
        state.panicked |= panicked;
        self.changed.notify_all();
    }

    /// Wait for [`Queue::stop`] and then for the running command, however long it
    /// takes, but not for ever for a client that does not read its reply.
    fn wait_until_over(&self) -> Result<(), MusterError> {
        let mut state = self.lock();
        while !state.stopped || (state.running && !state.panicked) {
            state = self.wait(state);
        }
        let writing = |state: &mut QueueState| state.ended < 2;
        let (state, _) = (self.changed)
            .wait_timeout_while(state, LAST_REPLIES, writing)
            .unwrap_or_else(|e| e.into_inner());
        if state.panicked {
            return Err(MusterError::Operational("the panel crashed".into()));
        }
        Ok(())
    }
}

/// The page and view load a GET names in [`LOAD_HEADER`].
fn view_load(request: &Request) -> Option<(&str, u64)> {
    let mut headers = request.headers().iter();
    let header = headers.find(|h| h.field.equiv(LOAD_HEADER))?;
    let (page, number) = header.value.as_str().split_once('/')?;
    if *request.method() != Method::Get || page.len() > MAX_PAGE_NAME {
        return None;
    }
    Some((page, number.parse().ok()?))
}

/// The reply to a read that its page no longer waits for.
fn given_up() -> Reply {
    Reply::error(409, "the page has moved on to another view")
}

fn respond(request: Request, reply: &Reply, cookie: Option<&str>) {
    let mut response = Response::from_string(reply.body.as_str())
        .with_status_code(reply.status)
        .with_header(header("Content-Type", reply.content_type))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Content-Type-Options", "nosniff"))
        .with_header(header("X-Frame-Options", "DENY"))
        .with_header(header("Referrer-Policy", "no-referrer"))
        .with_header(header(
            "Content-Security-Policy",
            "default-src 'self'; img-src 'self' data:; connect-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        ));
    if let Some(cookie) = cookie {
        response = response.with_header(header("Set-Cookie", cookie));
    }
    let _ = request.respond(response);
}

impl Ui {
    fn handle(&mut self, mut request: Request) {
        let (work, cookie) = self.answer(&mut request);
        if let Some((work, asker)) = self.queue.push(work, Asker { request, cookie }) {
            let reply = self.api.run(work, !self.queue.idle());
            respond(asker.request, &reply, asker.cookie.as_deref());
        }
    }

    /// What to do, and the session cookie to set when this request signed in.
    fn answer(&mut self, request: &mut Request) -> (Work, Option<String>) {
        let refuse = |status, message: &str| (Reply::error(status, message).into(), None);
        if !self.host_allowed(request) {
            return refuse(403, "unexpected Host header");
        }
        let (path, query) = split_url(request.url());
        let method = request.method().clone();
        let mut cookie = None;
        if !self.has_session(request) {
            let presented = query.iter().find(|(k, _)| k == "token").map(|(_, v)| v);
            let valid =
                method == Method::Get && presented.is_some_and(|given| self.take_token(given));
            if !valid {
                return refuse(401, "unauthorized: open the URL printed by `muster ui`");
            }
            let session = match random_hex() {
                Ok(session) => session,
                Err(e) => return refuse(500, &e.to_string()),
            };
            cookie = Some(format!(
                "{COOKIE}={session}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_MAX_AGE}"
            ));
            self.sessions.push(session);
            self.persist_sessions();
        }
        if view_load(request).is_some_and(|(page, number)| self.queue.gone_past(page, number)) {
            return (given_up().into(), cookie);
        }
        (self.route(request, &method, &path, &query), cookie)
    }

    fn route(
        &self,
        request: &mut Request,
        method: &Method,
        path: &str,
        query: &[(String, String)],
    ) -> Work {
        let reply = match (method, path) {
            (Method::Get, "/") | (Method::Get, "/index.html") => {
                Reply::new(200, "text/html; charset=utf-8", INDEX_HTML)
            }
            (Method::Get, "/style.css") => Reply::new(200, "text/css; charset=utf-8", STYLE_CSS),
            (Method::Get, "/app.js") => Reply::new(200, "text/javascript; charset=utf-8", APP_JS),
            (_, p) if p.starts_with("/api/") => {
                let name = p["/api/".len()..].trim_matches('/').to_owned();
                match method {
                    Method::Get => {
                        let body = query
                            .iter()
                            .filter(|(k, _)| k != "token")
                            .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
                            .collect();
                        return self.api.work(&name, false, body);
                    }
                    Method::Post => {
                        let expects = |h: &Header| h.field.equiv("Expect");
                        return if request.headers().iter().any(expects)
                            && self.queue.owes(client(request))
                        {
                            Work::Unread(name)
                        } else {
                            self.api.post(&name, request)
                        };
                    }
                    _ => Reply::error(405, "method not allowed"),
                }
            }
            _ => Reply::error(404, "not found"),
        };
        reply.into()
    }
}

impl Api {
    /// Read the body of a POST to `name` and find out what it asks for.
    fn post(&self, name: &str, request: &mut Request) -> Work {
        let max = if name == "skills/file" {
            MAX_FILE_BODY
        } else {
            MAX_BODY
        };
        match read_json(request, max) {
            Ok(body) => self.work(name, true, body),
            Err(reply) => reply.into(),
        }
    }

    fn work(&self, name: &str, post: bool, body: Map<String, Value>) -> Work {
        if name == "onboarding" {
            return if !post {
                Work::Onboarding
            } else {
                Reply::error(405, "wrong method for /api/onboarding").into()
            };
        }
        if name == "secret/reveal" && post {
            return Work::Reveal(body);
        }
        if name == "connection/connect" && post {
            return Work::Connect(body);
        }
        if name == "connection/attempt" && !post {
            return Work::Attempt(body);
        }
        let Some(route) = ROUTES.iter().find(|r| r.path == name && r.post == post) else {
            let other = ROUTES.iter().any(|r| r.path == name);
            return if other || name == "secret/reveal" {
                Reply::error(405, &format!("wrong method for /api/{name}"))
            } else {
                Reply::error(404, &format!("unknown API route /api/{name}"))
            }
            .into();
        };
        let spec = registry::find(route.command).expect("routes map to registered commands");
        let mut body = body;
        let secret = match take_secret_input(spec, &mut body) {
            Ok(secret) => secret,
            Err(reply) => return reply.into(),
        };
        let (mut params, flags) = match parse_params(spec, route.hidden, body) {
            Ok(parsed) => parsed,
            Err(e) => {
                let cli = cli_line(spec, &[], Flags::default());
                return self.failure(spec, &cli, e).into();
            }
        };
        if secret.is_some() {
            // The footer shows the CLI equivalent, which reads the value on stdin.
            params.push(("value-stdin".into(), Value::Bool(true)));
        }
        Work::Command(Call {
            route,
            params,
            flags,
            secret,
        })
    }

    /// `beside`: the worker may be running another command meanwhile.
    fn run(&self, work: Work, beside: bool) -> Reply {
        match work {
            Work::Reply(reply) => reply,
            Work::Onboarding => self.onboarding(),
            Work::Attempt(body) => self.attempt(&body),
            Work::Command(call) => self.call(call, beside),
            Work::Reveal(body) => self.reveal(body),
            Work::Connect(body) => self.connect(body),
            Work::Unread(_) => Reply::error(400, "unreadable body"),
        }
    }

    fn call(&self, call: Call, beside: bool) -> Reply {
        let spec = registry::find(call.route.command).expect("routes map to registered commands");
        let hint = call.route.cli_hint;
        self.execute_as(spec, &call.params, call.flags, call.secret, hint, beside)
    }

    /// Run a command exactly like the CLI does (`cli::execute`, never prompting:
    /// confirmation comes from the body).
    fn execute(
        &self,
        spec: &'static CommandSpec,
        params: &[(String, Value)],
        flags: Flags,
    ) -> Reply {
        self.execute_as(spec, params, flags, None, None, false)
    }

    fn execute_as(
        &self,
        spec: &'static CommandSpec,
        params: &[(String, Value)],
        flags: Flags,
        secret: Option<SecretValue>,
        cli_hint: Option<&str>,
        beside: bool,
    ) -> Reply {
        let cli = cli_hint.map_or_else(|| cli_line(spec, params, flags), str::to_owned);
        let mut typed = Params::default();
        for (k, v) in params {
            typed.set(k.clone(), v.clone());
        }
        if let Some(secret) = secret {
            typed.set_secret(secret);
        }
        let globals = Globals {
            config: Some(self.config_dir.clone()),
            format: Some(Format::Json),
            yes: flags.confirm,
            dry_run: flags.dry_run,
            quiet: true,
            verbose: false,
            audit_actor: None,
            web_approval: flags.confirm,
        };
        let (envelope, code) = if beside {
            crate::dispatch::execute_beside(spec, globals, &typed)
        } else {
            crate::cli::execute(spec, globals, &typed, false)
        };
        // A command that ran but reported problems (e.g. doctor) keeps its result.
        let status = if code == 0 || !envelope.result.is_null() {
            200
        } else {
            http_status(code)
        };
        reply(&envelope, &cli, status)
    }

    fn failure(&self, spec: &CommandSpec, cli: &str, err: MusterError) -> Reply {
        let status = http_status(err.exit_code());
        envelope(
            spec.name,
            false,
            Value::Null,
            vec![err.to_diagnostic()],
            cli,
            status,
        )
    }

    /// Read-only onboarding metadata that works before and after `muster init`.
    /// Never exposes private keys, recovery keys, or embedded remote credentials.
    fn onboarding(&self) -> Reply {
        let manifest_path = self.config_dir.join(crate::manifest::FILE_NAME);
        let initialized = manifest_path.is_file();
        let config_path = self.config_dir.display().to_string();
        let schedule_enabled = crate::commands::schedule::is_enabled();

        if !initialized {
            return envelope(
                "onboarding",
                true,
                json!({
                    "initialized": false,
                    "config_path": config_path,
                    "has_remote": false,
                    "remote_url": Value::Null,
                    "signer_fingerprint": Value::Null,
                    "machine_count": 0,
                    "team_mode": false,
                    "has_synced": false,
                    "schedule_enabled": schedule_enabled,
                    "unmanaged_skills_count": 0,
                    "has_agent_config": false,
                }),
                Vec::new(),
                "muster init",
                200,
            );
        }

        let remote_url = crate::git::remote_url(&self.config_dir)
            .ok()
            .map(|u| scrub_remote_url(&u))
            .filter(|u| !u.is_empty());
        let has_remote = remote_url.is_some();
        let signer_fingerprint = crate::fleet_state::FleetState::load(&self.config_dir)
            .ok()
            .flatten()
            .map(|state| crate::signing::fingerprint(&state.payload.signer));
        let has_synced = sync_status_succeeded(&self.state_dir)
            || crate::engine::generations(&self.state_dir).is_ok_and(|g| !g.is_empty());

        let (machine_count, team_mode, unmanaged_skills_count, has_agent_config) =
            match crate::manifest::Manifest::load(&self.config_dir) {
                Ok(manifest) => {
                    let (has_managed_skills, unmanaged_count) =
                        crate::commands::skill::onboarding_skill_stats(
                            &self.config_dir,
                            &self.state_dir,
                            &manifest,
                        );
                    let has_agent_config =
                        has_managed_skills || has_agent_config(&self.config_dir, &manifest);
                    (
                        manifest.machines.len(),
                        !manifest.members.is_empty(),
                        unmanaged_count,
                        has_agent_config,
                    )
                }
                Err(_) => (0, false, 0, false),
            };

        envelope(
            "onboarding",
            true,
            json!({
                "initialized": true,
                "config_path": config_path,
                "has_remote": has_remote,
                "remote_url": remote_url,
                "signer_fingerprint": signer_fingerprint,
                "machine_count": machine_count,
                "team_mode": team_mode,
                "has_synced": has_synced,
                "schedule_enabled": schedule_enabled,
                "unmanaged_skills_count": unmanaged_skills_count,
                "has_agent_config": has_agent_config,
            }),
            Vec::new(),
            "muster status",
            200,
        )
    }

    fn reveal(&self, body: Map<String, Value>) -> Reply {
        let spec = registry::find("secret.get").expect("secret.get is registered");
        let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
        let reference = if let Some((scheme, _)) = name.split_once("://") {
            if !REVEAL_SCHEMES.contains(&scheme) {
                let params = vec![("reference".to_owned(), Value::from(name))];
                let err = MusterError::Usage(format!(
                    "the panel cannot reveal '{scheme}://' references; allowed: {}",
                    REVEAL_SCHEMES.join(", ")
                ));
                return self.failure(spec, &cli_line(spec, &params, Flags::default()), err);
            }
            name.to_owned()
        } else {
            format!("native://{name}")
        };
        let params = vec![
            ("reference".to_owned(), Value::from(reference)),
            ("reveal".to_owned(), Value::Bool(true)),
        ];
        let flags = Flags {
            confirm: true,
            dry_run: false,
        };
        if name.is_empty() {
            let err = MusterError::Usage("reveal needs the secret \"name\"".into());
            return self.failure(spec, &cli_line(spec, &params, flags), err);
        }
        if body.get(CONFIRM).and_then(Value::as_bool) != Some(true) {
            let err = MusterError::Usage(
                "revealing a secret requires explicit confirmation: {\"confirm\": true}".into(),
            );
            return self.failure(spec, &cli_line(spec, &params, flags), err);
        }
        // `secret get --reveal` records the reveal in the local history.
        self.execute(spec, &params, flags)
    }

    /// Start "connect with ..." for `{"service": "<id>", "id"?: "<connection>"}`.
    /// The browser is sent to the returned `authorize_url`; the callback is
    /// awaited on a background thread so the panel stays responsive, and the
    /// outcome is read from `GET /api/connection/attempt?id=<attempt>`.
    fn connect(&self, body: Map<String, Value>) -> Reply {
        let spec = registry::find("connection.add").expect("connection.add is registered");
        let mut params = Params::default();
        let mut shown = Vec::new();
        for key in ["service", "id"] {
            match body.get(key) {
                Some(Value::String(v)) if !v.is_empty() => {
                    params.set(key, Value::from(v.as_str()));
                    shown.push((key.to_owned(), Value::from(v.as_str())));
                }
                None | Some(Value::Null) => {}
                Some(_) => return Reply::error(400, &format!("\"{key}\" must be a string")),
            }
        }
        let cli = cli_line(spec, &shown, Flags::default());
        let globals = self.globals();
        let mut started = None;
        let (envelope, code) = crate::cli::execute_with(
            spec,
            globals,
            false,
            (None, None, false, false, false),
            false,
            |ctx| {
                let attempt = crate::commands::connection::start(ctx, &params)?;
                let url = attempt.url.clone();
                let service = attempt.service.clone();
                started = Some(attempt);
                Ok(json!({ "authorize_url": url, "service": service }))
            },
        );
        let Some(attempt) = started else {
            return reply(&envelope, &cli, http_status(code));
        };
        let id = match random_hex() {
            Ok(id) => id,
            Err(e) => return Reply::error(500, &e.to_string()),
        };
        {
            let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
            attempts.push((id.clone(), json!({ "state": "pending" })));
            let excess = attempts.len().saturating_sub(MAX_ATTEMPTS);
            attempts.drain(..excess);
        }
        let attempts = Arc::clone(&self.attempts);
        let globals = self.globals();
        let attempt_id = id.clone();
        std::thread::spawn(move || {
            let outcome = match Context::new(globals) {
                Ok(mut ctx) => {
                    let result = attempt.complete(&mut ctx);
                    let mut diagnostics: Vec<Value> = ctx
                        .take_diagnostics()
                        .iter()
                        .map(|d| serde_json::to_value(d).unwrap_or_default())
                        .collect();
                    match result {
                        Ok(result) => json!({
                            "state": "done", "ok": true, "result": result,
                            "diagnostics": diagnostics,
                        }),
                        Err(e) => {
                            diagnostics
                                .push(serde_json::to_value(e.to_diagnostic()).unwrap_or_default());
                            json!({ "state": "done", "ok": false, "diagnostics": diagnostics })
                        }
                    }
                }
                Err(e) => json!({
                    "state": "done", "ok": false,
                    "diagnostics": [serde_json::to_value(e.to_diagnostic()).unwrap_or_default()],
                }),
            };
            let mut attempts = attempts.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = attempts.iter_mut().find(|(k, _)| *k == attempt_id) {
                entry.1 = outcome;
            }
        });
        let mut value = serde_json::to_value(&envelope).expect("envelope serializes");
        value["result"]["attempt"] = Value::from(id);
        value["cli"] = Value::from(cli);
        Reply::json(200, value)
    }

    fn attempt(&self, body: &Map<String, Value>) -> Reply {
        let id = body.get("id").and_then(Value::as_str).unwrap_or_default();
        let attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        match attempts.iter().find(|(k, _)| k == id) {
            Some((_, status)) => Reply::json(200, json!({ "ok": true, "result": status })),
            None => Reply::error(404, "unknown connection attempt"),
        }
    }

    fn globals(&self) -> Globals {
        Globals {
            config: Some(self.config_dir.clone()),
            format: Some(Format::Json),
            yes: false,
            dry_run: false,
            quiet: true,
            verbose: false,
            audit_actor: None,
            web_approval: false,
        }
    }
}

impl Ui {
    /// Consume a login token: the one printed at startup, or the one a second
    /// `muster ui` left in `ui-login-token` (fresh, single use).
    fn take_token(&mut self, given: &str) -> bool {
        if self
            .token
            .as_deref()
            .is_some_and(|token| constant_time_eq(token, given))
        {
            self.token = None;
            return true;
        }
        let path = self.api.state_dir.join(LOGIN_FILE);
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age <= HANDOFF_TTL);
        let matches = fresh
            && std::fs::read_to_string(&path)
                .is_ok_and(|saved| constant_time_eq(saved.trim(), given));
        if matches {
            let _ = std::fs::remove_file(&path);
        }
        matches
    }

    /// Keep the newest sessions on disk so tabs survive a restart.
    fn persist_sessions(&mut self) {
        if self.sessions.len() > MAX_SESSIONS {
            let excess = self.sessions.len() - MAX_SESSIONS;
            self.sessions.drain(..excess);
        }
        let _ = write_private(
            &self.api.state_dir.join(SESSIONS_FILE),
            &(self.sessions.join("\n") + "\n"),
        );
    }

    fn has_session(&self, request: &Request) -> bool {
        request
            .headers()
            .iter()
            .filter(|h| h.field.equiv("Cookie"))
            .flat_map(|h| h.value.as_str().split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .any(|(k, v)| k == COOKIE && self.sessions.iter().any(|s| constant_time_eq(s, v)))
    }

    /// Reject DNS-rebinding: the browser must be talking to us by loopback name.
    fn host_allowed(&self, request: &Request) -> bool {
        let allowed = [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ];
        let host = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("Host"))
            .map(|h| h.value.as_str().to_owned());
        let origin_ok = request
            .headers()
            .iter()
            .filter(|h| h.field.equiv("Origin"))
            .all(|h| {
                allowed
                    .iter()
                    .any(|a| h.value.as_str() == format!("http://{a}"))
            });
        origin_ok && host.is_some_and(|h| allowed.contains(&h))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Flags {
    confirm: bool,
    dry_run: bool,
}

/// JSON body → typed params in spec order, plus the confirm/dry-run flags.
/// Unknown keys and wrong types are usage errors (exit 2 → HTTP 400).
fn parse_params(
    spec: &CommandSpec,
    hidden: &[&str],
    body: Map<String, Value>,
) -> Result<(Vec<(String, Value)>, Flags), MusterError> {
    let mut flags = Flags::default();
    let mut given = Map::new();
    for (key, value) in body {
        match key.as_str() {
            CONFIRM => flags.confirm = as_bool(&value, &key)?,
            DRY_RUN | "dry-run" => flags.dry_run = as_bool(&value, &key)?,
            _ => {
                let canonical = key.replace('_', "-");
                // Secret params are filled out of band (`take_secret_input`), never here.
                let known = spec
                    .params
                    .iter()
                    .any(|p| p.name == canonical && p.kind != ParamKind::Secret);
                // `*-stdin` would read the server's own stdin, never a request.
                if !known || hidden.contains(&canonical.as_str()) || canonical.ends_with("-stdin") {
                    return Err(MusterError::Usage(format!(
                        "unknown parameter '{key}' for '{}'",
                        spec.name
                    )));
                }
                given.insert(canonical, value);
            }
        }
    }
    let mut params = Vec::new();
    for p in spec.params.iter().filter(|p| p.kind != ParamKind::Secret) {
        let Some(value) = given.remove(p.name) else {
            if p.required {
                return Err(MusterError::Usage(format!(
                    "missing required parameter '{}'",
                    p.name
                )));
            }
            continue;
        };
        let bad = || MusterError::Usage(format!("parameter '{}' must be a {:?}", p.name, p.kind));
        let value = match (p.kind, value) {
            (ParamKind::String, Value::String(s)) => Value::String(s),
            (ParamKind::String, Value::Bool(b)) => Value::String(b.to_string()),
            (ParamKind::Bool, v) => Value::Bool(as_bool(&v, p.name)?),
            (ParamKind::Int, Value::Number(n)) if n.is_i64() => Value::Number(n),
            (ParamKind::Int, Value::String(s)) => Value::from(s.parse::<i64>().map_err(|_| bad())?),
            (ParamKind::List, Value::String(s)) => Value::Array(vec![Value::String(s)]),
            (ParamKind::List, Value::Array(items)) if items.iter().all(Value::is_string) => {
                Value::Array(items)
            }
            _ => return Err(bad()),
        };
        params.push((p.name.to_owned(), value));
    }
    Ok((params, flags))
}

/// Pull a spec's secret input out of the request body into zeroizing storage
/// before anything else looks at the body. `Ok(None)` for specs without one.
/// Errors are plain 400 replies that never echo the body.
fn take_secret_input(
    spec: &CommandSpec,
    body: &mut Map<String, Value>,
) -> Result<Option<SecretValue>, Reply> {
    let Some(param) = spec.params.iter().find(|p| p.kind == ParamKind::Secret) else {
        return Ok(None);
    };
    let value = match body.remove(param.name) {
        Some(Value::String(value)) => SecretValue::new(value),
        _ => {
            return Err(Reply::error(
                400,
                &format!("{} must be a string", param.name),
            ))
        }
    };
    if body.get(CONFIRM).and_then(Value::as_bool) != Some(true) {
        return Err(Reply::error(400, "secret writes require confirm: true"));
    }
    // The panel's form sends `group` + `name`; the command takes `group/name`.
    if !body.contains_key("path") {
        if let Some(name) = body.remove("name") {
            let path = match (body.remove("group"), name) {
                (Some(Value::String(group)), Value::String(name)) => {
                    Value::String(format!("{group}/{name}"))
                }
                (None, name) => name,
                _ => return Err(Reply::error(400, "name and group must be strings")),
            };
            body.insert("path".into(), path);
        }
    }
    Ok(Some(value))
}

fn as_bool(value: &Value, key: &str) -> Result<bool, MusterError> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::String(s) if s == "true" => Ok(true),
        Value::String(s) if s == "false" => Ok(false),
        _ => Err(MusterError::Usage(format!("'{key}' must be true or false"))),
    }
}

/// The exact command line equivalent to an API call.
fn cli_line(spec: &CommandSpec, params: &[(String, Value)], flags: Flags) -> String {
    let mut words: Vec<String> = vec!["muster".into()];
    words.extend(spec.name.split('.').map(str::to_owned));
    for p in spec.params {
        let Some((_, value)) = params.iter().find(|(k, _)| k == p.name) else {
            continue;
        };
        let flag = format!("--{}", p.name);
        match value {
            Value::Bool(true) => words.push(flag),
            Value::Bool(false) => {}
            Value::Array(items) => {
                for item in items {
                    let text = scalar(item);
                    if text.starts_with('-') {
                        // `--args -y` reads `-y` as a flag: attach the value.
                        words.push(format!("{flag}={}", shell_quote(&text)));
                    } else {
                        words.push(flag.clone());
                        words.push(shell_quote(&text));
                    }
                }
            }
            other if p.positional => words.push(shell_quote(&scalar(other))),
            other => {
                words.push(flag);
                let mut text = scalar(other);
                // File bodies are shown abbreviated; the footer is a hint, not a transcript.
                if p.name == "content" && text.chars().count() > 80 {
                    text = text.chars().take(80).collect::<String>() + "…";
                }
                words.push(shell_quote(&text));
            }
        }
    }
    if flags.dry_run {
        words.push("--dry-run".into());
    }
    if flags.confirm {
        words.push("--yes".into());
    }
    words.join(" ")
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:@=+,%".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn reply(envelope: &Envelope, cli: &str, status: u16) -> Reply {
    let mut value = serde_json::to_value(envelope).expect("envelope serializes");
    value["cli"] = Value::from(cli);
    Reply::json(status, value)
}

fn envelope(
    command: &str,
    ok: bool,
    result: Value,
    diagnostics: Vec<crate::output::Diagnostic>,
    cli: &str,
    status: u16,
) -> Reply {
    reply(
        &Envelope::new(command, ok, result, diagnostics),
        cli,
        status,
    )
}

fn http_status(exit_code: i32) -> u16 {
    match exit_code {
        2 => 400,
        3 => 422,
        4 => 503,
        5 => 403,
        _ => 500,
    }
}

fn read_json(request: &mut Request, max: u64) -> Result<Map<String, Value>, Reply> {
    let json_type = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Content-Type"))
        .is_some_and(|h| h.value.as_str().starts_with("application/json"));
    if !json_type {
        return Err(Reply::error(415, "POST bodies must be application/json"));
    }
    let mut text = secrecy::zeroize::Zeroizing::new(Vec::new());
    request
        .as_reader()
        .take(max + 1)
        .read_to_end(&mut text)
        .map_err(|_| Reply::error(400, "unreadable body"))?;
    if text.len() as u64 > max {
        return Err(Reply::error(
            413,
            &format!("body exceeds {} KB", max / 1024),
        ));
    }
    if text.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(Reply::error(400, "the body must be a JSON object")),
    }
}

fn split_url(url: &str) -> (String, Vec<(String, String)>) {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let pairs = query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    (percent_decode(path), pairs)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => match bytes.get(i + 1..i + 3) {
                Some(h) if h.iter().all(u8::is_ascii_hexdigit) => {
                    let h = std::str::from_utf8(h).expect("hex digits are ASCII");
                    out.push(u8::from_str_radix(h, 16).expect("two hex digits"));
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("static header is valid")
}

/// 128 random bits as 32 lowercase hex characters, from the OS CSPRNG.
fn random_hex() -> Result<String, MusterError> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| MusterError::Operational(format!("cannot read OS randomness: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn has_agent_config(config_dir: &Path, manifest: &crate::manifest::Manifest) -> bool {
    if !manifest.mcp.is_empty()
        || !manifest.ai_providers.is_empty()
        || !manifest.profiles.is_empty()
    {
        return true;
    }
    let instructions_source = manifest
        .agents
        .as_ref()
        .and_then(|a| a.instructions.as_ref())
        .map(|i| i.source.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(crate::adapters::config::DEFAULT_INSTRUCTIONS_SOURCE);
    if config_dir.join(instructions_source).is_file() {
        return true;
    }
    manifest.agents.as_ref().is_some_and(|a| {
        !a.models.is_empty()
            || !a.packages.is_empty()
            || !a.ai_providers.is_empty()
            || !a.settings.is_empty()
            || !a.hooks.is_empty()
            || a.permissions.is_some()
            || a.subagents.is_some()
            || a.skills
                .as_ref()
                .is_some_and(|s| !s.remote.is_empty() || !s.customize.is_empty())
    })
}

fn sync_status_succeeded(state_dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(state_dir.join("sync-status.json")) else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("result").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|r| r == "ok")
}

/// Remove embedded credentials (passwords, tokens, query params) from a Git
/// remote URL before exposing it to the UI.
///
/// Handles Git remote-helper prefixes (`<helper>::<url>`) and all `scheme://`
/// URLs. SCP-like remotes (`[user@]host:path`) have no password syntax in Git
/// (everything after the first `:` is the repository path) and are kept intact.
fn scrub_remote_url(raw: &str) -> String {
    let url = raw.trim();
    // Git remote-helper syntax: `<helper>::<inner>` (e.g. `https::https://...`).
    if let Some((helper, inner)) = url.split_once("::") {
        if !helper.is_empty() && !helper.contains('/') && !helper.contains("://") {
            return format!("{helper}::{}", scrub_remote_url(inner));
        }
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let split_at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(split_at);
        let is_file = scheme.eq_ignore_ascii_case("file");
        let is_ssh = scheme.eq_ignore_ascii_case("ssh")
            || scheme.eq_ignore_ascii_case("git+ssh")
            || scheme.eq_ignore_ascii_case("ssh+git");
        // Drop query and fragment parameters on network remotes so `?token=...` never leaks.
        let clean_tail = if is_file {
            tail
        } else {
            tail.split(['?', '#']).next().unwrap_or("")
        };
        if let Some((userinfo, hostport)) = authority.rsplit_once('@') {
            if is_ssh {
                if let Some((user, _pass)) = userinfo.split_once(':') {
                    return if user.is_empty() {
                        format!("{scheme}://{hostport}{clean_tail}")
                    } else {
                        format!("{scheme}://{user}@{hostport}{clean_tail}")
                    };
                }
                return format!("{scheme}://{userinfo}@{hostport}{clean_tail}");
            }
            // For HTTP(S), FTP(S), and all other non-SSH schemes, drop userinfo completely
            // so PAT-as-username (`https://ghp_xxx@...`) or FTP credentials never leak.
            return format!("{scheme}://{hostport}{clean_tail}");
        }
        return format!("{scheme}://{authority}{clean_tail}");
    }
    url.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Queue `route` from the connection on `port`; what the loop answers now.
    fn push(queue: &Queue, route: &str, post: bool, port: u16, load: &str) -> Option<Work> {
        let route = ROUTES
            .iter()
            .find(|r| r.path == route && r.post == post)
            .unwrap();
        let work = Work::Command(Call {
            route,
            params: Vec::new(),
            flags: Flags::default(),
            secret: None,
        });
        let request = tiny_http::TestRequest::new()
            .with_remote_addr(([127, 0, 0, 1], port).into())
            .with_header(header(LOAD_HEADER, load))
            .into();
        let asker = Asker {
            request,
            cookie: None,
        };
        queue.push(work, asker).map(|(work, _)| work)
    }

    /// The next run: its route (or "reply") and how many requests it answers.
    fn run(queue: &Queue) -> (&'static str, usize) {
        let job = queue.next().unwrap();
        let route = match &job.work {
            Work::Command(call) => call.route.path,
            _ => "reply",
        };
        (route, job.askers.len())
    }

    fn drain(queue: &Queue) -> Vec<(&'static str, usize)> {
        let mut runs = Vec::new();
        while !queue.lock().jobs.is_empty() {
            runs.push(run(queue));
        }
        runs
    }

    #[test]
    fn waiting_reads_share_a_run_but_never_across_a_change() {
        let queue = Queue::default();
        push(&queue, "status", false, 1, "");
        push(&queue, "plan", false, 2, "");
        push(&queue, "status", false, 3, "");
        push(&queue, "sync", true, 4, "");
        push(&queue, "status", false, 5, "");
        push(&queue, "sync", true, 6, "");
        push(&queue, "sync", true, 7, "");
        push(&queue, "plan", false, 8, "");
        push(&queue, "plan", false, 9, "");
        assert_eq!(
            drain(&queue),
            [
                ("status", 2),
                ("plan", 1),
                ("sync", 1),
                ("status", 1),
                ("sync", 1),
                ("sync", 1),
                ("plan", 2),
            ]
        );
    }

    #[test]
    fn a_read_already_running_is_not_shared() {
        let queue = Queue::default();
        push(&queue, "status", false, 1, "");
        assert_eq!(run(&queue), ("status", 1));
        push(&queue, "status", false, 2, "");
        assert_eq!(drain(&queue), [("status", 1)]);
    }

    #[test]
    fn a_shared_run_never_answers_a_connection_out_of_order() {
        let queue = Queue::default();
        push(&queue, "status", false, 1, "");
        push(&queue, "plan", false, 2, "");
        // Connection 2 gets its plan first, so this one runs after it.
        push(&queue, "status", false, 2, "");
        assert_eq!(drain(&queue), [("status", 1), ("plan", 1), ("status", 1)]);
    }

    #[test]
    fn a_page_that_moves_on_drops_only_the_reads_it_left() {
        let queue = Queue::default();
        push(&queue, "doctor", false, 1, "a/1");
        push(&queue, "status", false, 2, "a/1");
        push(&queue, "status", false, 3, "b/1");
        push(&queue, "sync", true, 4, "a/1");
        push(&queue, "skills", false, 5, "");
        // Behind another request of its connection: it cannot be answered now.
        push(&queue, "effective", false, 5, "a/1");
        push(&queue, "plan", false, 6, "a/2");
        assert!(!queue.gone_past("a", 2));
        assert_eq!(
            drain(&queue),
            [
                ("status", 1),
                ("sync", 1),
                ("skills", 1),
                ("effective", 1),
                ("plan", 1),
            ]
        );
    }

    #[test]
    fn a_load_the_page_has_gone_past_is_known_and_the_memory_is_bounded() {
        let queue = Queue::default();
        assert!(!queue.gone_past("a", 2));
        assert!(queue.gone_past("a", 1));
        assert!(!queue.gone_past("a", 2), "the same load asks for more");
        assert!(!queue.gone_past("b", 1), "another page counts for itself");
        for page in 0..2 * MAX_PAGES {
            queue.gone_past(&page.to_string(), 1);
            queue.gone_past("a", 2);
        }
        assert_eq!(queue.lock().pages.len(), MAX_PAGES);
        assert!(queue.gone_past("a", 1), "a page in use is not forgotten");
    }

    #[test]
    fn commands_run_in_the_order_they_came() {
        let queue = Queue::default();
        assert!(queue.idle());
        // Connection 1 sends several at once: its later change keeps its place.
        let sent = [
            ("status", false, 1),
            ("profile/set", true, 1),
            ("status", false, 2),
            ("profile/rm", true, 3),
        ];
        for (route, post, port) in sent {
            assert!(push(&queue, route, post, port, "").is_none());
        }
        for (route, _, _) in sent {
            assert_eq!(run(&queue).0, route);
        }
        assert!(!queue.idle(), "the last one still runs");
    }

    #[test]
    fn a_quick_read_waits_only_for_its_own_connection() {
        let queue = Queue::default();
        assert!(push(&queue, "machines", false, 1, "").is_some(), "at once");
        assert!(push(&queue, "status", false, 1, "").is_none());
        assert!(push(&queue, "sync", true, 2, "").is_none());
        assert!(push(&queue, "machines", false, 1, "").is_none());
        assert!(push(&queue, "sync", true, 1, "").is_none());
        assert!(push(&queue, "agents", false, 1, "").is_none());
        assert!(push(&queue, "machines", false, 3, "").is_some(), "at once");
        let mut runs = Vec::new();
        for _ in 0..5 {
            runs.push(run(&queue).0);
        }
        assert_eq!(runs, ["status", "machines", "sync", "sync", "agents"]);
    }

    #[test]
    fn past_the_limit_a_read_is_refused_and_a_change_waits() {
        let queue = Queue::default();
        for _ in 0..MAX_WAITING {
            assert!(push(&queue, "status", false, 1, "").is_none());
        }
        let refused = push(&queue, "plan", false, 2, "").unwrap();
        assert!(matches!(refused, Work::Reply(reply) if reply.status == 503));
        // Behind its own connection the refusal waits for its turn too.
        assert!(push(&queue, "plan", false, 1, "").is_none());
        for _ in 0..MAX_WAITING {
            assert!(push(&queue, "sync", true, 3, "").is_none());
        }
        std::thread::scope(|scope| {
            let last = scope.spawn(|| push(&queue, "rollback", true, 4, "").is_none());
            for _ in 0..MAX_WAITING {
                assert_eq!(run(&queue).0, "status");
            }
            assert_eq!(run(&queue), ("reply", 1));
            for _ in 0..MAX_WAITING {
                assert_eq!(run(&queue).0, "sync");
            }
            assert_eq!(run(&queue).0, "rollback");
            assert!(last.join().unwrap());
        });
    }

    #[test]
    fn stopping_starts_nothing_that_waits() {
        let queue = Queue::default();
        push(&queue, "status", false, 1, "");
        push(&queue, "sync", true, 2, "");
        let _running = queue.next().unwrap();
        queue.stop();
        assert!(queue.next().is_none());
    }

    /// Why `execute_beside` may leave the guard out: apart from its crash
    /// recovery it does nothing for a quick route, whatever the repo holds.
    #[test]
    fn the_guard_does_nothing_for_a_quick_route() {
        let signed = [
            ("config", crate::fleet_state::STATE_FILE),
            ("state", crate::fleet_state::TRUST_FILE),
        ];
        // A repo from before signed fleet states, and one whose state is forged.
        for forged in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            for part in ["config", "state"] {
                std::fs::create_dir(dir.path().join(part)).unwrap();
            }
            let manifest = dir.path().join("config").join(crate::manifest::FILE_NAME);
            std::fs::write(&manifest, "version = 1\n").unwrap();
            for (part, file) in signed.iter().filter(|_| forged) {
                std::fs::write(dir.path().join(part).join(file), "forged").unwrap();
            }
            let files = || {
                let mut found = Vec::new();
                for part in ["config", "state"] {
                    for entry in std::fs::read_dir(dir.path().join(part)).unwrap() {
                        let path = entry.unwrap().path();
                        found.push((path.clone(), std::fs::read(path).unwrap()));
                    }
                }
                found.sort();
                found
            };
            let context = || {
                let mut ctx = Context::new(Globals::default()).unwrap();
                ctx.config_dir = dir.path().join("config");
                ctx.state_dir = dir.path().join("state");
                ctx
            };
            let before = files();
            for name in QUICK {
                let route = ROUTES.iter().find(|r| r.path == *name && !r.post).unwrap();
                let mut ctx = context();
                crate::trust::guard(&mut ctx, route.command, false).unwrap();
                assert!(ctx.diagnostics().is_empty(), "{name}");
                assert!(ctx.signed_snapshot.is_none(), "{name}");
                assert!(!ctx.governance_pending && !ctx.fleet_state_invalid);
                assert_eq!(files(), before, "{name}");
            }
            // The same repo does stop a command that the guard verifies.
            let status = crate::trust::guard(&mut context(), "status", false);
            assert_eq!(status.is_err(), forged);
        }
    }

    #[test]
    fn quick_routes_only_read_and_need_no_verified_fleet_state() {
        for name in QUICK {
            let route = ROUTES.iter().find(|r| r.path == *name && !r.post);
            let route = route.unwrap_or_else(|| panic!("{name} is not a GET route"));
            let spec = registry::find(route.command).unwrap();
            assert!(!spec.mutating, "{name} changes something");
            assert!(
                !crate::trust::SECURITY_CONSUMING.contains(&spec.name),
                "{name} must run behind the guard"
            );
        }
    }

    #[test]
    fn scrub_remote_url_strips_embedded_credentials() {
        assert_eq!(
            scrub_remote_url("https://user:s3cr3t@github.com/org/repo.git"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("https://ghp_secretToken123@github.com/org/repo.git"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("https://user:p@ss:word@github.com:443/org/repo.git?token=abc"),
            "https://github.com:443/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("https::https://user:pass@github.com/org/repo.git?token=secret"),
            "https::https://github.com/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("ftp://secret_user@files.example.com/fleet.git?auth=1"),
            "ftp://files.example.com/fleet.git"
        );
        assert_eq!(
            scrub_remote_url("ssh://git:pass:word@example.com/org/repo.git"),
            "ssh://git@example.com/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("ssh://git@example.com/org/repo.git"),
            "ssh://git@example.com/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("git+ssh://git@example.com/org/repo.git"),
            "git+ssh://git@example.com/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("ssh+git://git@example.invalid/org/repo.git"),
            "ssh+git://git@example.invalid/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("ssh+git://git:p@ss:word@example.invalid/org/repo.git?x=1"),
            "ssh+git://git@example.invalid/org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
        assert_eq!(
            scrub_remote_url("git@example.invalid:repo@release.git"),
            "git@example.invalid:repo@release.git"
        );
        assert_eq!(
            scrub_remote_url("example.invalid:repo@release:tag.git"),
            "example.invalid:repo@release:tag.git"
        );
        assert_eq!(
            scrub_remote_url("/tmp/fleet-remote.git"),
            "/tmp/fleet-remote.git"
        );
    }

    #[test]
    fn percent_decoding_handles_escapes_and_stray_percent() {
        assert_eq!(percent_decode("a%2Fb+c"), "a/b c");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn shell_quoting_keeps_plain_words_and_quotes_the_rest() {
        assert_eq!(shell_quote("native://app/api"), "native://app/api");
        assert_eq!(shell_quote("it's x"), r"'it'\''s x'");
    }

    #[test]
    fn cli_line_attaches_hyphen_leading_list_values_with_equals() {
        // `muster mcp-server add --args -y` would parse `-y` as a flag; the
        // CLI-equivalent line must use `--args=-y` for such values.
        let args = Value::Array(vec![Value::from("-y"), Value::from("server-name")]);
        let params = vec![("args".to_owned(), args)];
        let cli = cli_line(&crate::commands::mcp_server::ADD, &params, Flags::default());
        assert_eq!(cli, "muster mcp-server add --args=-y --args server-name");
    }
}
