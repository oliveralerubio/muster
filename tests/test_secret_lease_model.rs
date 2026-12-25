//! Random secret approvals against a model of what they promise.
//!
//! Real `muster` processes launch servers, approve, deny, revoke and list at
//! the same time, some approvals expire within a second, and some processes
//! die by `kill -9` at a random moment. Every step appends one line to a shared
//! event log, the fake vendor CLI included, so the order of the lines is the
//! order in which things happened. [`violations`] then compares the log with
//! the promises:
//!
//! - a read has, from its first moment to its last, an approval that no
//!   finished revoke took away;
//! - an approval nobody touched is never refused and never leaves the list;
//! - a request nobody answered is never lost, and an answered one never returns.
//!
//! It only reports what no order of overlapping commands could explain.
//!
//! `MUSTER_LEASE_ROUNDS` runs more rounds, `MUSTER_LEASE_SEED` picks where they
//! start, `MUSTER_LEASE_BIN` replaces the binary under test and
//! `MUSTER_LEASE_OLD_BIN` runs a third of the commands with another version.
#![cfg(unix)]

use crate::support;

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use muster::secret_leases::now;
use serde_json::Value;
use support::MusterEnv;

const WORKERS: usize = 8;
const STEPS: usize = 160;
const HUNG: Duration = Duration::from_secs(120);
const REFERENCES: [&str; 2] = ["op://team/a/credential", "op://team/b/credential"];
const AGENTS: [&str; 2] = ["claude", "codex"];

/// A secret and the agent that wants it: approvals are per pair.
type Key = (usize, usize);

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Read(Key),
    Approve(Key, String),
    Deny(String),
    Revoke(String),
    RevokeAll,
    Requests,
    Leases,
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    /// Killed: it may or may not have done its work.
    Unknown,
    /// Refused with this pending request.
    Refused(String),
    /// The request or approval it names does not exist.
    Missing,
    Done,
    /// Id and end of the new approval.
    Approved(String, i64),
    /// Key and id of each entry.
    Listed(Vec<(Key, String)>),
}

/// One finished command. Positions are line numbers in the event log.
#[derive(Clone, Debug)]
struct Step {
    action: Action,
    outcome: Outcome,
    called: usize,
    returned: usize,
    called_at: i64,
    returned_at: i64,
    /// First and last moment inside the vendor CLI, or until it was killed.
    read: Option<(usize, usize)>,
}

struct Approval<'a> {
    key: Key,
    step: &'a Step,
    /// `None` when the command that granted it was killed.
    id: Option<&'a str>,
    expires_at: i64,
}

impl Step {
    fn before(&self, other: &Step) -> bool {
        self.returned < other.called
    }
    fn succeeded(&self) -> bool {
        !matches!(self.outcome, Outcome::Unknown | Outcome::Missing)
    }
    fn answers(&self, request: &str) -> bool {
        matches!(&self.action, Action::Approve(_, id) | Action::Deny(id) if id == request)
            && self.outcome != Outcome::Missing
    }
}

impl Approval<'_> {
    /// `step` may have ended this approval.
    fn maybe_ended_by(&self, step: &Step) -> bool {
        let ends = match &step.action {
            Action::Revoke(id) => Some(id.as_str()) == self.id,
            Action::RevokeAll => true,
            // A new approval replaces the previous one.
            Action::Approve(key, _) => *key == self.key,
            _ => false,
        };
        ends && step.outcome != Outcome::Missing
            && step.called != self.step.called
            && step.returned > self.step.called
    }
    /// `step` ended it for certain, at the latest when it returned.
    fn ended_by(&self, step: &Step) -> bool {
        self.maybe_ended_by(step)
            && step.succeeded()
            && (matches!(step.action, Action::Revoke(_)) || self.step.before(step))
    }
    /// Granted before `step`, valid until after it, and touched by nobody.
    fn certain_during(&self, step: &Step, steps: &[Step]) -> bool {
        self.id.is_some()
            && self.step.before(step)
            && self.expires_at > step.returned_at
            && !steps
                .iter()
                .any(|s| s.called < step.returned && self.maybe_ended_by(s))
    }
}

/// Everything in `steps` that breaks a promise.
fn violations(steps: &[Step]) -> Vec<String> {
    let mut found = Vec::new();
    let approvals: Vec<Approval> = steps
        .iter()
        .filter_map(|step| {
            let Action::Approve(key, _) = &step.action else {
                return None;
            };
            let (id, expires_at) = match &step.outcome {
                Outcome::Approved(id, expires_at) => (Some(id.as_str()), *expires_at),
                Outcome::Unknown => (None, i64::MAX),
                _ => return None,
            };
            Some(Approval {
                key: *key,
                step,
                id,
                expires_at,
            })
        })
        .collect();
    // Every request an agent was told about, with the first time it was.
    let mut requests: Vec<(&str, Key, &Step)> = Vec::new();
    for step in steps {
        if let (Action::Read(key), Outcome::Refused(id)) = (&step.action, &step.outcome) {
            match requests.iter_mut().find(|(known, ..)| known == id) {
                Some(entry) if step.returned < entry.2.returned => entry.2 = step,
                Some(_) => {}
                None => requests.push((id, *key, step)),
            }
        }
    }
    let untouched =
        |request: &str, until: usize| !steps.iter().any(|s| s.called < until && s.answers(request));
    let answered = |request: &str, by: &Step| {
        steps
            .iter()
            .any(|s| s.answers(request) && s.succeeded() && s.before(by))
    };

    for step in steps {
        if let (Action::Read(key), Some((start, end))) = (&step.action, step.read) {
            let covered = approvals.iter().any(|a| {
                a.key == *key
                    && a.step.called < start
                    && a.expires_at > step.called_at
                    && !steps.iter().any(|s| s.returned < end && a.ended_by(s))
            });
            if !covered {
                found.push(format!("read without a standing approval: {step:?}"));
            }
        }
        match (&step.action, &step.outcome) {
            (Action::Read(key), Outcome::Refused(id)) => {
                if approvals
                    .iter()
                    .any(|a| a.key == *key && a.certain_during(step, steps))
                {
                    found.push(format!("approval lost, use refused: {step:?}"));
                }
                if answered(id, step) {
                    found.push(format!("answered request came back: {step:?}"));
                }
                if requests.iter().any(|(other, k, told)| {
                    k == key && other != id && told.before(step) && untouched(other, step.returned)
                }) {
                    found.push(format!("request lost, another took its place: {step:?}"));
                }
            }
            (Action::Read(_), Outcome::Done) if step.read.is_none() => {
                found.push(format!("used a secret without reading it: {step:?}"));
            }
            (Action::Approve(_, id) | Action::Deny(id), Outcome::Missing) => {
                if untouched(id, step.returned) {
                    found.push(format!("request lost, cannot be answered: {step:?}"));
                }
            }
            (Action::Requests, Outcome::Listed(listed)) => {
                for (id, key, told) in &requests {
                    let shown = listed.iter().any(|(k, i)| k == key && i == id);
                    if !shown && told.before(step) && untouched(id, step.returned) {
                        found.push(format!("request {id} lost from the list: {step:?}"));
                    }
                    if shown && answered(id, step) {
                        found.push(format!("answered request {id} listed: {step:?}"));
                    }
                }
            }
            (Action::Leases, Outcome::Listed(listed)) => {
                for a in &approvals {
                    let Some(id) = a.id else { continue };
                    let shown = listed.iter().any(|(k, i)| *k == a.key && i == id);
                    if !shown && a.certain_during(step, steps) {
                        found.push(format!("approval {id} lost from the list: {step:?}"));
                    }
                    let over = a.expires_at <= step.called_at
                        || steps.iter().any(|s| s.before(step) && a.ended_by(s));
                    if shown && over {
                        found.push(format!("ended approval {id} listed: {step:?}"));
                    }
                }
            }
            _ => {}
        }
        if let Outcome::Listed(listed) = &step.outcome {
            let keys: BTreeSet<Key> = listed.iter().map(|(key, _)| *key).collect();
            if keys.len() != listed.len() {
                found.push(format!("two entries for one agent and secret: {step:?}"));
            }
        }
    }
    found
}

struct Random(u64);
impl Random {
    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
    fn percent(&mut self, chance: usize) -> bool {
        self.below(100) < chance
    }
    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        // Mostly recent ones: the old ones are gone already.
        let recent = items.len().saturating_sub(4);
        let from = if self.percent(80) { recent } else { 0 };
        (!items.is_empty()).then(|| items[from + self.below(items.len() - from)].clone())
    }
}

/// The ids nobody has used yet, as far as finished commands know. Commands that
/// overlap can still pick the same one.
#[derive(Default)]
struct Known {
    requests: Vec<(Key, String)>,
    approvals: Vec<String>,
}

struct World {
    env: MusterEnv,
    log: File,
    known: Mutex<Known>,
    binary: PathBuf,
    old_binary: Option<PathBuf>,
}

impl World {
    fn new() -> Self {
        let env = MusterEnv::new();
        let ok = |args: &[&str]| {
            env.run(args).assert().success();
        };
        ok(&["init", "--yes", "--machine", "laptop"]);
        let manifest = env.config_dir().join("muster.toml");
        let mut text = fs::read_to_string(&manifest).unwrap();
        for reference in REFERENCES {
            text.push_str(&format!(
                "\n[secrets.\"{reference}\"]\nallow = [\"claude\", \"codex\"]\napproval = \"each\"\n"
            ));
        }
        fs::write(manifest, text).unwrap();
        ok(&["trust", "resign", "--yes"]);
        env.fake_exe(
            "op",
            "echo \"start $STEP\" >> \"$EVENTS\"\nsleep \"$READ_TAKES\"\necho \"end $STEP\" >> \"$EVENTS\"\nprintf value",
        );
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(env.path().join("events"))
            .unwrap();
        let binary = |name: &str| std::env::var_os(name).map(PathBuf::from);
        Self {
            log,
            known: Mutex::default(),
            binary: binary("MUSTER_LEASE_BIN")
                .unwrap_or_else(|| assert_cmd::cargo::cargo_bin("muster")),
            old_binary: binary("MUSTER_LEASE_OLD_BIN"),
            env,
        }
    }

    fn event(&self, what: &str, step: &str) {
        (&self.log)
            .write_all(format!("{what} {step}\n").as_bytes())
            .unwrap();
    }

    fn choose(&self, random: &mut Random) -> Action {
        let known = self.known.lock().unwrap();
        let read = Action::Read((random.below(REFERENCES.len()), random.below(AGENTS.len())));
        match random.below(100) {
            0..=54 => read,
            55..=76 => match random.pick(&known.requests) {
                Some((key, id)) => Action::Approve(key, id),
                None => read,
            },
            77..=79 => match random.pick(&known.requests) {
                Some((_, id)) => Action::Deny(id),
                None => read,
            },
            80..=89 => match random.pick(&known.approvals) {
                Some(id) => Action::Revoke(id),
                None => read,
            },
            90..=91 => Action::RevokeAll,
            92..=95 => Action::Requests,
            _ => Action::Leases,
        }
    }

    fn arguments(&self, action: &Action, random: &mut Random) -> Vec<String> {
        let line = match action {
            Action::Read((reference, agent)) => {
                let (reference, agent) = (REFERENCES[*reference], AGENTS[*agent]);
                match random.below(3) {
                    0 => format!("secret exec --agent {agent} --env V={reference} -- true"),
                    1 => format!("secret run --agent {agent} --env V={reference} --yes -- true"),
                    _ => format!("secret get {reference} --agent {agent} --reveal --yes"),
                }
            }
            Action::Approve(_, id) => {
                let ttl = ["1s", "2s", "15m", "15m"][random.below(4)];
                format!("secret approve {id} --ttl {ttl} --yes --format json")
            }
            Action::Deny(id) => format!("secret deny {id} --yes --format json"),
            Action::Revoke(id) => format!("secret revoke {id} --yes --format json"),
            Action::RevokeAll => "secret revoke --all --yes --format json".into(),
            Action::Requests => "secret requests --format json".into(),
            Action::Leases => "secret leases --format json".into(),
        };
        line.split(' ').map(str::to_owned).collect()
    }

    /// Runs one command, perhaps killing it. Its place in the log and its read
    /// are filled in by [`World::place`].
    fn run(&self, name: &str, action: Action, random: &mut Random, may_kill: bool) -> Step {
        let old = self.old_binary.as_ref().filter(|_| random.percent(33));
        let mut command = Command::new(old.unwrap_or(&self.binary));
        let home = self.env.path();
        command
            .args(self.arguments(&action, random))
            .env_clear()
            .env("PATH", self.env.path_var())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("MUSTER_LOCK_WAIT_MS", "60000")
            .env("EVENTS", home.join("events"))
            .env("STEP", name)
            .env("READ_TAKES", ["0", "0.02", "0.1", "0.2"][random.below(4)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Approving takes a person at a terminal. The other end stays open.
        let mut terminal = None;
        if matches!(action, Action::Approve(..)) {
            let (ours, theirs) = open_terminal();
            command.stdin(theirs.try_clone().unwrap()).stderr(theirs);
            terminal = Some(ours);
        }
        let kill_after = (may_kill && random.percent(15))
            .then(|| Duration::from_micros(random.below(60_000) as u64));

        let called_at = now();
        self.event("call", name);
        let mut child = command.spawn().unwrap();
        // The child's own copies of the terminal are the only ones left.
        drop(command);
        let mut killed = false;
        if let Some(wait) = kill_after {
            thread::sleep(wait);
            if child.try_wait().unwrap().is_none() {
                self.event("kill", name);
                child.kill().unwrap();
                killed = true;
            }
        }
        let deadline = Instant::now() + HUNG;
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{action:?} never returned");
            thread::sleep(Duration::from_millis(1));
        }
        self.event("return", name);
        let returned_at = now();
        drop(terminal);

        let status = child.wait().unwrap();
        let mut output = String::new();
        if !killed {
            // A killed command's vendor CLI may still hold these open.
            let stdout = child.stdout.take().unwrap();
            stdout.take(1 << 20).read_to_string(&mut output).unwrap();
            if let Some(stderr) = child.stderr.take() {
                stderr.take(1 << 20).read_to_string(&mut output).unwrap();
            }
        }
        let outcome = if killed {
            Outcome::Unknown
        } else {
            outcome(&action, status.success(), &output)
        };
        let mut known = self.known.lock().unwrap();
        match (&action, &outcome) {
            (Action::Read(key), Outcome::Refused(id)) => {
                let entry = (*key, id.clone());
                if !known.requests.contains(&entry) {
                    known.requests.push(entry);
                }
            }
            (Action::Approve(_, request), Outcome::Approved(id, _)) => {
                known.requests.retain(|(_, known)| known != request);
                known.approvals.push(id.clone());
            }
            (Action::Deny(id), _) => known.requests.retain(|(_, known)| known != id),
            (Action::Revoke(id), _) => known.approvals.retain(|known| known != id),
            _ => {}
        }
        Step {
            action,
            outcome,
            called: 0,
            returned: 0,
            called_at,
            returned_at,
            read: None,
        }
    }

    /// Gives every step its place in the event log.
    fn place(&self, steps: Vec<(String, Step)>) -> Vec<Step> {
        let log = fs::read_to_string(self.env.path().join("events")).unwrap();
        let mut places = std::collections::HashMap::new();
        for (line, event) in log.lines().enumerate() {
            places.insert(event, line);
        }
        let place = |what: &str, name: &str| places.get(format!("{what} {name}").as_str()).copied();
        steps
            .into_iter()
            .map(|(name, mut step)| {
                step.called = place("call", &name).unwrap();
                step.returned = place("return", &name).unwrap();
                // A killed reader delivers nothing: its read ends with it,
                // even if the vendor CLI it left behind goes on.
                let killed = place("kill", &name);
                let end = killed.or_else(|| place("end", &name));
                step.read = place("start", &name)
                    .filter(|start| killed.is_none_or(|killed| *start < killed))
                    .map(|start| (start, end.unwrap_or(step.returned)));
                step
            })
            .collect()
    }
}

/// Both ends of a new terminal: ours and the one the command gets.
fn open_terminal() -> (std::os::fd::OwnedFd, File) {
    use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
    use std::os::unix::ffi::OsStrExt;
    let ours = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&ours).unwrap();
    unlockpt(&ours).unwrap();
    let name = ptsname(&ours, Vec::new()).unwrap();
    let theirs = rustix::fs::open(
        std::ffi::OsStr::from_bytes(name.to_bytes()),
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    (ours, File::from(theirs))
}

/// What a command that was left to finish says happened. Anything else than the
/// answers listed here (a file cut short, a lost lock file) fails the test.
fn outcome(action: &Action, success: bool, output: &str) -> Outcome {
    if !success {
        if output.contains("unknown secret request") || output.contains("unknown secret lease") {
            return Outcome::Missing;
        }
        if output.contains("secret_approval_required") {
            let id = output.split("muster secret approve ").nth(1).unwrap();
            let end = id.find(|c: char| !c.is_ascii_hexdigit() && c != '-');
            return Outcome::Refused(id[..end.unwrap_or(id.len())].to_owned());
        }
        panic!("{action:?} failed: {output}");
    }
    if matches!(action, Action::Read(_)) {
        return Outcome::Done;
    }
    let envelope: Value = serde_json::from_str(output).unwrap_or_else(|e| panic!("{e}: {output}"));
    let result = &envelope["result"];
    let id = |item: &Value| item["id"].as_str().unwrap().to_owned();
    match action {
        Action::Approve(..) => {
            Outcome::Approved(id(result), result["expires_at"].as_i64().unwrap())
        }
        Action::Requests | Action::Leases => {
            let place = |names: &[&str], name: &Value| {
                names
                    .iter()
                    .position(|n| name.as_str() == Some(*n))
                    .unwrap()
            };
            let items = result.as_array().unwrap().iter();
            Outcome::Listed(
                items
                    .map(|item| {
                        let key = (
                            place(&REFERENCES, &item["reference"]),
                            place(&AGENTS, &item["agent"]),
                        );
                        (key, id(item))
                    })
                    .collect(),
            )
        }
        _ => Outcome::Done,
    }
}

fn round(seed: u64) -> Vec<Step> {
    let world = World::new();
    let mut steps: Vec<(String, Step)> = thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let world = &world;
                scope.spawn(move || {
                    let mut random = Random(seed.wrapping_mul(1000).wrapping_add(worker as u64));
                    (0..STEPS / WORKERS)
                        .map(|n| {
                            let name = format!("{worker}.{n}");
                            let action = world.choose(&mut random);
                            let step = world.run(&name, action, &mut random, true);
                            (name, step)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    // Nobody is running any more: the lists are the final state.
    let mut random = Random(seed);
    for action in [Action::Requests, Action::Leases] {
        let name = format!("last.{action:?}");
        let step = world.run(&name, action, &mut random, false);
        steps.push((name, step));
    }
    world.place(steps)
}

#[test]
fn random_commands_keep_every_promise() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |text| text.parse().unwrap())
    };
    let first = number("MUSTER_LEASE_SEED", 1);
    let rounds = number("MUSTER_LEASE_ROUNDS", 2);
    let mut seen = [0; 7];
    for seed in first..first + rounds {
        let steps = round(seed);
        let found = violations(&steps);
        assert!(found.is_empty(), "seed {seed}:\n{}", found.join("\n"));
        let killed = |s: &&Step| s.outcome == Outcome::Unknown;
        let revokes: Vec<&Step> = steps
            .iter()
            .filter(|s| matches!(s.action, Action::Revoke(_) | Action::RevokeAll))
            .filter(|s| s.outcome == Outcome::Done)
            .collect();
        let reads: Vec<(usize, usize)> = steps.iter().filter_map(|s| s.read).collect();
        for (total, count) in seen.iter_mut().zip([
            steps.len(),
            reads.len(),
            // Reads that overlap another one.
            reads
                .iter()
                .filter(|a| reads.iter().any(|b| a.0 < b.0 && b.0 < a.1))
                .count(),
            revokes.len(),
            // Revokes called while something was being read.
            revokes
                .iter()
                .filter(|r| reads.iter().any(|b| b.0 < r.called && r.called < b.1))
                .count(),
            steps.iter().filter(killed).count(),
            steps
                .iter()
                .filter(|s| matches!(s.outcome, Outcome::Refused(_)))
                .count(),
        ]) {
            *total += count;
        }
    }
    let [all, reads, overlapping, revokes, during, killed, refused] = seen;
    println!(
        "{rounds} rounds from seed {first}: {all} commands, {reads} reads ({overlapping} overlapping), \
         {revokes} revokes ({during} called during a read), {killed} killed, {refused} refused"
    );
    assert!(reads > 0 && revokes > 0 && killed > 0 && refused > 0);
}

/// The model has to notice each broken promise, or its silence means nothing.
#[test]
fn the_model_notices_each_broken_promise() {
    const KEY: Key = (0, 0);
    let step = |action: Action, outcome: Outcome, called: usize, returned: usize| Step {
        action,
        outcome,
        called,
        returned,
        called_at: 100,
        returned_at: 100,
        read: None,
    };
    let refused = |id: &str, at| step(Action::Read(KEY), Outcome::Refused(id.into()), at, at + 1);
    let approve = |at| {
        let approved = Outcome::Approved("lease".into(), 1000);
        step(Action::Approve(KEY, "request".into()), approved, at, at + 1)
    };
    let revoke = |from, to| step(Action::Revoke("lease".into()), Outcome::Done, from, to);
    let read = |from: usize, to: usize| Step {
        read: Some((from + 1, to - 1)),
        ..step(Action::Read(KEY), Outcome::Done, from, to)
    };
    let list = |action, ids: &[&str], at| {
        let listed = ids.iter().map(|id| (KEY, (*id).to_owned())).collect();
        step(action, Outcome::Listed(listed), at, at + 1)
    };
    let granted = [refused("request", 0), approve(2)];
    let check = |rest: &[Step]| violations(&[&granted[..], rest].concat());

    for fine in [
        vec![read(10, 20), revoke(11, 21), refused("next", 30)],
        // The read began while the revoke was still on its way.
        vec![revoke(10, 30), read(11, 20)],
        vec![list(Action::Leases, &["lease"], 10), revoke(20, 21)],
        vec![list(Action::Requests, &[], 10)],
    ] {
        assert_eq!(check(&fine), Vec::<String>::new());
    }
    for (what, broken) in [
        ("without a standing", vec![revoke(10, 11), read(20, 30)]),
        ("without a standing", vec![read(10, 20), revoke(11, 15)]),
        (
            "without a standing",
            vec![Step {
                called_at: 1000,
                ..read(10, 20)
            }],
        ),
        ("use refused", vec![refused("next", 10)]),
        ("lost from the list", vec![list(Action::Leases, &[], 10)]),
        (
            "ended approval",
            vec![revoke(10, 11), list(Action::Leases, &["lease"], 20)],
        ),
        (
            "answered request came back",
            vec![revoke(10, 11), refused("request", 20)],
        ),
        (
            "answered request request listed",
            vec![list(Action::Requests, &["request"], 10)],
        ),
        (
            "request next lost",
            vec![
                revoke(10, 11),
                refused("next", 20),
                list(Action::Requests, &[], 30),
            ],
        ),
        (
            "another took its place",
            vec![revoke(10, 11), refused("next", 20), refused("other", 30)],
        ),
        (
            "cannot be answered",
            vec![
                revoke(10, 11),
                refused("next", 20),
                step(Action::Deny("next".into()), Outcome::Missing, 30, 31),
            ],
        ),
        (
            "two entries",
            vec![list(Action::Leases, &["lease", "lease"], 10)],
        ),
    ] {
        let found = check(&broken);
        assert!(found.iter().any(|v| v.contains(what)), "{what}: {found:?}");
    }
}
