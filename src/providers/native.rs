//! `native://group/name`: Muster's own age vault in the config repo, read
//! with this machine's identity.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{Description, Provider, ProviderError, ProviderErrorKind};
use crate::errors::MusterError;
use crate::identity::Identity;
use crate::secrets::{Scheme, SecretRef, SecretValue};
use crate::vault::{DecryptedGroup, Vault};

pub struct Native {
    config_dir: PathBuf,
    state_dir: PathBuf,
    identity: Option<Identity>,
    vault: Option<Vault>,
    groups: BTreeMap<String, Group>,
}

/// A group as it was on disk at its first use. Later references to it get this
/// same version, and cost no further read or decryption.
struct Group {
    /// The secrets its metadata lists.
    names: BTreeSet<String>,
    /// Its values, or why this machine may not read them.
    values: Result<DecryptedGroup, String>,
}

impl Native {
    pub fn new(config_dir: &Path, state_dir: &Path) -> Self {
        Self {
            config_dir: config_dir.to_owned(),
            state_dir: state_dir.to_owned(),
            identity: None,
            vault: None,
            groups: BTreeMap::new(),
        }
    }

    fn identity(&mut self) -> Result<&Identity, MusterError> {
        if self.identity.is_none() {
            let identity = Identity::load(&self.state_dir).map_err(|e| {
                ProviderError::new(
                    ProviderErrorKind::Unavailable,
                    format!("native vault: this machine has no usable identity ({e}); run `muster init` or `muster enroll`"),
                )
            })?;
            self.identity = Some(identity);
        }
        Ok(self.identity.as_ref().expect("just loaded"))
    }

    fn vault(&mut self) -> Result<&Vault, MusterError> {
        if self.vault.is_none() {
            self.vault = Some(Vault::open(&self.config_dir)?);
        }
        Ok(self.vault.as_ref().expect("just opened"))
    }

    /// The secrets listed in the group of `reference`, which must be one of them.
    fn listed(&mut self, reference: &SecretRef) -> Result<BTreeSet<String>, MusterError> {
        let (group, name) = path(reference);
        let vault = self.vault()?;
        if !vault.groups()?.iter().any(|g| g == group) {
            return Err(not_found(reference));
        }
        let names: BTreeSet<_> = vault.list(group)?.into_iter().map(|m| m.name).collect();
        if !names.contains(name) {
            return Err(not_found(reference));
        }
        Ok(names)
    }

    /// The group of `reference`, read on first use. A group that could not be
    /// read for another reason than access is tried again next time.
    fn group(&mut self, reference: &SecretRef) -> Result<&Group, MusterError> {
        let (group, _) = path(reference);
        if !self.groups.contains_key(group) {
            let names = self.listed(reference)?;
            self.vault()?;
            self.identity()?;
            let vault = self.vault.as_ref().expect("just opened");
            let identity = self.identity.as_ref().expect("just loaded");
            let values = match vault.decrypt_group(group, identity) {
                Ok(values) => Ok(values),
                Err(e) if !crate::vault::is_not_a_recipient(&e) => {
                    return Err(match e {
                        MusterError::Security(message) => unreadable(reference, &message),
                        other => other,
                    })
                }
                Err(_) => Err(crate::vault::NOT_A_RECIPIENT.to_owned()),
            };
            self.groups
                .insert(group.to_owned(), Group { names, values });
        }
        Ok(&self.groups[group])
    }
}

fn path(reference: &SecretRef) -> (&str, &str) {
    let [group, name] = reference.segments() else {
        unreachable!("SecretRef::parse guarantees native://<group>/<name>");
    };
    (group, name)
}

fn unreadable(reference: &SecretRef, message: &str) -> MusterError {
    ProviderError::new(
        ProviderErrorKind::Unauthorized,
        format!("native vault: cannot read {reference}: {message}"),
    )
    .into()
}

fn not_found(reference: &SecretRef) -> MusterError {
    ProviderError::new(
        ProviderErrorKind::NotFound,
        format!("secret {reference} does not exist in the vault"),
    )
    .into()
}

impl Provider for Native {
    fn describe(&self) -> Description {
        Description {
            scheme: Scheme::Native,
            name: "Muster vault",
            builtin: true,
            binary: None,
        }
    }

    fn check(&mut self) -> Result<(), MusterError> {
        self.identity()?;
        if !crate::platform::is_dir(&self.config_dir.join("vault")) {
            return Err(ProviderError::new(
                ProviderErrorKind::Unavailable,
                format!(
                    "native vault: {} has no vault; run `muster init`",
                    self.config_dir.display()
                ),
            )
            .into());
        }
        Ok(())
    }

    /// Metadata only: the secret is listed and this machine is one of its
    /// group's recipients. Nothing is decrypted.
    fn locate(&mut self, reference: &SecretRef) -> Result<bool, MusterError> {
        self.listed(reference)?;
        let mine = self.identity()?.recipient();
        if !self.vault()?.readers(path(reference).0)?.contains(&mine) {
            return Err(ProviderError::new(
                ProviderErrorKind::Unauthorized,
                format!("native vault: this machine is not a reader of {reference}"),
            )
            .into());
        }
        Ok(true)
    }

    fn resolve(&mut self, reference: &SecretRef) -> Result<SecretValue, MusterError> {
        let (_, name) = path(reference);
        let group = self.group(reference)?;
        if !group.names.contains(name) {
            return Err(not_found(reference));
        }
        match &group.values {
            Ok(values) => values.get(name),
            Err(message) => Err(unreadable(reference, message)),
        }
    }

    fn close(&mut self) {
        self.groups.clear();
        self.vault = None;
        self.identity = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::Providers;
    use crate::vault::DECRYPTIONS;

    struct Machine {
        dir: tempfile::TempDir,
        id: Identity,
    }

    impl Machine {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let id = Identity::generate();
            id.save(dir.path()).unwrap();
            Self { dir, id }
        }

        fn vault(&self) -> Vault {
            Vault::open(self.dir.path()).unwrap()
        }

        fn add_for(&self, reader: &Identity, group: &str, name: &str, value: &str) {
            let value = SecretValue::new(value.into());
            self.vault()
                .add(group, name, value, &[reader.recipient()], reader)
                .unwrap();
        }

        fn add(&self, group: &str, name: &str, value: &str) {
            self.add_for(&self.id, group, name, value);
        }

        fn rotate(&self, group: &str, name: &str, value: &str) {
            self.vault()
                .rotate(group, name, SecretValue::new(value.into()), &self.id)
                .unwrap();
        }

        fn providers(&self) -> Providers {
            Providers::new(self.dir.path(), self.dir.path())
        }
    }

    fn value(providers: &mut Providers, reference: &str) -> String {
        providers.resolve(reference).unwrap().expose().to_owned()
    }

    fn error(providers: &mut Providers, reference: &str) -> (&'static str, i32, String) {
        let e: MusterError = providers.resolve(reference).unwrap_err();
        (e.code(), e.exit_code(), e.to_string())
    }

    fn decryptions(run: impl FnOnce()) -> usize {
        let before = DECRYPTIONS.get();
        run();
        DECRYPTIONS.get() - before
    }

    /// Only a refusal is remembered. A file that was damaged when it was read,
    /// for example in the middle of a pull, is read again for the next secret.
    #[test]
    fn a_damaged_group_is_read_again_for_the_next_secret() {
        let machine = Machine::new();
        machine.add("app", "a", "one");
        machine.add("app", "b", "two");
        let file = machine.dir.path().join("vault/app.age");
        let whole = std::fs::read(&file).unwrap();
        let mut providers = machine.providers();
        std::fs::write(&file, &whole[..whole.len() / 2]).unwrap();
        let (code, _, text) = error(&mut providers, "native://app/a");
        assert_eq!(code, "provider_unauthorized", "{text}");
        assert!(text.contains("cannot read native://app/a"), "{text}");
        std::fs::write(&file, &whole).unwrap();
        assert_eq!(value(&mut providers, "native://app/b"), "two");
    }

    #[test]
    fn a_group_is_decrypted_once_however_many_of_its_secrets_are_resolved() {
        let machine = Machine::new();
        for i in 0..20 {
            machine.add("app", &format!("s{i}"), &format!("app-{i}"));
            machine.add("ci", &format!("s{i}"), &format!("ci-{i}"));
        }
        let mut providers = machine.providers();
        let count = decryptions(|| {
            for i in 0..20 {
                for group in ["app", "ci"] {
                    let reference = format!("native://{group}/s{i}");
                    assert_eq!(value(&mut providers, &reference), format!("{group}-{i}"));
                }
            }
        });
        assert_eq!(count, 2);
    }

    #[test]
    fn one_command_sees_one_version_of_a_group_and_the_next_one_the_new_values() {
        let machine = Machine::new();
        machine.add("app", "user", "old-user");
        machine.add("app", "password", "old-password");
        let mut command = machine.providers();
        assert_eq!(value(&mut command, "native://app/user"), "old-user");
        machine.rotate("app", "user", "new-user");
        machine.rotate("app", "password", "new-password");
        assert_eq!(value(&mut command, "native://app/password"), "old-password");

        let mut next = machine.providers();
        assert_eq!(value(&mut next, "native://app/user"), "new-user");
        assert_eq!(value(&mut next, "native://app/password"), "new-password");
    }

    #[test]
    fn closing_the_provider_forgets_what_it_read() {
        let machine = Machine::new();
        machine.add("app", "user", "old-user");
        let reference = SecretRef::parse("native://app/user").unwrap();
        let mut native = Native::new(machine.dir.path(), machine.dir.path());
        assert_eq!(native.resolve(&reference).unwrap().expose(), "old-user");
        machine.rotate("app", "user", "new-user");
        native.close();
        assert!(native.groups.is_empty() && native.vault.is_none() && native.identity.is_none());
        assert_eq!(native.resolve(&reference).unwrap().expose(), "new-user");
    }

    #[test]
    fn errors_name_their_own_reference_before_and_after_the_group_was_read() {
        let machine = Machine::new();
        machine.add("app", "a", "value-a");
        let missing = |reference: &str| {
            (
                "secret_not_found",
                1,
                format!("secret {reference} does not exist in the vault"),
            )
        };
        let mut providers = machine.providers();
        for _ in 0..2 {
            for reference in ["native://app/none", "native://nowhere/a"] {
                assert_eq!(error(&mut providers, reference), missing(reference));
            }
            assert_eq!(value(&mut providers, "native://app/a"), "value-a");
        }
    }

    #[test]
    fn an_unreadable_group_is_tried_once_and_fails_for_each_reference() {
        let machine = Machine::new();
        let other = Identity::generate();
        machine.add_for(&other, "theirs", "a", "value-a");
        machine.add_for(&other, "theirs", "b", "value-b");
        let mut providers = machine.providers();
        let count = decryptions(|| {
            for reference in ["native://theirs/a", "native://theirs/b"] {
                let message = format!(
                    "native vault: cannot read {reference}: \
                     this machine is not a recipient of the secret group"
                );
                assert_eq!(
                    error(&mut providers, reference),
                    ("provider_unauthorized", 5, message)
                );
            }
        });
        assert_eq!(count, 1);
        assert_eq!(
            error(&mut providers, "native://theirs/c").0,
            "secret_not_found"
        );
    }

    #[test]
    fn a_group_without_its_encrypted_file_is_looked_for_again() {
        let machine = Machine::new();
        machine.add("app", "a", "value-a");
        let (age, away) = (
            machine.dir.path().join("vault/app.age"),
            machine.dir.path().join("away"),
        );
        std::fs::rename(&age, &away).unwrap();
        let mut providers = machine.providers();
        assert_eq!(
            error(&mut providers, "native://app/a").2,
            "secret group 'app' does not exist"
        );
        std::fs::rename(&away, &age).unwrap();
        assert_eq!(value(&mut providers, "native://app/a"), "value-a");
    }

    #[test]
    fn without_an_identity_only_listed_secrets_ask_for_one() {
        let machine = Machine::new();
        machine.add("app", "a", "value-a");
        std::fs::remove_file(machine.dir.path().join("identity.txt")).unwrap();
        let mut providers = machine.providers();
        for _ in 0..2 {
            let (code, exit, message) = error(&mut providers, "native://app/a");
            assert_eq!((code, exit), ("provider_unavailable", 4));
            assert!(message.contains("this machine has no usable identity"));
            assert_eq!(
                error(&mut providers, "native://app/none").0,
                "secret_not_found"
            );
        }
    }
}
