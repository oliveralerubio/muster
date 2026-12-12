//! Machine-local secret rotation after a signed revocation has been accepted.

mod aws;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::MusterError;
use crate::secrets::{Scheme, SecretRef, SecretValue};

use aws::{Aws, AwsConfig, Remote, SecretArn};

const POLICY_FILE: &str = "rotation.toml";

pub(crate) enum RotationAction<'a> {
    Check {
        reference: &'a str,
        accepted_payload_hash: &'a str,
        revoked_recipient: &'a str,
    },
    Store {
        reference: &'a str,
        accepted_payload_hash: &'a str,
        revoked_recipient: &'a str,
        value: SecretValue,
    },
}

#[derive(Default)]
pub(crate) struct RotationReport {
    pub completed: usize,
    pub pending: usize,
    pub issues: Vec<RotationIssue>,
}

pub(crate) struct RotationIssue {
    pub reference: String,
    pub reason: &'static str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    config_dir: PathBuf,
    aws: AwsConfig,
    secrets: BTreeMap<String, SecretArn>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Queue {
    jobs: Vec<Job>,
    completed: BTreeSet<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Job {
    accepted_payload_hash: String,
    revoked_recipient: String,
    reference: String,
    arn: SecretArn,
    started: bool,
}

impl Job {
    fn id(&self) -> String {
        crate::hash::sha256_hex(
            format!("{}\0{}", self.accepted_payload_hash, self.reference).as_bytes(),
        )
    }

    fn token(&self) -> String {
        crate::hash::sha256_hex(
            format!(
                "muster aws secrets manager rotation v1\0{}\0{}",
                self.accepted_payload_hash,
                self.arn.as_str()
            )
            .as_bytes(),
        )
    }
}

struct LocalRotation {
    policy: Policy,
    queue: PathBuf,
    dir: PathBuf,
}

impl LocalRotation {
    fn load(state_dir: &Path, config_dir: &Path) -> Result<Option<Self>, MusterError> {
        let policy_path = state_dir.join(POLICY_FILE);
        let Some(policy_meta) = metadata(&policy_path)? else {
            return Ok(None);
        };
        let Some(dir_meta) = metadata(state_dir)? else {
            return Err(unsafe_location());
        };
        if !dir_meta.is_dir()
            || !private_permissions(&dir_meta)
            || !private_file(&policy_meta, &dir_meta)
        {
            return Err(unsafe_location());
        }
        let dir = fs::canonicalize(state_dir).map_err(|_| unsafe_location())?;
        let config_dir = fs::canonicalize(config_dir).map_err(|_| unsafe_location())?;
        if dir.starts_with(&config_dir) || in_git_worktree(&dir)? {
            return Err(unsafe_location());
        }

        let text = fs::read_to_string(policy_path).map_err(|_| invalid_policy())?;
        let policy: Policy = toml::from_str(&text).map_err(|_| invalid_policy())?;
        if !policy.config_dir.is_absolute() {
            return Err(invalid_policy());
        }
        let policy_dir = fs::canonicalize(&policy.config_dir).map_err(|_| invalid_policy())?;
        if policy_dir != config_dir {
            return Ok(None);
        }
        let mut arns = BTreeSet::new();
        if policy.secrets.iter().any(|(reference, arn)| {
            !native_reference(reference) || !arn.valid() || !arns.insert(arn.as_str())
        }) || !policy.aws.valid()
        {
            return Err(invalid_policy());
        }

        let scope = crate::hash::sha256_hex(config_dir.as_os_str().as_encoded_bytes());
        let queue = dir.join(format!("rotation-queue-{scope}.json"));
        Ok(Some(Self { policy, queue, dir }))
    }

    fn load_queue(&self) -> Result<Queue, MusterError> {
        let Some(queue_meta) = metadata(&self.queue)? else {
            return Ok(Queue::default());
        };
        let Some(dir_meta) = metadata(&self.dir)? else {
            return Err(unsafe_location());
        };
        if !private_file(&queue_meta, &dir_meta) {
            return Err(unsafe_location());
        }
        let bytes = fs::read(&self.queue).map_err(|_| invalid_queue())?;
        let queue: Queue = serde_json::from_slice(&bytes).map_err(|_| invalid_queue())?;
        if queue.jobs.iter().any(|job| {
            !payload_hash(&job.accepted_payload_hash)
                || !valid_recipient(&job.revoked_recipient)
                || !native_reference(&job.reference)
                || !job.arn.valid()
        }) || queue.completed.iter().any(|token| !payload_hash(token))
        {
            return Err(invalid_queue());
        }
        Ok(queue)
    }

    fn save_queue(&self, queue: &Queue) -> Result<(), MusterError> {
        let bytes = serde_json::to_vec(queue).map_err(|_| invalid_queue())?;
        crate::vault::write_atomic(&self.queue, &bytes).map_err(|_| unsaved_queue())?;
        File::open(&self.dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| unsaved_queue())
    }

    fn enqueue<'a>(
        &self,
        accepted_payload_hash: &str,
        revoked_recipient: &str,
        references: impl IntoIterator<Item = &'a str>,
    ) -> Result<usize, MusterError> {
        if !payload_hash(accepted_payload_hash) || !valid_recipient(revoked_recipient) {
            return Err(MusterError::Security(
                "secret rotation requires an accepted fleet payload hash and revoked recipient"
                    .into(),
            ));
        }
        let mut queue = self.load_queue()?;
        let mut known: BTreeSet<_> = queue.jobs.iter().map(Job::id).collect();
        let mut added = 0;
        for reference in references {
            let Some(arn) = self.policy.secrets.get(reference) else {
                continue;
            };
            let job = Job {
                accepted_payload_hash: accepted_payload_hash.into(),
                revoked_recipient: revoked_recipient.into(),
                reference: reference.into(),
                arn: arn.clone(),
                started: false,
            };
            let id = job.id();
            if !queue.completed.contains(&id) && known.insert(id) {
                queue.jobs.push(job);
                added += 1;
            }
        }
        if added > 0 {
            self.save_queue(&queue)?;
        }
        Ok(added)
    }

    fn process(
        &self,
        mut queue: Queue,
        remote: &mut impl Remote,
        mut apply: impl FnMut(RotationAction<'_>) -> Result<(), MusterError>,
    ) -> Result<RotationReport, MusterError> {
        let mut report = RotationReport::default();
        let mut blocked = BTreeSet::new();
        let mut index = 0;
        while let Some(job) = queue.jobs.get(index).cloned() {
            let mut attempt = || -> Result<Result<(), &'static str>, MusterError> {
                if self.policy.secrets.get(&job.reference) != Some(&job.arn) {
                    return Ok(Err("the original local AWS mapping is absent or changed"));
                }
                if !blocked.insert(job.arn.clone()) {
                    return Ok(Err("an earlier rotation of the same AWS secret is pending"));
                }
                if apply(RotationAction::Check {
                    reference: &job.reference,
                    accepted_payload_hash: &job.accepted_payload_hash,
                    revoked_recipient: &job.revoked_recipient,
                })
                .is_err()
                {
                    return Ok(Err("the native secret is not ready for rotation"));
                }
                let token = job.token();
                if !job.started {
                    if let Err(reason) = remote.start(&job.arn, &token) {
                        return Ok(Err(reason));
                    }
                    queue.jobs[index].started = true;
                    self.save_queue(&queue)?;
                }
                let value = match remote.current(&job.arn, &token) {
                    Ok(value) => value,
                    Err(reason) => return Ok(Err(reason)),
                };
                if apply(RotationAction::Store {
                    reference: &job.reference,
                    accepted_payload_hash: &job.accepted_payload_hash,
                    revoked_recipient: &job.revoked_recipient,
                    value,
                })
                .is_err()
                {
                    return Ok(Err(
                        "could not publish the rotated value to the native vault",
                    ));
                }
                blocked.remove(&job.arn);
                queue.jobs.remove(index);
                queue.completed.insert(job.id());
                self.save_queue(&queue)?;
                Ok(Ok(()))
            };
            match attempt()? {
                Ok(()) => report.completed += 1,
                Err(reason) => {
                    report.issues.push(RotationIssue {
                        reference: job.reference,
                        reason,
                    });
                    index += 1;
                }
            }
        }
        report.pending = queue.jobs.len();
        Ok(report)
    }
}

/// Called under the mutation lock for a revocation accepted by the local pin.
pub(crate) fn enqueue<'a>(
    state_dir: &Path,
    config_dir: &Path,
    accepted_payload_hash: &str,
    revoked_recipient: &str,
    references: impl IntoIterator<Item = &'a str>,
) -> Result<usize, MusterError> {
    let Some(local) = LocalRotation::load(state_dir, config_dir)? else {
        return Ok(0);
    };
    local.enqueue(accepted_payload_hash, revoked_recipient, references)
}

/// Called under the mutation lock after verifying the current fleet state.
pub(crate) fn process_pending(
    state_dir: &Path,
    config_dir: &Path,
    apply: impl FnMut(RotationAction<'_>) -> Result<(), MusterError>,
) -> Result<RotationReport, MusterError> {
    let Some(local) = LocalRotation::load(state_dir, config_dir)? else {
        return Ok(RotationReport::default());
    };
    let queue = local.load_queue()?;
    if queue.jobs.is_empty() {
        return Ok(RotationReport::default());
    }
    let mut remote = Aws::new(&local.policy.aws, &local.dir, config_dir)?;
    local.process(queue, &mut remote, apply)
}

fn native_reference(reference: &str) -> bool {
    SecretRef::parse(reference).is_ok_and(|reference| reference.scheme() == Scheme::Native)
}

fn payload_hash(hash: &str) -> bool {
    hash.len() == 64 && crate::hash::is_canonical_object_id(hash)
}

fn valid_recipient(recipient: &str) -> bool {
    recipient.parse::<age::x25519::Recipient>().is_ok()
}

fn metadata(path: &Path) -> Result<Option<Metadata>, MusterError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unsafe_location()),
    }
}

fn in_git_worktree(path: &Path) -> Result<bool, MusterError> {
    for ancestor in path.ancestors() {
        if metadata(&ancestor.join(".git"))?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn private_file(file: &Metadata, dir: &Metadata) -> bool {
    file.is_file() && private_permissions(file) && same_owner(file, dir)
}

#[cfg(unix)]
fn private_permissions(file: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    file.permissions().mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn private_permissions(_file: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn same_owner(file: &Metadata, dir: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.uid() == dir.uid() && file.nlink() == 1
}

#[cfg(not(unix))]
fn same_owner(_file: &Metadata, _dir: &Metadata) -> bool {
    false
}

fn unsafe_location() -> MusterError {
    MusterError::Security(
        "secret rotation requires private local files in the Muster state directory outside Git"
            .into(),
    )
}

fn invalid_policy() -> MusterError {
    MusterError::InvalidConfig {
        message: "invalid local secret rotation policy in rotation.toml".into(),
        path: None,
    }
}

fn invalid_queue() -> MusterError {
    MusterError::Security("invalid local secret rotation queue".into())
}

fn unsaved_queue() -> MusterError {
    MusterError::Operational("could not save the local secret rotation queue".into())
}

#[cfg(all(test, unix))]
mod tests;
