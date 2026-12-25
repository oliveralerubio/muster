//! Native vault: one age-armored file per secret group, encrypted as a unit
//! for the group's recipients, plus a plaintext metadata sidecar (no values)
//! so `list` works without an identity.
//!
//! Layout under the config repo:
//! - `vault/<group>.age`       armored age ciphertext of [`GroupData`] JSON
//! - `vault/<group>.meta.json` names, timestamps and recipients only

use crate::platform::fs;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use secrecy::zeroize::{Zeroize, Zeroizing};
use serde::{Deserialize, Serialize};

use crate::errors::MusterError;
use crate::identity::Identity;
use crate::manifest::{Manifest, VaultPolicy};
use crate::secrets::SecretValue;

const VAULT_DIR: &str = "vault";
const NATIVE_SCHEME: &str = "native://";

/// A secret's metadata. Never carries the value.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretMeta {
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
    /// Machine that added / last rotated the secret (unknown for old entries).
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    pub recipients: Vec<String>,
}

/// Decrypted group payload. Lives only in memory and inside the age file.
#[derive(Serialize, Deserialize)]
struct GroupData {
    group: String,
    recipients: Vec<String>,
    secrets: HashMap<String, SecretEntry>,
}

#[derive(Serialize, Deserialize)]
struct SecretEntry {
    name: String,
    ciphertext_or_value: String,
    created_at: String,
    updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
}

impl Drop for SecretEntry {
    fn drop(&mut self) {
        self.ciphertext_or_value.zeroize();
    }
}

/// A group decrypted once, for a caller that needs several of its secrets.
/// The values are zeroized when it is dropped.
pub(crate) struct DecryptedGroup(GroupData);

impl DecryptedGroup {
    pub(crate) fn get(&self, name: &str) -> Result<SecretValue, MusterError> {
        let entry = self
            .0
            .secrets
            .get(name)
            .ok_or_else(|| not_found(&self.0.group, name))?;
        Ok(SecretValue::new(entry.ciphertext_or_value.clone()))
    }
}

/// Plaintext sidecar: same shape as [`GroupData`] minus the values.
#[derive(Serialize, Deserialize)]
struct GroupMeta {
    group: String,
    recipients: Vec<String>,
    secrets: Vec<EntryMeta>,
}

#[derive(Serialize, Deserialize)]
struct EntryMeta {
    name: String,
    created_at: String,
    updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
}

/// One integrity problem found by [`Vault::verify`]. Never carries values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub group: String,
    /// The offending file.
    pub path: PathBuf,
    pub message: String,
}

pub struct Vault {
    dir: PathBuf,
    actor: Option<String>,
    policy: Option<VaultPolicy>,
}

/// What `muster revoke` needs to know about a group, from its decrypted
/// payload only (the plaintext sidecar is untrusted).
pub struct GroupView {
    /// Recipients the ciphertext is really encrypted for.
    pub readers: Vec<String>,
    /// Secret names held in the group.
    pub secrets: Vec<String>,
}

#[cfg(test)]
thread_local! {
    /// How many times this thread decrypted a group file, for tests that check
    /// that a group is not decrypted again for each of its secrets.
    pub(crate) static DECRYPTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) const NOT_A_RECIPIENT: &str = "this machine is not a recipient of the secret group";

/// Whether `err` means the identity is simply not a reader of the group.
pub fn is_not_a_recipient(err: &MusterError) -> bool {
    matches!(err, MusterError::Security(m) if m == NOT_A_RECIPIENT)
}

impl Vault {
    /// Opens (creating if needed) `<config_dir>/vault`.
    pub fn open(config_dir: &Path) -> Result<Self, MusterError> {
        let dir = config_dir.join(VAULT_DIR);
        fs::create_dir_all(&dir).map_err(|e| io_err(&dir, e))?;
        let policy = Manifest::vault_policy(config_dir)?;
        Ok(Self {
            dir,
            actor: None,
            policy,
        })
    }

    /// Also refuse to encrypt to `recipients` (revoked in this operation but
    /// not yet persisted in the manifest).
    pub fn with_revoked(mut self, recipients: impl IntoIterator<Item = String>) -> Self {
        self.policy
            .get_or_insert_with(VaultPolicy::default)
            .revoked
            .extend(recipients);
        self
    }

    /// Re-reads the recipient policy from the saved `muster.toml`, keeping any
    /// revocations added with [`Vault::with_revoked`]. Call it after the
    /// manifest changed on disk (a newly approved machine becomes authorized).
    pub fn reload_policy(&mut self) -> Result<(), MusterError> {
        let config_dir = self.dir.parent().unwrap_or(&self.dir).to_path_buf();
        let extra = self.policy.take().map(|p| p.revoked).unwrap_or_default();
        self.policy = Manifest::vault_policy(&config_dir)?;
        if let Some(policy) = &mut self.policy {
            policy.revoked.extend(extra);
        }
        Ok(())
    }

    /// Records `actor` (a machine name) as author of later adds and rotations.
    pub fn with_actor(mut self, actor: Option<String>) -> Self {
        self.actor = actor;
        self
    }

    /// Adds a new secret. A new group is created for `recipients`; an existing
    /// group keeps its recipients (change them with [`Vault::reencrypt`]).
    pub fn add(
        &mut self,
        group: &str,
        name: &str,
        value: SecretValue,
        recipients: &[String],
        id: &Identity,
    ) -> Result<(), MusterError> {
        validate_segment("group", group)?;
        validate_segment("secret name", name)?;
        let mut data = if crate::platform::exists(&self.age_path(group))
            || crate::platform::exists(&self.meta_path(group))
        {
            self.ensure_pair(group)?;
            let data = self.read_verified_readers(group, id)?;
            self.verify_recipients(group, &data.recipients)?;
            self.verify_group_exact(group, &data.recipients)?;
            data
        } else {
            self.verify_recipients(group, recipients)?;
            self.verify_group_membership(group, recipients, true)?;
            GroupData {
                group: group.to_owned(),
                recipients: recipients.to_vec(),
                secrets: HashMap::new(),
            }
        };
        if data.secrets.contains_key(name) {
            return Err(MusterError::Usage(format!(
                "secret '{group}/{name}' already exists; rotate it instead"
            )));
        }
        let now = now();
        data.secrets.insert(
            name.to_owned(),
            SecretEntry {
                name: name.to_owned(),
                ciphertext_or_value: value.expose().to_owned(),
                created_at: now.clone(),
                updated_at: now,
                created_by: self.actor.clone(),
                updated_by: self.actor.clone(),
            },
        );
        self.write(group, &data)
    }

    pub fn get(&self, group: &str, name: &str, id: &Identity) -> Result<SecretValue, MusterError> {
        self.decrypt_group(group, id)?.get(name)
    }

    /// Every value of `group`, for [`DecryptedGroup::get`].
    pub(crate) fn decrypt_group(
        &self,
        group: &str,
        id: &Identity,
    ) -> Result<DecryptedGroup, MusterError> {
        self.read(group, id).map(DecryptedGroup)
    }

    pub fn rotate(
        &mut self,
        group: &str,
        name: &str,
        value: SecretValue,
        id: &Identity,
    ) -> Result<(), MusterError> {
        let mut data = self.read_verified_readers(group, id)?;
        self.verify_recipients(group, &data.recipients)?;
        self.verify_group_exact(group, &data.recipients)?;
        let entry = data
            .secrets
            .get_mut(name)
            .ok_or_else(|| not_found(group, name))?;
        entry.ciphertext_or_value.zeroize();
        entry.ciphertext_or_value = value.expose().to_owned();
        entry.updated_at = now();
        entry.updated_by = self.actor.clone();
        self.write(group, &data)
    }

    pub fn remove(&mut self, group: &str, name: &str, id: &Identity) -> Result<(), MusterError> {
        let mut data = self.read_verified_readers(group, id)?;
        self.verify_recipients(group, &data.recipients)?;
        self.verify_group_exact(group, &data.recipients)?;
        data.secrets
            .remove(name)
            .ok_or_else(|| not_found(group, name))?;
        self.write(group, &data)
    }

    /// Verifies that both `<group>.age` and `<group>.meta.json` exist. Fails
    /// closed with a Security error if either is missing, or an Operational
    /// error if neither exists.
    pub fn ensure_pair(&self, group: &str) -> Result<(), MusterError> {
        validate_segment("group", group)?;
        let age = self.age_path(group);
        let meta = self.meta_path(group);
        match (
            crate::platform::exists(&age),
            crate::platform::exists(&meta),
        ) {
            (true, true) => Ok(()),
            (false, false) => Err(MusterError::Operational(format!(
                "secret group '{group}' does not exist"
            ))),
            (true, false) => Err(MusterError::Security(format!(
                "vault group '{group}' is incomplete: missing metadata sidecar '{group}.meta.json'"
            ))),
            (false, true) => Err(MusterError::Security(format!(
                "vault group '{group}' is incomplete: missing ciphertext '{group}.age'"
            ))),
        }
    }

    /// Authentic readers and secret names of `group` decrypted with `id`.
    /// The plaintext sidecar is verified to exist but not trusted for readers.
    pub fn group_view(&self, group: &str, id: &Identity) -> Result<GroupView, MusterError> {
        self.ensure_pair(group)?;
        let data = self.read(group, id)?;
        let mut secrets: Vec<String> = data.secrets.keys().cloned().collect();
        secrets.sort();
        Ok(GroupView {
            readers: data.recipients,
            secrets,
        })
    }

    /// Verifies that `recipients` contains no revoked key, and, when the
    /// manifest defines fleet recipients, only known authorized keys.
    fn verify_recipients(&self, group: &str, recipients: &[String]) -> Result<(), MusterError> {
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        for r in recipients {
            if policy.revoked.contains(r) {
                return Err(MusterError::Security(format!(
                    "recipient '{r}' has been revoked"
                )));
            }
            if !policy.authorized.is_empty() && !policy.authorized.contains(r) {
                return Err(MusterError::Security(format!(
                    "recipient '{r}' is not authorized for group '{group}'"
                )));
            }
        }
        Ok(())
    }

    /// A reader may only re-encrypt `group` for the recipients the manifest
    /// assigns to it (plus the recovery key), not for any fleet machine.
    /// Without a manifest there is no governance to enforce.
    fn verify_group_membership(
        &self,
        group: &str,
        recipients: &[String],
        new_group: bool,
    ) -> Result<(), MusterError> {
        let config_dir = self.dir.parent().unwrap_or(&self.dir);
        if !crate::platform::exists(&config_dir.join(crate::manifest::FILE_NAME)) {
            return Ok(());
        }
        let manifest = Manifest::load(config_dir)?;
        let allowed = crate::team::group_recipients(&manifest, group);
        for r in recipients {
            if !allowed.contains(r) {
                return Err(MusterError::Security(format!(
                    "recipient '{r}' is not a reader of group '{group}' in muster.toml"
                )));
            }
        }
        if new_group && manifest.explicit_readers && !Self::same_readers(&allowed, recipients) {
            return Err(MusterError::Security(format!(
                "a new secret group '{group}' must include every reader assigned in muster.toml"
            )));
        }
        Ok(())
    }

    /// The recipients carried by a decrypted payload must be exactly what the
    /// signed manifest assigns to `group` (plus the recovery key): a write
    /// re-encrypts to that set, never to a set the payload brought along.
    fn verify_group_exact(&self, group: &str, carried: &[String]) -> Result<(), MusterError> {
        let config_dir = self.dir.parent().unwrap_or(&self.dir);
        if !crate::platform::exists(&config_dir.join(crate::manifest::FILE_NAME)) {
            return Ok(());
        }
        let manifest = Manifest::load(config_dir)?;
        let expected = crate::team::group_recipients(&manifest, group);
        if !Self::same_readers(&expected, carried) {
            return Err(MusterError::Security(format!(
                "the recipients of secret group '{group}' differ from the readers muster.toml \
                 assigns to it; nothing was written. Run `muster group rekey {group}` to \
                 re-encrypt it for exactly the signed readers"
            )));
        }
        Ok(())
    }

    fn same_readers(expected: &[String], actual: &[String]) -> bool {
        expected.iter().collect::<BTreeSet<_>>() == actual.iter().collect::<BTreeSet<_>>()
    }

    /// Metadata for every secret in `group`, sorted by name. Needs no identity.
    pub fn list(&self, group: &str) -> Result<Vec<SecretMeta>, MusterError> {
        let meta = self.read_meta(group)?;
        let mut list: Vec<SecretMeta> = meta
            .secrets
            .into_iter()
            .map(|s| SecretMeta {
                name: s.name,
                created_at: s.created_at,
                updated_at: s.updated_at,
                created_by: s.created_by,
                updated_by: s.updated_by,
                recipients: meta.recipients.clone(),
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(list)
    }

    /// Names of every group in the vault, sorted. Enumerates the union of
    /// `<group>.age` and `<group>.meta.json` so incomplete pairs are visible.
    pub fn groups(&self) -> Result<Vec<String>, MusterError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_err(&self.dir, e)),
        };
        let mut groups = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(|e| io_err(&self.dir, e))?;
            let file = entry.file_name();
            let file = file.to_string_lossy();
            if let Some(group) = file
                .strip_suffix(".meta.json")
                .or_else(|| file.strip_suffix(".age"))
            {
                groups.insert(group.to_owned());
            }
        }
        Ok(groups.into_iter().collect())
    }

    /// Current recipients (readers) of `group`, from metadata. Needs no identity.
    pub fn readers(&self, group: &str) -> Result<Vec<String>, MusterError> {
        Ok(self.read_meta(group)?.recipients)
    }

    /// Re-encrypts `group` for exactly `new_recipients`.
    pub fn reencrypt(
        &mut self,
        group: &str,
        new_recipients: &[String],
        id: &Identity,
    ) -> Result<(), MusterError> {
        self.verify_recipients(group, new_recipients)?;
        self.verify_group_membership(group, new_recipients, false)?;
        let mut data = self.read_verified_readers(group, id)?;
        data.recipients = new_recipients.to_vec();
        self.write(group, &data)
    }

    fn read_verified_readers(&self, group: &str, id: &Identity) -> Result<GroupData, MusterError> {
        self.ensure_pair(group)?;
        let data = self.read(group, id)?;
        let meta = self.read_meta(group)?;
        if meta.group != group
            || data.group != group
            || meta.recipients.iter().collect::<BTreeSet<_>>() != data.recipients.iter().collect()
        {
            return Err(MusterError::Security(format!(
                "vault metadata reader mismatch for group '{group}'"
            )));
        }
        Ok(data)
    }

    pub(crate) fn verify_readers(&self, group: &str, id: &Identity) -> Result<(), MusterError> {
        self.read_verified_readers(group, id).map(|_| ())
    }

    /// Resolves `native://<group>/<name>` from local files only.
    pub fn resolve(&self, reference: &str, id: &Identity) -> Result<SecretValue, MusterError> {
        let invalid = || {
            MusterError::Usage(format!(
                "invalid secret reference '{reference}': expected native://<group>/<name>"
            ))
        };
        let (group, name) = reference
            .strip_prefix(NATIVE_SCHEME)
            .and_then(|rest| rest.split_once('/'))
            .ok_or_else(invalid)?;
        if validate_segment("group", group).is_err()
            || validate_segment("secret name", name).is_err()
        {
            return Err(invalid());
        }
        self.get(group, name, id)
    }

    /// Integrity of every group: both files present, metadata readable, a
    /// valid age header and, when `id` is one of the group's readers, a
    /// successful decryption (values are dropped at once).
    pub fn verify(&self, id: Option<&Identity>) -> Result<Vec<Problem>, MusterError> {
        let entries = fs::read_dir(&self.dir).map_err(|e| io_err(&self.dir, e))?;
        let mut groups = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(|e| io_err(&self.dir, e))?;
            let file = entry.file_name();
            let file = file.to_string_lossy();
            if let Some(group) = file
                .strip_suffix(".meta.json")
                .or_else(|| file.strip_suffix(".age"))
            {
                groups.insert(group.to_owned());
            }
        }
        let mut problems = Vec::new();
        for group in groups {
            let (age_path, meta_path) = (self.age_path(&group), self.meta_path(&group));
            let mut problem = |path: &Path, message: String| {
                problems.push(Problem {
                    group: group.clone(),
                    path: path.to_path_buf(),
                    message,
                })
            };
            if !crate::platform::is_file(&age_path) {
                problem(
                    &meta_path,
                    format!("{group}.age is missing (metadata without ciphertext)"),
                );
                continue;
            }
            if !crate::platform::is_file(&meta_path) {
                problem(
                    &age_path,
                    format!("{group}.meta.json is missing (ciphertext without metadata)"),
                );
                continue;
            }
            let readers = match self.read_meta(&group) {
                Ok(meta) => meta.recipients,
                Err(e) => {
                    problem(&meta_path, e.to_string());
                    continue;
                }
            };
            let armored = match fs::read(&age_path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    problem(&age_path, io_err(&age_path, e).to_string());
                    continue;
                }
            };
            if let Err(e) = open_age(age::armor::ArmoredReader::new(&armored[..])) {
                problem(&age_path, format!("not a valid age file: {e}"));
                continue;
            }
            if let Some(id) = id.filter(|id| readers.contains(&id.recipient())) {
                if let Err(e) = self.read(&group, id) {
                    problem(
                        &age_path,
                        format!("this machine is a reader but cannot decrypt it: {e}"),
                    );
                }
            }
        }
        Ok(problems)
    }

    fn age_path(&self, group: &str) -> PathBuf {
        self.dir.join(format!("{group}.age"))
    }

    fn meta_path(&self, group: &str) -> PathBuf {
        self.dir.join(format!("{group}.meta.json"))
    }

    fn read_meta(&self, group: &str) -> Result<GroupMeta, MusterError> {
        validate_segment("group", group)?;
        let path = self.meta_path(group);
        let text = fs::read_to_string(&path).map_err(|e| io_err(&path, e))?;
        serde_json::from_str(&text).map_err(|e| MusterError::InvalidConfig {
            message: format!("corrupt vault metadata: {e}"),
            path: Some(path.display().to_string()),
        })
    }

    fn read(&self, group: &str, id: &Identity) -> Result<GroupData, MusterError> {
        validate_segment("group", group)?;
        let path = self.age_path(group);
        if !crate::platform::exists(&path) {
            return Err(MusterError::Operational(format!(
                "secret group '{group}' does not exist"
            )));
        }
        let armored = fs::read(&path).map_err(|e| io_err(&path, e))?;
        #[cfg(test)]
        DECRYPTIONS.set(DECRYPTIONS.get() + 1);
        let plaintext = decrypt(&armored, id)?;
        let data: GroupData =
            serde_json::from_slice(&plaintext).map_err(|e| MusterError::InvalidConfig {
                message: format!("corrupt vault group: {e}"),
                path: Some(path.display().to_string()),
            })?;
        // The ciphertext is untrusted input: bind it to the file it came from.
        if data.group != group {
            return Err(MusterError::Security(format!(
                "vault group binding mismatch: '{group}.age' holds another group's data"
            )));
        }
        for (key, entry) in &data.secrets {
            if *key != entry.name || validate_segment("secret name", key).is_err() {
                return Err(MusterError::Security(format!(
                    "vault group '{group}' holds a secret whose name does not match its key"
                )));
            }
        }
        Ok(data)
    }

    /// Paths always derive from the caller's validated `group`, never from
    /// the decrypted payload.
    fn write(&self, group: &str, data: &GroupData) -> Result<(), MusterError> {
        validate_segment("group", group)?;
        if data.group != group {
            return Err(MusterError::Security(format!(
                "refusing to write group data for '{}' into '{group}'",
                data.group
            )));
        }
        if let Some(policy) = &self.policy {
            for r in &data.recipients {
                if policy.revoked.contains(r) {
                    return Err(MusterError::Security(format!(
                        "refusing to encrypt group '{group}' to revoked recipient '{r}'"
                    )));
                }
            }
        }
        let plaintext = Zeroizing::new(
            serde_json::to_vec(data)
                .map_err(|e| MusterError::Operational(format!("cannot serialize group: {e}")))?,
        );
        write_atomic(
            &self.age_path(group),
            &encrypt(&plaintext, &data.recipients)?,
        )?;
        let meta = GroupMeta {
            group: data.group.clone(),
            recipients: data.recipients.clone(),
            secrets: data
                .secrets
                .values()
                .map(|s| EntryMeta {
                    name: s.name.clone(),
                    created_at: s.created_at.clone(),
                    updated_at: s.updated_at.clone(),
                    created_by: s.created_by.clone(),
                    updated_by: s.updated_by.clone(),
                })
                .collect(),
        };
        let json = serde_json::to_vec_pretty(&meta)
            .map_err(|e| MusterError::Operational(format!("cannot serialize metadata: {e}")))?;
        write_atomic(&self.meta_path(group), &json)
    }
}

/// The secret values of `group` from its armored ciphertext (e.g. as of an
/// older commit), decrypted with `id` and bound to `group` like a file read.
/// Values only live in memory; callers compare and re-encrypt them.
pub(crate) fn decrypt_values(
    group: &str,
    armored: &[u8],
    id: &Identity,
) -> Result<std::collections::BTreeMap<String, SecretValue>, MusterError> {
    validate_segment("group", group)?;
    let plaintext = decrypt(armored, id)?;
    let data: GroupData =
        serde_json::from_slice(&plaintext).map_err(|e| MusterError::InvalidConfig {
            message: format!("corrupt vault group: {e}"),
            path: Some(format!("{VAULT_DIR}/{group}.age")),
        })?;
    if data.group != group {
        return Err(MusterError::Security(format!(
            "vault group binding mismatch: '{group}.age' holds another group's data"
        )));
    }
    let mut values = std::collections::BTreeMap::new();
    for (key, entry) in &data.secrets {
        if *key != entry.name || validate_segment("secret name", key).is_err() {
            return Err(MusterError::Security(format!(
                "vault group '{group}' holds a secret whose name does not match its key"
            )));
        }
        values.insert(
            key.clone(),
            SecretValue::new(entry.ciphertext_or_value.clone()),
        );
    }
    Ok(values)
}

pub(crate) fn encrypt(plaintext: &[u8], recipients: &[String]) -> Result<Vec<u8>, MusterError> {
    if recipients.is_empty() {
        return Err(MusterError::Usage(
            "a secret group needs at least one recipient".into(),
        ));
    }
    let parsed = recipients
        .iter()
        .map(|r| {
            r.parse::<age::x25519::Recipient>()
                .map_err(|e| MusterError::Usage(format!("invalid age recipient '{r}': {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let encryptor =
        age::Encryptor::with_recipients(parsed.iter().map(|r| r as &dyn age::Recipient))
            .map_err(crypto_err)?;

    let mut out = Vec::new();
    let armor = age::armor::ArmoredWriter::wrap_output(&mut out, age::armor::Format::AsciiArmor)
        .map_err(crypto_err)?;
    let mut writer = encryptor.wrap_output(armor).map_err(crypto_err)?;
    writer.write_all(plaintext).map_err(crypto_err)?;
    writer
        .finish()
        .and_then(|armor| armor.finish())
        .map_err(crypto_err)?;
    Ok(out)
}

/// Opens an age file, reading its header line by line. `age::Decryptor::new`
/// asks for a few bytes at a time and parses the header again from its start
/// each time, which is slow for a group with many recipients.
fn open_age<R: BufRead>(input: R) -> Result<age::Decryptor<R>, age::DecryptError> {
    age::Decryptor::new_buffered(input).map_err(|e| match e {
        // A file cut short reads the same wherever the cut is, header included.
        age::DecryptError::Io(e) if e.kind() == ErrorKind::UnexpectedEof => {
            age::DecryptError::Io(std::io::Error::new(e.kind(), "failed to fill whole buffer"))
        }
        other => other,
    })
}

pub(crate) fn decrypt(armored: &[u8], id: &Identity) -> Result<Zeroizing<Vec<u8>>, MusterError> {
    let decryptor = open_age(age::armor::ArmoredReader::new(armored)).map_err(crypto_err)?;
    let mut reader = decryptor
        .decrypt(std::iter::once(id.as_age() as &dyn age::Identity))
        .map_err(|e| match e {
            age::DecryptError::NoMatchingKeys => MusterError::Security(NOT_A_RECIPIENT.into()),
            other => crypto_err(other),
        })?;
    let mut plaintext = Zeroizing::new(Vec::new());
    reader.read_to_end(&mut plaintext).map_err(crypto_err)?;
    Ok(plaintext)
}

/// Group and secret names become file names and reference segments.
pub(crate) fn validate_segment(kind: &str, value: &str) -> Result<(), MusterError> {
    let ok = !value.is_empty()
        && !value.starts_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if ok {
        Ok(())
    } else {
        Err(MusterError::Usage(format!(
            "invalid {kind} '{value}': use letters, digits, '_', '-' or '.'"
        )))
    }
}

/// Whether `age` and `meta` would pass [`Vault::verify`] as the files of
/// `group` (a candidate restore taken from the config repo's history).
pub fn group_files_valid(group: &str, age: &[u8], meta: &[u8], id: Option<&Identity>) -> bool {
    let Ok(meta) = serde_json::from_slice::<GroupMeta>(meta) else {
        return false;
    };
    if open_age(age::armor::ArmoredReader::new(age)).is_err() {
        return false;
    }
    match id.filter(|id| meta.recipients.contains(&id.recipient())) {
        Some(id) => decrypt(age, id)
            .ok()
            .and_then(|plain| serde_json::from_slice::<GroupData>(&plain).ok())
            .is_some_and(|data| data.group == group),
        None => true,
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), MusterError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(
        ".tmp-{}-{}",
        crate::platform::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = PathBuf::from(tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|e| io_err(path, e))?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| io_err(path, e))
}

fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("RFC 3339 formatting of the current UTC time cannot fail")
}

fn not_found(group: &str, name: &str) -> MusterError {
    MusterError::Operational(format!("secret '{group}/{name}' does not exist"))
}

fn crypto_err(e: impl std::fmt::Display) -> MusterError {
    MusterError::Security(format!("vault crypto error: {e}"))
}

fn io_err(path: &Path, e: std::io::Error) -> MusterError {
    MusterError::Operational(format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::armor::ArmoredReader;
    use age::x25519;
    use proptest::prelude::*;

    struct Sample {
        reader: x25519::Identity,
        outsider: x25519::Identity,
        armored: Vec<u8>,
        binary: Vec<u8>,
    }

    fn sample(recipients: usize) -> Sample {
        let ids: Vec<_> = (0..=recipients)
            .map(|_| x25519::Identity::generate())
            .collect();
        let readers: Vec<_> = ids[1..]
            .iter()
            .map(|id| id.to_public().to_string())
            .collect();
        let armored = encrypt(b"the values of one group", &readers).unwrap();
        let mut binary = Vec::new();
        ArmoredReader::new(&armored[..])
            .read_to_end(&mut binary)
            .unwrap();
        Sample {
            reader: ids[recipients].clone(),
            outsider: ids[0].clone(),
            armored,
            binary,
        }
    }

    /// The plaintext, or the step that failed with its error kind and message.
    fn outcome<R: Read>(
        opened: Result<age::Decryptor<R>, age::DecryptError>,
        id: &x25519::Identity,
    ) -> Result<Vec<u8>, String> {
        let text = |step: &str, e: age::DecryptError| match &e {
            age::DecryptError::Io(io) => format!("{step}: {:?}: {e}", io.kind()),
            _ => format!("{step}: {e}"),
        };
        let mut body = opened
            .map_err(|e| text("open", e))?
            .decrypt(std::iter::once(id as &dyn age::Identity))
            .map_err(|e| text("decrypt", e))?;
        let mut plaintext = Vec::new();
        body.read_to_end(&mut plaintext)
            .map_err(|e| format!("body: {:?}: {e}", e.kind()))?;
        Ok(plaintext)
    }

    fn unbuffered(file: &[u8], id: &x25519::Identity) -> Result<Vec<u8>, String> {
        outcome(age::Decryptor::new(ArmoredReader::new(file)), id)
    }

    fn buffered(file: &[u8], id: &x25519::Identity) -> Result<Vec<u8>, String> {
        outcome(open_age(ArmoredReader::new(file)), id)
    }

    /// One damage at a time, at every byte: the plaintext or the error must be
    /// what age's unbuffered parser gives. Returns every error seen.
    fn assert_same_outcomes(s: &Sample, file: &[u8]) -> BTreeSet<String> {
        let mut errors = BTreeSet::new();
        let mut check = |what: &str, at: usize, file: &[u8]| {
            for id in [&s.reader, &s.outsider] {
                let expected = unbuffered(file, id);
                assert_eq!(buffered(file, id), expected, "{what} at byte {at}");
                errors.extend(expected.err());
            }
        };
        for at in 0..=file.len() {
            check("cut", at, &file[..at]);
        }
        for at in 0..file.len() {
            for byte in [file[at] ^ 1, file[at] ^ 0x80, b'\n', b'A'] {
                let mut damaged = file.to_vec();
                damaged[at] = byte;
                check("changed", at, &damaged);
            }
            let mut damaged = file.to_vec();
            damaged.remove(at);
            check("removed", at, &damaged);
        }
        for tail in [&b"x"[..], b"\n", b" \r\n\n", b"garbage\n", file] {
            check("trailing", file.len(), &[file, tail].concat());
        }
        errors
    }

    fn assert_seen(errors: &BTreeSet<String>, expected: &[&str]) {
        for e in expected {
            assert!(
                errors.iter().any(|seen| seen.contains(e)),
                "no sample gave `{e}`: {errors:#?}"
            );
        }
    }

    #[test]
    fn an_intact_file_opens_for_its_readers_only() {
        let s = sample(3);
        for file in [&s.armored, &s.binary] {
            assert_eq!(
                buffered(file, &s.reader).unwrap(),
                b"the values of one group"
            );
            assert_eq!(buffered(file, &s.outsider), unbuffered(file, &s.outsider));
            assert!(buffered(file, &s.outsider).is_err());
        }
    }

    #[test]
    fn a_damaged_armored_file_fails_as_with_the_unbuffered_parser() {
        let s = sample(2);
        let errors = assert_same_outcomes(&s, &s.armored);
        assert_seen(
            &errors,
            &[
                "open: UnexpectedEof: failed to fill whole buffer",
                "open: InvalidData: ",
                "open: Header is invalid",
                "decrypt: Header MAC is invalid",
                "decrypt: No matching keys found",
                "body: InvalidData: ",
            ],
        );
    }

    #[test]
    fn a_damaged_binary_file_fails_as_with_the_unbuffered_parser() {
        let s = sample(2);
        let errors = assert_same_outcomes(&s, &s.binary);
        assert_seen(
            &errors,
            &[
                "open: UnexpectedEof: failed to fill whole buffer",
                "open: Header is invalid",
                "Have you tried upgrading to the latest version?",
                "decrypt: Header MAC is invalid",
                "decrypt: No matching keys found",
                "body: ",
            ],
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        // With several damages at once the two parsers may name a different
        // one; what must never differ is whether the file opens, and to what.
        #[test]
        fn several_damages_never_open_a_file_the_unbuffered_parser_rejects(
            armored in any::<bool>(),
            edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4),
        ) {
            let s = sample(2);
            let mut file = if armored { s.armored.clone() } else { s.binary.clone() };
            for (at, byte) in edits {
                let at = at.index(file.len());
                file[at] = byte;
            }
            for id in [&s.reader, &s.outsider] {
                prop_assert_eq!(buffered(&file, id).ok(), unbuffered(&file, id).ok());
            }
        }
    }

    struct CountingReader<'a, R> {
        inner: R,
        requests: &'a std::cell::Cell<usize>,
    }

    impl<R: Read> Read for CountingReader<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.requests.set(self.requests.get() + 1);
            self.inner.read(buf)
        }
    }

    impl<R: BufRead> BufRead for CountingReader<'_, R> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.requests.set(self.requests.get() + 1);
            self.inner.fill_buf()
        }

        fn consume(&mut self, amt: usize) {
            self.inner.consume(amt);
        }
    }

    /// age parses the header from its start after every request it makes, so
    /// the requests per recipient must stay at a few per line.
    #[test]
    fn a_header_is_requested_by_lines_not_by_bytes() {
        const RECIPIENTS: usize = 100;
        let s = sample(RECIPIENTS);
        let requests = std::cell::Cell::new(0);
        open_age(CountingReader {
            inner: ArmoredReader::new(&s.armored[..]),
            requests: &requests,
        })
        .map(|_| ())
        .unwrap();
        assert!(
            requests.get() < 8 * RECIPIENTS,
            "{} requests for {RECIPIENTS} recipients",
            requests.get()
        );
    }
}
