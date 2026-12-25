//! A Cloud publication uploads only the commits after the accepted base, so
//! its size follows the change and not the length of the fleet history.
//! Real `muster` binary against a local stand-in for the service that keeps
//! what it receives in a bare Git repository.
use crate::support;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::MusterEnv;

/// What the service does with a publication.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Fetch the bundle into the repository, like the real service.
    Store,
    /// Close the connection without an answer once the upload is read.
    Drop,
    /// Refuse every bundle for its prerequisites, complete ones included.
    RefuseAll,
}

/// One received publication.
#[derive(Clone)]
struct Upload {
    key: String,
    base: String,
    body: Vec<u8>,
    prerequisites: Vec<String>,
}

struct Service {
    endpoint: String,
    repo: PathBuf,
    mode: Arc<Mutex<Mode>>,
    uploads: Arc<Mutex<Vec<Upload>>>,
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap()
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The lines of a bundle's text header (it ends at the first empty line).
fn bundle_header(body: &[u8]) -> Vec<String> {
    let end = body.windows(2).position(|w| w == b"\n\n").unwrap();
    String::from_utf8_lossy(&body[..end])
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The commits a bundle needs its receiver to hold.
fn prerequisites(body: &[u8]) -> Vec<String> {
    bundle_header(body)
        .iter()
        .filter_map(|l| l.strip_prefix('-'))
        .map(|l| l.split(' ').next().unwrap().to_owned())
        .collect()
}

/// An empty repository for the service. Without automatic maintenance: Git
/// runs it detached after a fetch, still writing while a test removes this.
fn init_store(repo: &Path) {
    std::fs::create_dir(repo).unwrap();
    git_ok(repo, &["init", "--quiet", "--bare"]);
    git_ok(repo, &["config", "maintenance.auto", "false"]);
}

fn store(repo: &Path, base: &str, body: &[u8]) -> (u16, String) {
    // The protocol: a bundle may require the base revision and nothing else.
    if prerequisites(body).iter().any(|p| p != base) {
        return (422, refusal("bad_bundle"));
    }
    let file = repo.join("upload.bundle");
    std::fs::write(&file, body).unwrap();
    let file = file.to_str().unwrap();
    if !git(repo, &["bundle", "verify", "--quiet", file])
        .status
        .success()
    {
        return (422, refusal("missing_prerequisites"));
    }
    git_ok(
        repo,
        &["fetch", "--quiet", file, "refs/heads/main:refs/heads/main"],
    );
    let head = git_ok(repo, &["rev-parse", "refs/heads/main"]);
    (200, format!(r#"{{"revision":"{head}","epoch":1}}"#))
}

fn refusal(reason: &str) -> String {
    format!(
        r#"{{"error":{{"code":"invalid_history","message":"m","details":{{"reason":"{reason}"}}}},"request_id":"r"}}"#
    )
}

impl Service {
    fn start(root: &Path) -> Self {
        let repo = root.join("service.git");
        init_store(&repo);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let service = Self {
            endpoint: format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port()),
            repo: repo.clone(),
            mode: Arc::new(Mutex::new(Mode::Store)),
            uploads: Arc::default(),
        };
        let (mode, uploads) = (Arc::clone(&service.mode), Arc::clone(&service.uploads));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                let mut read = |buf: &mut Vec<u8>| match stream.read(&mut chunk) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => panic!("request cut short"),
                };
                let end = loop {
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    read(&mut buf);
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let header = |name: &str| {
                    head.lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, value)| value.trim().to_owned())
                        .unwrap_or_default()
                };
                let length: usize = header("content-length").parse().unwrap_or(0);
                while buf.len() < end + length {
                    read(&mut buf);
                }
                let (status, reply) = if head.starts_with("POST") && head.contains("/sync ") {
                    let body = buf[end..].to_vec();
                    uploads.lock().unwrap().push(Upload {
                        key: header("idempotency-key"),
                        base: header("x-muster-base-revision"),
                        prerequisites: prerequisites(&body),
                        body: body.clone(),
                    });
                    let mode = *mode.lock().unwrap();
                    match mode {
                        Mode::Store => store(&repo, &header("x-muster-base-revision"), &body),
                        Mode::RefuseAll => (422, refusal("missing_prerequisites")),
                        Mode::Drop => continue,
                    }
                } else {
                    (404, "{}".into())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        service
    }

    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    /// The publications received since the last call.
    fn take(&self) -> Vec<Upload> {
        std::mem::take(&mut *self.uploads.lock().unwrap())
    }

    fn head(&self) -> String {
        git_ok(&self.repo, &["rev-parse", "refs/heads/main"])
    }
}

fn cloud_dir(env: &MusterEnv) -> PathBuf {
    env.path().join(".local/state/muster/cloud")
}

/// A machine linked to a fresh service, with nothing published yet.
fn linked() -> (MusterEnv, Service) {
    let env = MusterEnv::new();
    let service = Service::start(&env.path());
    let init = env
        .run(&["--yes", "init", "--machine", "laptop"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let cloud = cloud_dir(&env);
    std::fs::create_dir_all(&cloud).unwrap();
    std::fs::write(
        cloud.join("link.json"),
        format!(
            r#"{{"endpoint":"{}","workspace":"ws-1","device":"dev-1","token":"mcd_test_token"}}"#,
            service.endpoint
        ),
    )
    .unwrap();
    (env, service)
}

/// Commits `bytes` of data that does not compress as `name`.
fn commit(env: &MusterEnv, name: &str, bytes: usize) {
    let mut state = name.bytes().fold(0x9e37_79b9_7f4a_7c15_u64, |s, b| {
        s.rotate_left(7) ^ u64::from(b)
    });
    let data: Vec<u8> = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()[3]
    })
    .take(bytes)
    .collect();
    let config = env.config_dir();
    std::fs::write(config.join(name), data).unwrap();
    git_ok(&config, &["add", name]);
    git_ok(&config, &["commit", "--quiet", "-m", name]);
}

fn head(env: &MusterEnv) -> String {
    git_ok(&env.config_dir(), &["rev-parse", "HEAD"])
}

fn push(env: &MusterEnv) -> std::process::Output {
    env.run(&["--yes", "sync", "--push"]).output().unwrap()
}

fn push_ok(env: &MusterEnv) {
    let out = push(env);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn an_upload_follows_the_change_and_not_the_history() {
    let (env, service) = linked();
    commit(&env, "history-0.bin", 200_000);
    push_ok(&env);
    let first = service.take();
    assert_eq!(first[0].base, "none");
    assert!(
        first[0].prerequisites.is_empty(),
        "a first publication is self-contained"
    );
    assert!(first[0].body.len() > 200_000);

    let mut sizes = Vec::new();
    for round in 1..=3 {
        // The history grows by 200 KB between two equally small edits.
        commit(&env, &format!("history-{round}.bin"), 200_000);
        push_ok(&env);
        service.take();
        let base = service.head();
        commit(&env, &format!("edit-{round}.txt"), 20);
        push_ok(&env);
        let uploads = service.take();
        assert_eq!(uploads[0].base, base);
        assert_eq!(uploads[0].prerequisites, [base]);
        sizes.extend(uploads.iter().map(|u| u.body.len()));
        assert_eq!(service.head(), head(&env), "Cloud holds the exact commit");
    }
    assert!(sizes.iter().all(|n| *n < 10_000), "uploads: {sizes:?}");
    git_ok(&service.repo, &["fsck", "--full", "--strict"]);
}

#[test]
fn a_service_that_lost_the_base_gets_the_whole_history_once() {
    let (env, service) = linked();
    push_ok(&env);
    let base = service.head();
    service.take();
    // The service comes back without any history.
    std::fs::remove_dir_all(&service.repo).unwrap();
    init_store(&service.repo);
    commit(&env, "edit.txt", 20);
    let edited = head(&env);
    push_ok(&env);
    let uploads = service.take();
    assert_eq!(uploads[0].prerequisites, [base.as_str()]);
    assert!(uploads[1].prerequisites.is_empty());
    assert_eq!(uploads[1].base, base, "the publication itself is the same");
    assert_ne!(uploads[0].key, uploads[1].key, "new bytes need a new key");
    git_ok(&service.repo, &["cat-file", "-e", &edited]);

    // A service that refuses the complete history too is not asked again.
    service.set(Mode::RefuseAll);
    commit(&env, "edit-2.txt", 20);
    let out = push(&env);
    assert!(!out.status.success());
    assert_eq!(service.take().len(), 2, "one fallback, no loop");
    assert!(!cloud_dir(&env).join("push-intent.json").exists());
}

#[test]
fn an_interrupted_upload_is_repeated_with_the_same_key_and_bytes() {
    let (env, service) = linked();
    push_ok(&env);
    service.take();
    commit(&env, "edit.txt", 20);
    service.set(Mode::Drop);
    assert!(!push(&env).status.success());
    let cut = service.take();
    assert_eq!(cut.len(), 1);
    assert_eq!(cut[0].prerequisites.len(), 1);
    service.set(Mode::Store);
    push_ok(&env);
    let again = service.take();
    assert_eq!(again[0].key, cut[0].key);
    assert_eq!(again[0].body, cut[0].body);
}

#[test]
fn a_pending_complete_bundle_is_sent_unchanged() {
    let (env, service) = linked();
    push_ok(&env);
    let base = service.head();
    service.take();
    commit(&env, "edit.txt", 20);
    // What an earlier version left behind: a complete bundle and its intent.
    let cloud = cloud_dir(&env);
    let bundle = cloud.join("push-intent.bundle");
    git_ok(
        &env.config_dir(),
        &[
            "bundle",
            "create",
            bundle.to_str().unwrap(),
            "refs/heads/main",
        ],
    );
    let key = "7c0d3c5e-3f0a-4c83-9a53-0d9f3c0f5b11"; // gitleaks:allow (fake idempotency key)
    std::fs::write(
        cloud.join("push-intent.json"),
        format!(
            r#"{{"workspace":"ws-1","device":"dev-1","base":"{base}","revision":"{}","key":"{key}"}}"#,
            head(&env)
        ),
    )
    .unwrap();
    let bytes = std::fs::read(&bundle).unwrap();
    push_ok(&env);
    let uploads = service.take();
    assert_eq!(uploads[0].key, key);
    assert_eq!(uploads[0].body, bytes);
    assert!(uploads[0].prerequisites.is_empty());
}

#[test]
fn a_base_outside_the_local_history_sends_the_whole_history() {
    let (env, service) = linked();
    commit(&env, "edit.txt", 20);
    // The recorded base is a commit this history does not build on.
    let config = env.config_dir();
    let tree = git_ok(&config, &["rev-parse", "HEAD^{tree}"]);
    let other = git_ok(&config, &["commit-tree", "-m", "other", &tree]);
    std::fs::write(
        cloud_dir(&env).join("accepted.json"),
        format!(r#"{{"workspace":"ws-1","device":"dev-1","revision":"{other}"}}"#),
    )
    .unwrap();
    push_ok(&env);
    let uploads = service.take();
    assert_eq!(uploads[0].base, other);
    assert!(uploads[0].prerequisites.is_empty());
}

#[test]
fn a_merged_branch_older_than_the_base_sends_the_whole_history() {
    let (env, service) = linked();
    push_ok(&env);
    commit(&env, "edit.txt", 20);
    push_ok(&env);
    let base = service.head();
    service.take();
    // A branch that left the history before the base, merged after it: the
    // new commits build on the branch's start as well as on the base.
    let config = env.config_dir();
    let side = git_ok(
        &config,
        &["commit-tree", "-m", "side", "-p", "HEAD~1", "HEAD~1^{tree}"],
    );
    let merge = git_ok(
        &config,
        &[
            "commit-tree",
            "-m",
            "merge",
            "-p",
            "HEAD",
            "-p",
            &side,
            "HEAD^{tree}",
        ],
    );
    git_ok(&config, &["update-ref", "HEAD", &merge]);
    push_ok(&env);
    let uploads = service.take();
    assert_eq!(uploads[0].base, base);
    assert!(uploads[0].prerequisites.is_empty());
    git_ok(&service.repo, &["cat-file", "-e", &merge]);

    // With the merge published, the next edit is small again.
    let base = service.head();
    commit(&env, "edit-2.txt", 20);
    push_ok(&env);
    assert_eq!(service.take()[0].prerequisites, [base]);
}
