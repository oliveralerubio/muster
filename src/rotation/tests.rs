use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

const ARN: &str = "arn:aws:secretsmanager:us-east-1:000000000000:secret:example-000000";
const SECOND_ARN: &str = "arn:aws:secretsmanager:us-east-1:000000000000:secret:example-111111";
const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const REFERENCE: &str = "native://team/example";
const UNMAPPED: &str = "native://team/unmapped";
const VALUE: &str = "synthetic-response-only";

struct Fixture {
    _root: tempfile::TempDir,
    state: PathBuf,
    config: PathBuf,
    recipient: String,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let config = root.path().join("config");
        fs::create_dir(&config).unwrap();
        crate::lock::create_private_dir(&state).unwrap();
        Self {
            _root: root,
            state,
            config,
            recipient: crate::identity::Identity::generate().recipient(),
        }
    }

    fn policy_path(&self) -> PathBuf {
        self.state.join(POLICY_FILE)
    }

    fn write_policy(&self, arn: &str) {
        let policy = format!(
            "config_dir = {:?}\n[aws]\nexecutable = \"/local/aws\"\nprofile = \"role\"\n[secrets]\n{REFERENCE:?} = {arn:?}\n",
            self.config.to_str().unwrap(),
        );
        crate::vault::write_atomic(&self.policy_path(), policy.as_bytes()).unwrap();
    }

    fn local(&self) -> LocalRotation {
        LocalRotation::load(&self.state, &self.config)
            .unwrap()
            .unwrap()
    }

    fn enqueue(&self, hash: &str, refs: &[&str]) -> usize {
        enqueue(
            &self.state,
            &self.config,
            hash,
            &self.recipient,
            refs.iter().copied(),
        )
        .unwrap()
    }
}

#[derive(Default)]
struct FakeRemote {
    calls: Vec<(&'static str, String, String)>,
    lose_response: bool,
    current: bool,
}

impl Remote for FakeRemote {
    fn start(&mut self, arn: &SecretArn, token: &str) -> Result<(), &'static str> {
        self.calls
            .push(("start", arn.as_str().into(), token.into()));
        if std::mem::take(&mut self.lose_response) {
            return Err("test lost the response");
        }
        Ok(())
    }

    fn current(&mut self, arn: &SecretArn, token: &str) -> Result<SecretValue, &'static str> {
        self.calls
            .push(("current", arn.as_str().into(), token.into()));
        if self.current {
            Ok(SecretValue::new(VALUE.into()))
        } else {
            Err("test version is pending")
        }
    }
}

#[test]
fn enqueue_requires_protected_opt_in_for_this_checkout_and_only_matches_affected_references() {
    let fixture = Fixture::new();
    assert_eq!(fixture.enqueue(HASH, &[REFERENCE]), 0);
    fixture.write_policy(ARN);
    let other = fixture._root.path().join("other");
    fs::create_dir(&other).unwrap();
    assert!(LocalRotation::load(&fixture.state, &other)
        .unwrap()
        .is_none());
    assert_eq!(fixture.enqueue(HASH, &[UNMAPPED]), 0);
    assert!(!fixture.local().queue.exists());
    assert_eq!(fixture.enqueue(HASH, &[REFERENCE, UNMAPPED, REFERENCE]), 1);
    assert_eq!(fixture.enqueue(HASH, &[REFERENCE]), 0);
    let local = fixture.local();
    let queue = local.load_queue().unwrap();
    assert_eq!(queue.jobs.len(), 1);
    assert_eq!(queue.jobs[0].reference, REFERENCE);
    assert_eq!(queue.jobs[0].accepted_payload_hash, HASH);
    assert_eq!(queue.jobs[0].revoked_recipient, fixture.recipient);
    assert_eq!(
        fs::metadata(local.queue).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn retry_preserves_token_and_publishes_once_after_aws_completes() {
    let fixture = Fixture::new();
    fixture.write_policy(ARN);
    fixture.enqueue(HASH, &[REFERENCE]);
    let mut remote = FakeRemote {
        lose_response: true,
        ..FakeRemote::default()
    };
    let local = fixture.local();
    let check = |action: RotationAction<'_>| match action {
        RotationAction::Check { .. } => Ok(()),
        RotationAction::Store { .. } => panic!("a pending version cannot be stored"),
    };
    assert_eq!(
        local
            .process(local.load_queue().unwrap(), &mut remote, check)
            .unwrap()
            .pending,
        1
    );
    assert_eq!(remote.calls.len(), 1);
    assert_eq!(
        local
            .process(local.load_queue().unwrap(), &mut remote, check)
            .unwrap()
            .pending,
        1
    );
    assert_eq!(remote.calls.len(), 3);
    assert_eq!(remote.calls[0], remote.calls[1]);
    assert_eq!(remote.calls[0].2.len(), 64);
    let local = fixture.local();
    remote.current = true;
    let mut stored = 0;
    let report = local
        .process(local.load_queue().unwrap(), &mut remote, |action| {
            match action {
                RotationAction::Check {
                    reference,
                    accepted_payload_hash,
                    revoked_recipient,
                } => {
                    assert_eq!(reference, REFERENCE);
                    assert_eq!(accepted_payload_hash, HASH);
                    assert_eq!(revoked_recipient, fixture.recipient);
                }
                RotationAction::Store {
                    reference,
                    accepted_payload_hash,
                    revoked_recipient,
                    value,
                } => {
                    assert_eq!(reference, REFERENCE);
                    assert_eq!(accepted_payload_hash, HASH);
                    assert_eq!(revoked_recipient, fixture.recipient);
                    assert_eq!(value.expose(), VALUE);
                    stored += 1;
                }
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(stored, 1);
    assert_eq!(report.completed, 1);
    assert_eq!(report.pending, 0);
    assert_eq!(remote.calls.len(), 4);
    assert_eq!(remote.calls[3].0, "current");
    assert_eq!(remote.calls[3].2, remote.calls[0].2);
    assert!(!fs::read_to_string(&local.queue).unwrap().contains(VALUE));
    assert_eq!(fixture.enqueue(HASH, &[REFERENCE]), 0);
    fixture.write_policy(SECOND_ARN);
    assert_eq!(fixture.enqueue(HASH, &[REFERENCE]), 0);
    assert_eq!(fixture.enqueue(SECOND_HASH, &[REFERENCE]), 1);
}

#[test]
fn an_unready_vault_or_changed_mapping_blocks_aws_and_keeps_the_job() {
    let fixture = Fixture::new();
    fixture.write_policy(ARN);
    fixture.enqueue(HASH, &[REFERENCE]);
    let local = fixture.local();
    let mut remote = FakeRemote::default();
    let report = local
        .process(local.load_queue().unwrap(), &mut remote, |_| {
            Err(MusterError::Security(VALUE.into()))
        })
        .unwrap();
    assert!(remote.calls.is_empty());
    assert_eq!(report.pending, 1);
    assert_eq!(report.issues[0].reference, REFERENCE);
    assert!(!report.issues[0].reason.contains(VALUE));
    fixture.write_policy(SECOND_ARN);
    assert_eq!(fixture.enqueue(HASH, &[REFERENCE]), 0);
    let local = fixture.local();
    let report = local
        .process(local.load_queue().unwrap(), &mut remote, |_| {
            panic!("a changed local mapping cannot be used for an existing job")
        })
        .unwrap();
    assert!(remote.calls.is_empty());
    assert_eq!(report.pending, 1);
}

#[test]
fn a_vault_write_failure_keeps_the_version_and_serializes_later_rotations_of_the_same_arn() {
    let fixture = Fixture::new();
    fixture.write_policy(ARN);
    fixture.enqueue(HASH, &[REFERENCE]);
    fixture.enqueue(SECOND_HASH, &[REFERENCE]);
    let local = fixture.local();
    let mut remote = FakeRemote {
        current: true,
        ..FakeRemote::default()
    };
    let report = local
        .process(
            local.load_queue().unwrap(),
            &mut remote,
            |action| match action {
                RotationAction::Check { .. } => Ok(()),
                RotationAction::Store { .. } => Err(MusterError::Operational(VALUE.into())),
            },
        )
        .unwrap();
    assert_eq!(remote.calls.len(), 2);
    assert_eq!(report.pending, 2);
    assert!(!report.issues[0].reason.contains(VALUE));
    let report = local
        .process(local.load_queue().unwrap(), &mut remote, |_| Ok(()))
        .unwrap();
    assert_eq!(report.completed, 2);
    assert_eq!(remote.calls[2].0, "current");
    assert_eq!(remote.calls[2].2, remote.calls[0].2);
    assert_eq!(remote.calls[3].0, "start");
    assert_ne!(remote.calls[3].2, remote.calls[0].2);
}

#[test]
fn rejects_public_symlinked_and_git_controlled_policies() {
    let fixture = Fixture::new();
    fixture.write_policy(ARN);
    let path = fixture.policy_path();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(LocalRotation::load(&fixture.state, &fixture.config).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let target = fixture.state.join("target");
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    assert!(LocalRotation::load(&fixture.state, &fixture.config).is_err());
    fs::remove_file(&path).unwrap();
    fs::rename(target, path).unwrap();
    fs::create_dir(fixture._root.path().join(".git")).unwrap();
    assert!(LocalRotation::load(&fixture.state, &fixture.config).is_err());
}
