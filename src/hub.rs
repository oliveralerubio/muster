//! Peer hub: the first machine of a fleet serves the fleet's Git history to
//! the machines it invites, so a second machine joins with one pasted line
//! and no Git hosting, account or SSH key.
//!
//! Every connection is a Noise `IK` channel (X25519, ChaCha20-Poly1305,
//! SHA-256). The joining machine knows the hub's static key from the invite
//! ticket, so nobody else can answer as the hub; the hub learns the joining
//! machine's static key in the handshake. A ticket carries a one-use secret
//! (never sent in clear, valid for an hour) that admits exactly one machine:
//! the hub writes and approves its enrollment request itself. Afterwards the
//! hub only serves Git to static keys it admitted whose machine is still in
//! the fleet, so `muster revoke` also closes the hub to that machine.
//!
//! Git reaches the hub through the remote helper `git-remote-muster` (this
//! same binary under that name), which relays `git upload-pack` /
//! `git receive-pack` over the channel. Signatures on the fleet state are
//! still verified on every pull exactly as with any other remote.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::errors::MusterError;
use crate::signing::{from_hex, to_hex};

const NOISE_PARAMS: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
const PROLOGUE: &[u8] = b"muster-hub/1";
/// Port the hub listens on unless it is taken (then any free port).
pub const DEFAULT_PORT: u16 = 47390;
/// Every invite ticket starts with this, so `join` tells it from a Git URL.
pub const TICKET_PREFIX: &str = "mj1";
const TICKET_VERSION: u8 = 1;
const TICKET_TTL: Duration = Duration::from_secs(3600);
/// Remote URL scheme of a fleet served by a hub.
pub const URL_SCHEME: &str = "muster://";
/// Name git looks up for `muster://` remotes.
pub const HELPER_NAME: &str = "git-remote-muster";
const TAG_LEN: usize = 16;
const MAX_FRAME: usize = 65535;
const MAX_PLAIN: usize = MAX_FRAME - TAG_LEN;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Concurrent connections a hub serves; more are closed at once.
const MAX_CONNECTIONS: usize = 32;

fn op(message: impl Into<String>) -> MusterError {
    MusterError::Operational(message.into())
}

fn io_err(path: &Path, e: std::io::Error) -> MusterError {
    op(format!("{}: {e}", path.display()))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random<const N: usize>() -> Result<[u8; N], MusterError> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).map_err(|e| op(format!("no randomness available: {e}")))?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Files

/// Hub-side files, all under `<state_dir>/hub` (0700).
pub struct HubPaths {
    pub dir: PathBuf,
}

impl HubPaths {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("hub"),
        }
    }
    /// Bare repository the fleet syncs through.
    pub fn repo(&self) -> PathBuf {
        self.dir.join("fleet.git")
    }
    fn key(&self) -> PathBuf {
        self.dir.join("key.json")
    }
    fn clients(&self) -> PathBuf {
        self.dir.join("clients.json")
    }
    fn tickets(&self) -> PathBuf {
        self.dir.join("tickets.json")
    }
    fn tickets_lock(&self) -> PathBuf {
        self.dir.join("tickets.lock")
    }
    fn listen(&self) -> PathBuf {
        self.dir.join("listen.json")
    }
    pub fn log(&self) -> PathBuf {
        self.dir.join("serve.log")
    }
    fn serve_lock(&self) -> PathBuf {
        self.dir.join("serve.lock")
    }
}

/// Joining-side files, under `<state_dir>/peer` (0700).
struct PeerPaths {
    dir: PathBuf,
}

impl PeerPaths {
    fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("peer"),
        }
    }
    fn key(&self) -> PathBuf {
        self.dir.join("key.json")
    }
    fn hub(&self) -> PathBuf {
        self.dir.join("hub.json")
    }
}

fn private_dir(dir: &Path) -> Result<(), MusterError> {
    crate::lock::create_private_dir(dir)?;
    crate::identity::restrict(dir, 0o700)
}

/// Writes `bytes` to `path` atomically with mode 0600.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), MusterError> {
    let tmp = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp).map_err(|e| io_err(&tmp, e))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| io_err(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| io_err(path, e))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, MusterError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| op(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(path, e)),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), MusterError> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| op(e.to_string()))?;
    write_private(path, &bytes)
}

/// An X25519 static key pair, stored as hex.
#[derive(Serialize, Deserialize, Clone)]
struct StaticKey {
    private: String,
    public: String,
}

impl StaticKey {
    fn generate() -> Result<Self, MusterError> {
        let keypair = snow::Builder::new(params())
            .generate_keypair()
            .map_err(|e| op(format!("cannot generate a key: {e}")))?;
        Ok(Self {
            private: to_hex(&keypair.private),
            public: to_hex(&keypair.public),
        })
    }

    fn load_or_create(dir: &Path, path: &Path) -> Result<Self, MusterError> {
        if let Some(key) = read_json::<StaticKey>(path)? {
            key.public_bytes()?;
            key.private_bytes()?;
            return Ok(key);
        }
        private_dir(dir)?;
        let key = Self::generate()?;
        write_json(path, &key)?;
        Ok(key)
    }

    fn private_bytes(&self) -> Result<Vec<u8>, MusterError> {
        from_hex(&self.private)
            .filter(|b| b.len() == 32)
            .ok_or_else(|| MusterError::Security("malformed hub key".into()))
    }

    fn public_bytes(&self) -> Result<[u8; 32], MusterError> {
        from_hex(&self.public)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .ok_or_else(|| MusterError::Security("malformed hub key".into()))
    }
}

fn params() -> snow::params::NoiseParams {
    NOISE_PARAMS.parse().expect("valid Noise parameters")
}

// ---------------------------------------------------------------------------
// Ticket

/// What a joining machine needs: where the hub is, its static key, and the
/// one-use secret that admits one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub hub_public: [u8; 32],
    pub secret: [u8; 16],
    pub addrs: Vec<SocketAddr>,
}

const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let value = BASE32.iter().position(|&b| b == c.to_ascii_lowercase())? as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

impl Ticket {
    pub fn encode(&self) -> String {
        let mut bytes = vec![TICKET_VERSION];
        bytes.extend_from_slice(&self.hub_public);
        bytes.extend_from_slice(&self.secret);
        let addrs: Vec<&SocketAddr> = self.addrs.iter().take(8).collect();
        bytes.push(addrs.len() as u8);
        for addr in addrs {
            match addr.ip() {
                IpAddr::V4(ip) => {
                    bytes.push(4);
                    bytes.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    bytes.push(6);
                    bytes.extend_from_slice(&ip.octets());
                }
            }
            bytes.extend_from_slice(&addr.port().to_be_bytes());
        }
        format!("{TICKET_PREFIX}{}", base32_encode(&bytes))
    }

    pub fn decode(text: &str) -> Result<Self, MusterError> {
        let bad = || {
            MusterError::Usage("this invite is incomplete or mistyped; copy the whole line with `MUSTER_INVITE=mj1...` again from the first machine".into())
        };
        let body = text.trim().strip_prefix(TICKET_PREFIX).ok_or_else(bad)?;
        let bytes = base32_decode(body).ok_or_else(bad)?;
        // version, key, secret, address count, one IPv4 address with its port
        if bytes.len() < 1 + 32 + 16 + 1 + 7 {
            return Err(bad());
        }
        let mut rest = bytes.as_slice();
        let mut take = |n: usize| -> Result<&[u8], MusterError> {
            if rest.len() < n {
                return Err(bad());
            }
            let (head, tail) = rest.split_at(n);
            rest = tail;
            Ok(head)
        };
        if take(1)?[0] != TICKET_VERSION {
            return Err(MusterError::Usage(
                "this invite comes from a newer Muster; update Muster on this machine".into(),
            ));
        }
        let hub_public: [u8; 32] = take(32)?.try_into().map_err(|_| bad())?;
        let secret: [u8; 16] = take(16)?.try_into().map_err(|_| bad())?;
        let count = take(1)?[0];
        let mut addrs = Vec::new();
        for _ in 0..count {
            let ip = match take(1)?[0] {
                4 => IpAddr::V4(Ipv4Addr::from(
                    <[u8; 4]>::try_from(take(4)?).map_err(|_| bad())?,
                )),
                6 => IpAddr::V6(Ipv6Addr::from(
                    <[u8; 16]>::try_from(take(16)?).map_err(|_| bad())?,
                )),
                _ => return Err(bad()),
            };
            let port = u16::from_be_bytes(take(2)?.try_into().map_err(|_| bad())?);
            addrs.push(SocketAddr::new(ip, port));
        }
        if addrs.is_empty() || !rest.is_empty() {
            return Err(bad());
        }
        Ok(Self {
            hub_public,
            secret,
            addrs,
        })
    }
}

/// Whether `text` looks like an invite ticket rather than a Git URL.
pub fn is_ticket(text: &str) -> bool {
    text.starts_with(TICKET_PREFIX) && !text.contains(['/', ':', '@', '.'])
}

#[derive(Serialize, Deserialize, Default)]
struct Tickets {
    /// SHA-256 of each outstanding secret -> expiry (Unix seconds).
    #[serde(default)]
    open: BTreeMap<String, u64>,
}

fn secret_hash(secret: &[u8]) -> String {
    to_hex(&Sha256::digest(secret))
}

/// Runs `f` on the ticket list under an exclusive file lock.
fn with_tickets<T>(
    paths: &HubPaths,
    f: impl FnOnce(&mut Tickets) -> Result<T, MusterError>,
) -> Result<T, MusterError> {
    private_dir(&paths.dir)?;
    let lock_path = paths.tickets_lock();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| io_err(&lock_path, e))?;
    lock.lock().map_err(|e| io_err(&lock_path, e))?;
    let mut tickets: Tickets = read_json(&paths.tickets())?.unwrap_or_default();
    let now = now_secs();
    tickets.open.retain(|_, expires| *expires > now);
    let result = f(&mut tickets)?;
    write_json(&paths.tickets(), &tickets)?;
    Ok(result)
}

/// The machines the hub admitted: static key (hex) -> machine name and age
/// recipient at admission.
#[derive(Serialize, Deserialize, Default)]
struct Clients {
    #[serde(default)]
    machines: BTreeMap<String, Client>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Client {
    name: String,
    recipient: String,
}

#[derive(Serialize, Deserialize)]
struct Listen {
    port: u16,
    #[serde(default)]
    pid: u32,
}

// ---------------------------------------------------------------------------
// Channel

fn write_frame(stream: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    let len = u16::try_from(data.len()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let mut frame = Vec::with_capacity(2 + data.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame)
}

fn read_frame(stream: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len)?;
    let mut data = vec![0u8; usize::from(u16::from_be_bytes(len))];
    stream.read_exact(&mut data)?;
    Ok(data)
}

/// Largest JSON message either side accepts.
const MAX_JSON: usize = 4 << 20;

/// Sending half of an established channel.
struct Sender {
    state: Arc<snow::StatelessTransportState>,
    stream: TcpStream,
    nonce: u64,
}

impl Sender {
    /// Sends `plain` (an empty message marks the end of a stream).
    fn send(&mut self, plain: &[u8]) -> Result<(), MusterError> {
        let mut chunks: Vec<&[u8]> = plain.chunks(MAX_PLAIN).collect();
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        let mut out = vec![0u8; MAX_FRAME];
        for chunk in chunks {
            let n = self
                .state
                .write_message(self.nonce, chunk, &mut out)
                .map_err(|e| op(format!("hub channel: {e}")))?;
            self.nonce += 1;
            write_frame(&mut self.stream, &out[..n])
                .map_err(|e| op(format!("hub connection lost: {e}")))?;
        }
        Ok(())
    }
}

/// Receiving half of an established channel.
struct Receiver {
    state: Arc<snow::StatelessTransportState>,
    stream: TcpStream,
    nonce: u64,
}

impl Receiver {
    fn recv(&mut self) -> Result<Vec<u8>, MusterError> {
        let frame =
            read_frame(&mut self.stream).map_err(|e| op(format!("hub connection lost: {e}")))?;
        let mut plain = vec![0u8; frame.len()];
        let n = self
            .state
            .read_message(self.nonce, &frame, &mut plain)
            .map_err(|_| {
                MusterError::Security("hub channel: a message failed authentication".into())
            })?;
        self.nonce += 1;
        plain.truncate(n);
        Ok(plain)
    }
}

struct Channel {
    tx: Sender,
    rx: Receiver,
}

impl Channel {
    fn new(state: snow::StatelessTransportState, stream: TcpStream) -> Result<Self, MusterError> {
        let state = Arc::new(state);
        let read = stream
            .try_clone()
            .map_err(|e| op(format!("hub connection: {e}")))?;
        Ok(Self {
            tx: Sender {
                state: state.clone(),
                stream,
                nonce: 0,
            },
            rx: Receiver {
                state,
                stream: read,
                nonce: 0,
            },
        })
    }

    /// A JSON message: its frames, then an empty frame.
    fn send_json(&mut self, value: &Value) -> Result<(), MusterError> {
        self.tx.send(value.to_string().as_bytes())?;
        self.tx.send(&[])
    }

    fn recv_json(&mut self) -> Result<Value, MusterError> {
        let mut bytes = Vec::new();
        loop {
            let part = self.rx.recv()?;
            if part.is_empty() {
                break;
            }
            bytes.extend_from_slice(&part);
            if bytes.len() > MAX_JSON {
                return Err(op("hub sent an oversized message"));
            }
        }
        serde_json::from_slice(&bytes).map_err(|_| op("hub sent a malformed message"))
    }
}

/// Opens a channel to the hub at `addr`, authenticating it by `hub_public`.
fn dial(
    addr: &SocketAddr,
    hub_public: &[u8; 32],
    local_private: &[u8],
) -> Result<Channel, MusterError> {
    let mut stream = TcpStream::connect_timeout(addr, CONNECT_TIMEOUT)
        .map_err(|e| op(format!("cannot reach the hub at {addr}: {e}")))?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| op(e.to_string()))?;
    let mut hs = snow::Builder::new(params())
        .prologue(PROLOGUE)
        .local_private_key(local_private)
        .remote_public_key(hub_public)
        .build_initiator()
        .map_err(|e| op(format!("hub handshake: {e}")))?;
    let mut buf = vec![0u8; MAX_FRAME];
    let n = hs
        .write_message(&[], &mut buf)
        .map_err(|e| op(format!("hub handshake: {e}")))?;
    write_frame(&mut stream, &buf[..n])
        .map_err(|e| op(format!("hub handshake with {addr}: {e}")))?;
    let reply =
        read_frame(&mut stream).map_err(|e| op(format!("hub handshake with {addr}: {e}")))?;
    hs.read_message(&reply, &mut buf).map_err(|_| {
        MusterError::Security(format!(
            "the machine at {addr} is not the hub this invite names (its key does not match)"
        ))
    })?;
    let state = hs
        .into_stateless_transport_mode()
        .map_err(|e| op(format!("hub handshake: {e}")))?;
    stream
        .set_read_timeout(Some(IDLE_TIMEOUT))
        .map_err(|e| op(e.to_string()))?;
    Channel::new(state, stream)
}

/// Sends `request` to the first reachable address and returns the address
/// that answered and the open channel (its reply already checked `ok`).
fn request(
    addrs: &[SocketAddr],
    hub_public: &[u8; 32],
    local_private: &[u8],
    request: &Value,
) -> Result<(SocketAddr, Channel, Value), MusterError> {
    let mut errors = Vec::new();
    for addr in addrs {
        let mut channel = match dial(addr, hub_public, local_private) {
            Ok(channel) => channel,
            Err(e @ MusterError::Security(_)) => return Err(e),
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };
        channel.send_json(request)?;
        let reply = channel.recv_json()?;
        if reply["ok"] != true {
            let message = reply["error"]
                .as_str()
                .unwrap_or("the hub refused the request");
            return Err(match reply["kind"].as_str() {
                Some("security") => MusterError::Security(message.to_string()),
                Some("usage") => MusterError::Usage(message.to_string()),
                _ => op(message.to_string()),
            });
        }
        return Ok((*addr, channel, reply));
    }
    Err(MusterError::Unavailable(format!(
        "cannot reach the first machine ({}); make sure it is on and on the same network, then retry",
        errors.join("; ")
    )))
}

// ---------------------------------------------------------------------------
// Hub side

/// Creates the hub's key and bare repository when missing; returns the repo.
pub fn prepare(state_dir: &Path) -> Result<PathBuf, MusterError> {
    let paths = HubPaths::new(state_dir);
    private_dir(&paths.dir)?;
    StaticKey::load_or_create(&paths.dir, &paths.key())?;
    let repo = paths.repo();
    if !repo.join("HEAD").exists() {
        let out = Command::new("git")
            .args(["init", "--quiet", "--bare", "--initial-branch=main"])
            .arg(&repo)
            .output()
            .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))?;
        if !out.status.success() {
            Command::new("git")
                .args(["init", "--quiet", "--bare"])
                .arg(&repo)
                .status()
                .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))?;
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["symbolic-ref", "HEAD", "refs/heads/main"])
                .status()
                .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))?;
        }
    }
    // Invited machines may add history, never rewrite or delete it.
    for (key, value) in [
        ("receive.denyNonFastForwards", "true"),
        ("receive.denyDeletes", "true"),
    ] {
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", key, value])
            .status()
            .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))?;
    }
    Ok(repo)
}

/// The port the running (or last) hub listens on.
fn listen_port(paths: &HubPaths) -> Option<u16> {
    read_json::<Listen>(&paths.listen())
        .ok()
        .flatten()
        .map(|l| l.port)
}

fn hub_answers(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        Duration::from_millis(300),
    )
    .is_ok()
}

/// Whether this machine runs a hub (it has one prepared).
pub fn is_hub(state_dir: &Path) -> bool {
    HubPaths::new(state_dir).repo().join("HEAD").exists()
}

/// Whether a `muster hub serve` process holds this machine's hub lock. An
/// open port alone proves nothing: another program may have taken it.
fn hub_serving(paths: &HubPaths) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.serve_lock())
    else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Starts `muster hub serve` in the background unless a hub already serves.
/// Returns the port it listens on.
pub fn ensure_running(config_dir: &Path, state_dir: &Path) -> Result<u16, MusterError> {
    let paths = HubPaths::new(state_dir);
    if hub_serving(&paths) {
        // A hub runs (maybe still starting): wait for it to answer.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(port) = listen_port(&paths).filter(|p| hub_answers(*p)) {
                return Ok(port);
            }
            if std::time::Instant::now() >= deadline {
                return Err(op(format!(
                    "the hub on this machine does not answer; see {}",
                    paths.log().display()
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // The saved port stays: the new hub binds it again, so machines that
    // joined keep reaching it.
    let previous_pid = read_json::<Listen>(&paths.listen())
        .ok()
        .flatten()
        .map(|l| l.pid);
    let exe =
        std::env::current_exe().map_err(|e| op(format!("cannot locate the muster binary: {e}")))?;
    let log_path = paths.log();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| io_err(&log_path, e))?;
    let log_err = log.try_clone().map_err(|e| io_err(&log_path, e))?;
    let mut command = Command::new(exe);
    command
        .arg("--config")
        .arg(config_dir)
        .args(["hub", "serve"])
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command
        .spawn()
        .map_err(|e| op(format!("cannot start the hub: {e}")))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        let current = read_json::<Listen>(&paths.listen()).ok().flatten();
        if let Some(listen) = current.filter(|l| Some(l.pid) != previous_pid) {
            if hub_serving(&paths) && hub_answers(listen.port) {
                return Ok(listen.port);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(op(format!(
        "the hub did not start; see {}",
        log_path.display()
    )))
}

fn bind(preferred: u16, saved: bool) -> Result<TcpListener, MusterError> {
    // A hub that served before keeps its port (joined machines know only
    // that one): wait for a previous process to release it.
    if saved {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            for host in [
                IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            ] {
                if let Ok(listener) = TcpListener::bind(SocketAddr::new(host, preferred)) {
                    return Ok(listener);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        eprintln!("muster hub: port {preferred} stays busy; machines that joined through it need a new invite");
    }
    let mut last = None;
    for port in [preferred, 0] {
        for host in [
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ] {
            match TcpListener::bind(SocketAddr::new(host, port)) {
                Ok(listener) => return Ok(listener),
                Err(e) => last = Some(e),
            }
        }
    }
    Err(op(format!(
        "the hub cannot listen: {}",
        last.map(|e| e.to_string()).unwrap_or_default()
    )))
}

/// What the hub does with an enrollment: write and approve the request
/// (`readmit = false`), or, for a machine whose key the hub already admitted
/// (`readmit = true`), only publish and describe the fleet again. Returns
/// `machine`, `signer`, `head` (the commit the hub serves), `approved` (the
/// code this machine approved itself, see `engine::global_approved`) and
/// `pushed`.
pub type Admit = dyn Fn(&Path, Value, bool) -> Result<Value, MusterError> + Send + Sync;

/// Serves the hub forever (`muster hub serve`).
pub fn serve(
    config_dir: PathBuf,
    state_dir: PathBuf,
    admit: Arc<Admit>,
) -> Result<(), MusterError> {
    let paths = Arc::new(HubPaths::new(&state_dir));
    prepare(&state_dir)?;
    // One hub per machine: tickets and admissions are never handled twice.
    let lock_path = paths.serve_lock();
    let serve_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| io_err(&lock_path, e))?;
    match serve_lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(op("another hub is already running on this machine"))
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(io_err(&lock_path, e)),
    }
    let key = StaticKey::load_or_create(&paths.dir, &paths.key())?;
    let saved = listen_port(&paths);
    // Until this hub listens, no record names a port: another program may
    // hold the old one meanwhile, and nothing must hand it out.
    let _ = std::fs::remove_file(paths.listen());
    let listener = bind(saved.unwrap_or(DEFAULT_PORT), saved.is_some())?;
    let port = listener.local_addr().map_err(|e| op(e.to_string()))?.port();
    write_json(
        &paths.listen(),
        &Listen {
            port,
            pid: std::process::id(),
        },
    )?;
    eprintln!("muster hub: listening on port {port}");
    let private = Arc::new(key.private_bytes()?);
    let enroll_gate = Arc::new(Mutex::new(()));
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let config_dir = Arc::new(config_dir);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if active.load(std::sync::atomic::Ordering::SeqCst) >= MAX_CONNECTIONS {
            continue;
        }
        active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (paths, private, gate, active, config_dir, admit) = (
            paths.clone(),
            private.clone(),
            enroll_gate.clone(),
            active.clone(),
            config_dir.clone(),
            admit.clone(),
        );
        std::thread::spawn(move || {
            let peer = stream.peer_addr().ok();
            if let Err(e) = handle(stream, &paths, &private, &gate, &config_dir, &*admit) {
                if !matches!(e, MusterError::Operational(ref m) if m.starts_with("hub connection lost"))
                {
                    eprintln!(
                        "muster hub: {}: {e}",
                        peer.map(|p| p.to_string()).unwrap_or_default()
                    );
                }
            }
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        });
    }
    Ok(())
}

fn error_reply(e: &MusterError) -> Value {
    let kind = match e {
        MusterError::Security(_) => "security",
        MusterError::Usage(_) => "usage",
        _ => "operational",
    };
    json!({"ok": false, "kind": kind, "error": e.to_string()})
}

fn handle(
    stream: TcpStream,
    paths: &HubPaths,
    private: &[u8],
    gate: &Mutex<()>,
    config_dir: &Path,
    admit: &Admit,
) -> Result<(), MusterError> {
    let mut stream = stream;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| op(e.to_string()))?;
    let mut hs = snow::Builder::new(params())
        .prologue(PROLOGUE)
        .local_private_key(private)
        .build_responder()
        .map_err(|e| op(format!("hub handshake: {e}")))?;
    let mut buf = vec![0u8; MAX_FRAME];
    let first = read_frame(&mut stream).map_err(|e| op(format!("hub connection lost: {e}")))?;
    hs.read_message(&first, &mut buf).map_err(|_| {
        MusterError::Security("handshake from a client that does not know this hub's key".into())
    })?;
    let n = hs
        .write_message(&[], &mut buf)
        .map_err(|e| op(format!("hub handshake: {e}")))?;
    write_frame(&mut stream, &buf[..n]).map_err(|e| op(format!("hub connection lost: {e}")))?;
    let client = to_hex(
        hs.get_remote_static()
            .ok_or_else(|| MusterError::Security("client sent no static key".into()))?,
    );
    let state = hs
        .into_stateless_transport_mode()
        .map_err(|e| op(format!("hub handshake: {e}")))?;
    let mut channel = Channel::new(state, stream)?;
    let request = channel.recv_json()?;
    channel
        .rx
        .stream
        .set_read_timeout(Some(IDLE_TIMEOUT))
        .map_err(|e| op(e.to_string()))?;
    match request["op"].as_str() {
        Some("enroll") => {
            let reply = {
                let _one_at_a_time = gate.lock().unwrap_or_else(|p| p.into_inner());
                enroll(paths, config_dir, &client, &request, admit)
            };
            let reply = reply.unwrap_or_else(|e| {
                eprintln!("muster hub: enrollment refused: {e}");
                error_reply(&e)
            });
            channel.send_json(&reply)
        }
        Some("connect") => {
            let service = request["service"].as_str().unwrap_or_default();
            let sub = match service {
                "git-upload-pack" => "upload-pack",
                "git-receive-pack" => "receive-pack",
                _ => {
                    return channel.send_json(&error_reply(&MusterError::Usage(format!(
                        "unsupported service '{service}'"
                    ))))
                }
            };
            if let Err(e) = authorize(paths, config_dir, &client) {
                return channel.send_json(&error_reply(&e));
            }
            channel.send_json(&json!({"ok": true}))?;
            let pushed = relay_child(channel, sub, &paths.repo())?;
            if pushed {
                sync_after_push(config_dir);
            }
            Ok(())
        }
        _ => channel.send_json(&error_reply(&MusterError::Usage("unknown request".into()))),
    }
}

/// A static key the hub admitted whose machine is still in the fleet with
/// the same age key.
fn authorize(paths: &HubPaths, config_dir: &Path, client: &str) -> Result<(), MusterError> {
    let clients: Clients = read_json(&paths.clients())?.unwrap_or_default();
    let entry = clients.machines.get(client).ok_or_else(|| {
        MusterError::Security(
            "this machine was not admitted by the hub; ask for a new invite".into(),
        )
    })?;
    let manifest = crate::manifest::Manifest::load(config_dir)?;
    let current = manifest
        .machines
        .get(&entry.name)
        .is_some_and(|m| m.recipient == entry.recipient)
        && !manifest.revoked_recipients.contains(&entry.recipient);
    if !current {
        return Err(MusterError::Security(format!(
            "machine '{}' is no longer in the fleet",
            entry.name
        )));
    }
    Ok(())
}

fn enroll(
    paths: &HubPaths,
    config_dir: &Path,
    client: &str,
    request: &Value,
    admit: &Admit,
) -> Result<Value, MusterError> {
    let recipient = request["request"]["recipient"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let clients: Clients = read_json(&paths.clients())?.unwrap_or_default();
    // The same machine again (its reply was lost, or the hub could not
    // publish): describe the fleet again, no ticket needed.
    if let Some(entry) = clients.machines.get(client) {
        if entry.recipient != recipient {
            return Err(MusterError::Security(
                "this hub key already belongs to another machine of the fleet".into(),
            ));
        }
        authorize(paths, config_dir, client)?;
        let info = admit(config_dir, request["request"].clone(), true)?;
        return reply(info);
    }
    let secret = request["ticket"]
        .as_str()
        .and_then(from_hex)
        .filter(|s| s.len() == 16)
        .ok_or_else(|| MusterError::Security("invalid invite".into()))?;
    let hash = secret_hash(&secret);
    // Reserve the ticket: removed now under the file lock, put back only if
    // nothing was approved.
    let expires = with_tickets(paths, |t| Ok(t.open.remove(&hash)))?.ok_or_else(|| {
        MusterError::Security(
            "this invite was already used or has expired; run `muster hub invite` on the first \
             machine for a new one"
                .into(),
        )
    })?;
    let info = match admit(config_dir, request["request"].clone(), false) {
        Ok(info) => info,
        Err(e) => {
            with_tickets(paths, |t| {
                t.open.insert(hash.clone(), expires);
                Ok(())
            })?;
            return Err(e);
        }
    };
    let name = info["machine"].as_str().unwrap_or_default().to_string();
    let mut clients: Clients = read_json(&paths.clients())?.unwrap_or_default();
    clients.machines.insert(
        client.to_string(),
        Client {
            name: name.clone(),
            recipient,
        },
    );
    write_json(&paths.clients(), &clients)?;
    eprintln!("muster hub: admitted machine '{name}'");
    reply(info)
}

fn reply(info: Value) -> Result<Value, MusterError> {
    if info["pushed"] != true {
        return Err(op(
            "the hub approved this machine but could not publish the approval yet; run the same \
             command again",
        ));
    }
    Ok(json!({
        "ok": true,
        "machine": info["machine"],
        "signer": info["signer"],
        "head": info["head"],
        "approved": info["approved"],
    }))
}

/// Runs `git <sub> <repo>` and relays its stdin/stdout over the channel.
/// Returns whether a `receive-pack` finished successfully.
fn relay_child(channel: Channel, sub: &str, repo: &Path) -> Result<bool, MusterError> {
    let mut child = Command::new("git")
        .arg(sub)
        .arg(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| MusterError::Unavailable(format!("cannot run git: {e}")))?;
    let Channel { mut tx, mut rx } = channel;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let inbound = std::thread::spawn(move || {
        while let Ok(data) = rx.recv() {
            if data.is_empty() || stdin.write_all(&data).is_err() {
                break;
            }
        }
    });
    let mut buf = vec![0u8; MAX_PLAIN];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = tx.send(&[]);
    let status = child.wait().map_err(|e| op(e.to_string()))?;
    let _ = tx.stream.shutdown(std::net::Shutdown::Both);
    let _ = inbound.join();
    Ok(sub == "receive-pack" && status.success())
}

/// After another machine pushed, bring this machine's own config up to date.
/// A sync that finds another muster command running skips; it is tried
/// again until it runs, so the push is never left unapplied here.
fn sync_after_push(config_dir: &Path) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let config_dir = config_dir.to_path_buf();
    std::thread::spawn(move || {
        for _ in 0..120 {
            let output = Command::new(&exe)
                .arg("--config")
                .arg(&config_dir)
                .args(["--quiet", "--format", "json", "sync"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            let skipped = output.is_ok_and(|o| {
                serde_json::from_slice::<Value>(&o.stdout)
                    .is_ok_and(|v| v["result"]["skipped"] == "locked")
            });
            if !skipped {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// Addresses other machines can try, best first.
fn candidate_addrs(port: u16) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    if let Ok(list) = std::env::var("MUSTER_HUB_ADDRS") {
        for item in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(addr) = item.parse::<SocketAddr>() {
                addrs.push(addr);
            } else if let Ok(ip) = item.parse::<IpAddr>() {
                addrs.push(SocketAddr::new(ip, port));
            }
        }
    }
    let probes: [(&str, &str); 2] = [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")];
    for (local, remote) in probes {
        let ip = UdpSocket::bind(local)
            .and_then(|s| s.connect(remote).map(|()| s))
            .and_then(|s| s.local_addr())
            .map(|a| a.ip());
        if let Ok(ip) = ip {
            if !ip.is_unspecified() && !ip.is_loopback() {
                addrs.push(SocketAddr::new(ip, port));
            }
        }
    }
    addrs.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let mut seen = std::collections::HashSet::new();
    addrs.retain(|a| seen.insert(*a));
    addrs
}

/// Issues a one-use ticket for the running hub on `port`.
pub fn issue_ticket(state_dir: &Path, port: u16) -> Result<(Ticket, u64), MusterError> {
    let paths = HubPaths::new(state_dir);
    let key = StaticKey::load_or_create(&paths.dir, &paths.key())?;
    let secret = random::<16>()?;
    let expires = now_secs() + TICKET_TTL.as_secs();
    with_tickets(&paths, |t| {
        t.open.insert(secret_hash(&secret), expires);
        Ok(())
    })?;
    Ok((
        Ticket {
            hub_public: key.public_bytes()?,
            secret,
            addrs: candidate_addrs(port),
        },
        expires,
    ))
}

// ---------------------------------------------------------------------------
// Joining side

/// Whether this machine already enrolled through the hub `ticket` names (a
/// join that stopped after the hub admitted it): running it again resumes.
pub fn joined_through(state_dir: &Path, ticket: &Ticket) -> bool {
    read_json::<PeerHub>(&PeerPaths::new(state_dir).hub())
        .ok()
        .flatten()
        .is_some_and(|hub| hub.public == to_hex(&ticket.hub_public))
}

#[derive(Serialize, Deserialize)]
struct PeerHub {
    public: String,
    addrs: Vec<SocketAddr>,
}

/// What a successful enrollment through a ticket returned.
pub struct Admitted {
    pub url: String,
    pub machine: String,
    pub signer: String,
    /// Commit the hub served when it admitted this machine.
    pub head: String,
    /// The code the hub's own machine approved itself.
    pub approved: crate::engine::ApprovalDigests,
}

/// Sends this machine's enrollment request to the hub named by `ticket`.
/// On success the hub has approved it; the remote URL to sync through, the
/// final machine name and the fleet signer to pin are returned.
pub fn enroll_with_ticket(
    state_dir: &Path,
    ticket: &Ticket,
    enrollment: Value,
) -> Result<Admitted, MusterError> {
    let peer = PeerPaths::new(state_dir);
    let key = StaticKey::load_or_create(&peer.dir, &peer.key())?;
    // Saved first: a join interrupted after the hub admitted this machine
    // can always reach the hub again.
    write_json(
        &peer.hub(),
        &PeerHub {
            public: to_hex(&ticket.hub_public),
            addrs: ticket.addrs.clone(),
        },
    )?;
    let (addr, _channel, reply) = request(
        &ticket.addrs,
        &ticket.hub_public,
        &key.private_bytes()?,
        &json!({"op": "enroll", "ticket": to_hex(&ticket.secret), "request": enrollment}),
    )?;
    let mut addrs = vec![addr];
    addrs.extend(ticket.addrs.iter().filter(|a| **a != addr));
    write_json(
        &peer.hub(),
        &PeerHub {
            public: to_hex(&ticket.hub_public),
            addrs,
        },
    )?;
    let machine = reply["machine"].as_str().unwrap_or_default().to_string();
    let signer = reply["signer"].as_str().unwrap_or_default().to_string();
    if machine.is_empty() || !signer.starts_with("musterpk1") {
        return Err(op("the hub sent an incomplete answer"));
    }
    Ok(Admitted {
        url: format!("{URL_SCHEME}{addr}"),
        machine,
        signer,
        head: reply["head"].as_str().unwrap_or_default().to_string(),
        approved: serde_json::from_value(reply["approved"].clone()).unwrap_or_default(),
    })
}

/// Makes `git-remote-muster` resolvable by the git processes Muster starts:
/// a link to this binary in `<state_dir>/bin`, which is put first on PATH.
pub fn install_helper(state_dir: &Path) -> Result<(), MusterError> {
    let bin = state_dir.join("bin");
    private_dir(&bin)?;
    let exe =
        std::env::current_exe().map_err(|e| op(format!("cannot locate the muster binary: {e}")))?;
    let link = bin.join(HELPER_NAME);
    if std::fs::read_link(&link).ok().as_deref() != Some(exe.as_path()) {
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&exe, &link).map_err(|e| io_err(&link, e))?;
        #[cfg(not(unix))]
        std::fs::copy(&exe, &link).map_err(|e| io_err(&link, e))?;
    }
    prepend_path(&bin);
    Ok(())
}

/// Puts `dir` first on this process's PATH (inherited by the git it runs).
fn prepend_path(dir: &Path) {
    let current = std::env::var_os("PATH").unwrap_or_default();
    if std::env::split_paths(&current).any(|p| p == dir) {
        return;
    }
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(std::env::split_paths(&current));
    if let Ok(joined) = std::env::join_paths(paths) {
        std::env::set_var("PATH", joined);
    }
}

/// At startup: a machine that syncs through a hub keeps its helper usable.
pub fn activate_helper() {
    let Ok(state_dir) = crate::context::default_state_dir() else {
        return;
    };
    if PeerPaths::new(&state_dir).hub().exists() {
        let _ = install_helper(&state_dir);
    }
}

/// `git-remote-muster <remote> <url>`: the Git remote helper. Speaks the
/// `connect` capability and relays the Git protocol over the hub channel.
pub fn remote_helper(args: &[OsString]) -> i32 {
    match helper(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("muster: {e}");
            128
        }
    }
}

fn helper(args: &[OsString]) -> Result<(), MusterError> {
    let url = args
        .get(2)
        .or_else(|| args.get(1))
        .map(|u| u.to_string_lossy().into_owned())
        .unwrap_or_default();
    let state_dir = crate::context::default_state_dir()?;
    let peer = PeerPaths::new(&state_dir);
    let hub: PeerHub = read_json(&peer.hub())?.ok_or_else(|| {
        MusterError::Usage("this machine did not join through an invite (no hub configured)".into())
    })?;
    let key = StaticKey::load_or_create(&peer.dir, &peer.key())?;
    let hub_public: [u8; 32] = from_hex(&hub.public)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| MusterError::Security("malformed hub key".into()))?;
    let mut addrs: Vec<SocketAddr> = url
        .strip_prefix(URL_SCHEME)
        .and_then(|a| a.trim_end_matches('/').parse().ok())
        .into_iter()
        .collect();
    addrs.extend(
        hub.addrs
            .iter()
            .filter(|a| !addrs.contains(a))
            .copied()
            .collect::<Vec<_>>(),
    );

    let mut input = BufReader::new(std::io::stdin());
    let mut output = std::io::stdout();
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).map_err(|e| op(e.to_string()))? == 0 {
            return Ok(());
        }
        let line = line.trim_end();
        if line.is_empty() {
            return Ok(());
        }
        if line == "capabilities" {
            output
                .write_all(b"connect\n\n")
                .and_then(|()| output.flush())
                .map_err(|e| op(e.to_string()))?;
        } else if let Some(service) = line.strip_prefix("connect ") {
            let (_, channel, _) = request(
                &addrs,
                &hub_public,
                &key.private_bytes()?,
                &json!({"op": "connect", "service": service}),
            )?;
            output
                .write_all(b"\n")
                .and_then(|()| output.flush())
                .map_err(|e| op(e.to_string()))?;
            relay_stdio(channel, input, output);
            return Ok(());
        } else {
            return Err(op(format!("unsupported remote helper command '{line}'")));
        }
    }
}

fn relay_stdio(channel: Channel, mut input: impl Read + Send + 'static, mut output: impl Write) {
    let Channel { mut tx, mut rx } = channel;
    std::thread::spawn(move || {
        let mut buf = vec![0u8; MAX_PLAIN];
        loop {
            match input.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(&[]);
                    break;
                }
                Ok(n) => {
                    if tx.send(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    });
    while let Ok(data) = rx.recv() {
        if data.is_empty()
            || output
                .write_all(&data)
                .and_then(|()| output.flush())
                .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_round_trips() {
        for len in 0..40 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base32_decode(&base32_encode(&bytes)).unwrap(), bytes);
        }
    }

    #[test]
    fn ticket_round_trips_and_rejects_damage() {
        let ticket = Ticket {
            hub_public: [7; 32],
            secret: [9; 16],
            addrs: vec![
                "10.0.0.5:47390".parse().unwrap(),
                "[fe80::1]:1234".parse().unwrap(),
            ],
        };
        let text = ticket.encode();
        assert!(is_ticket(&text));
        assert_eq!(Ticket::decode(&text).unwrap(), ticket);
        assert!(Ticket::decode(&text[..text.len() - 3]).is_err());
        assert!(Ticket::decode("mj1").is_err());
        assert!(!is_ticket("https://example.com/fleet.git"));
        assert!(!is_ticket("git@github.com:me/fleet.git"));
    }

    #[test]
    fn channel_round_trips_and_pins_the_hub_key() {
        let hub = StaticKey::generate().unwrap();
        let client = StaticKey::generate().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hub_private = hub.private_bytes().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hs = snow::Builder::new(params())
                .prologue(PROLOGUE)
                .local_private_key(&hub_private)
                .build_responder()
                .unwrap();
            let mut buf = vec![0u8; MAX_FRAME];
            let first = read_frame(&mut stream).unwrap();
            hs.read_message(&first, &mut buf).unwrap();
            let n = hs.write_message(&[], &mut buf).unwrap();
            write_frame(&mut stream, &buf[..n]).unwrap();
            let remote = to_hex(hs.get_remote_static().unwrap());
            let mut channel =
                Channel::new(hs.into_stateless_transport_mode().unwrap(), stream).unwrap();
            let big = channel.rx.recv().unwrap();
            let mut total = big.len();
            while total < 200_000 {
                total += channel.rx.recv().unwrap().len();
            }
            // A reply larger than one frame arrives whole.
            channel
                .send_json(&json!({"ok": true, "got": total, "pad": "x".repeat(150_000)}))
                .unwrap();
            remote
        });
        let mut channel = dial(
            &addr,
            &hub.public_bytes().unwrap(),
            &client.private_bytes().unwrap(),
        )
        .unwrap();
        channel.tx.send(&vec![1u8; 200_000]).unwrap();
        let reply = channel.recv_json().unwrap();
        assert_eq!(reply["got"], 200_000);
        assert_eq!(reply["pad"].as_str().unwrap().len(), 150_000);
        assert_eq!(server.join().unwrap(), client.public);

        // A client that expects another hub key refuses this one.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hub_private = hub.private_bytes().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hs = snow::Builder::new(params())
                .prologue(PROLOGUE)
                .local_private_key(&hub_private)
                .build_responder()
                .unwrap();
            let mut buf = vec![0u8; MAX_FRAME];
            if let Ok(first) = read_frame(&mut stream) {
                if hs.read_message(&first, &mut buf).is_ok() {
                    let n = hs.write_message(&[], &mut buf).unwrap();
                    let _ = write_frame(&mut stream, &buf[..n]);
                }
            }
        });
        let other = StaticKey::generate().unwrap();
        let result = dial(
            &addr,
            &other.public_bytes().unwrap(),
            &client.private_bytes().unwrap(),
        );
        assert!(result.is_err());
    }
}
