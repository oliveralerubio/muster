use std::collections::VecDeque;
use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::context::Context;
use crate::fleet_state::TrustAnchor;
use crate::output::{Diagnostic, Severity};

mod delivery;
mod governance;

use delivery::Destination;
use governance::{Alert, Boundary};

const CONFIG: &str = "security-alerts.toml";
const JOURNAL: &str = "security-alerts.json";
const JOURNAL_LOCK: &str = "security-alerts.lock";
const DELIVERY_LOCK: &str = "security-alerts-delivery.lock";
const MAX_CONFIG: u64 = 8 * 1024;
const DELIVERY_BUDGET: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: u64 = 60;

pub(crate) struct Observer {
    state_dir: PathBuf,
    config: ConfigStamp,
    destination: Destination,
}

impl Observer {
    pub(crate) fn start(ctx: &mut Context) -> Option<Self> {
        if ctx.dry_run {
            return None;
        }
        let observer = match Self::load(ctx) {
            Ok(observer) => observer?,
            Err(()) => {
                warn(
                    ctx,
                    "security_alerts_config",
                    "cannot use the local security-alerts.toml configuration",
                );
                return None;
            }
        };
        observer.capture(ctx, false).ok()?;
        Some(observer)
    }

    fn load(ctx: &Context) -> Result<Option<Self>, ()> {
        let path = ctx.state_dir.join(CONFIG);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        let state_dir = ctx.state_dir.canonicalize().map_err(|_| ())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&state_dir)
                .map_err(|_| ())?
                .permissions()
                .mode()
                & 0o022
                != 0
            {
                return Err(());
            }
        }
        if ctx
            .config_dir
            .canonicalize()
            .is_ok_and(|repo| state_dir.starts_with(repo))
        {
            return Err(());
        }
        let stamp = ConfigStamp::private_file(&metadata)?;
        let file = File::open(&path).map_err(|_| ())?;
        if ConfigStamp::private_file(&file.metadata().map_err(|_| ())?)? != stamp {
            return Err(());
        }
        let mut text = String::new();
        file.take(MAX_CONFIG + 1)
            .read_to_string(&mut text)
            .map_err(|_| ())?;
        if text.len() as u64 > MAX_CONFIG {
            return Err(());
        }
        let destination = Destination::parse(&text)?;
        Ok(Some(Self {
            state_dir,
            config: stamp,
            destination,
        }))
    }

    pub(crate) fn record(&self, ctx: &mut Context) {
        let rejoined = ctx
            .diagnostics()
            .iter()
            .any(|diag| diag.code == "fleet_rejoined");
        let _ = self.capture(ctx, rejoined);
    }

    fn capture(&self, ctx: &mut Context, rejoined: bool) -> Result<(), ()> {
        self.update(|journal| {
            if !self.config_is_current() {
                return Ok(false);
            }
            let pin = TrustAnchor::load(&self.state_dir).map_err(|_| ())?;
            journal.observe(&self.config, pin.as_ref(), rejoined)
        })
        .inspect_err(|()| {
            warn(
                ctx,
                "security_alerts_record",
                "cannot record security alerts in local state",
            )
        })
    }

    pub(crate) fn deliver(&self, ctx: &mut Context) {
        if self.flush().is_err() {
            warn(
                ctx,
                "security_alerts_delivery",
                "security alert delivery failed and will be retried",
            );
        }
    }

    fn flush(&self) -> Result<(), ()> {
        if !self.config_is_current() || Journal::load(&self.state_dir)?.pending.is_empty() {
            return Ok(());
        }
        let file = open_lock(&self.state_dir.join(DELIVERY_LOCK))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(_)) => return Err(()),
        }
        let deadline = Instant::now() + DELIVERY_BUDGET;
        while self.config_is_current() {
            let journal = Journal::load(&self.state_dir)?;
            let Some(alert) = journal.ready(now(), &self.config) else {
                break;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let delivered = self.destination.deliver(alert, remaining);
            self.update(|journal| Ok(journal.finish(&alert.id, delivered, &self.config, now())))?;
            if !delivered {
                return Err(());
            }
        }
        Ok(())
    }

    fn config_is_current(&self) -> bool {
        fs::symlink_metadata(self.state_dir.join(CONFIG))
            .ok()
            .and_then(|metadata| ConfigStamp::private_file(&metadata).ok())
            .as_ref()
            == Some(&self.config)
    }

    fn update(&self, update: impl FnOnce(&mut Journal) -> Result<bool, ()>) -> Result<(), ()> {
        let file = open_lock(&self.state_dir.join(JOURNAL_LOCK))?;
        file.lock().map_err(|_| ())?;
        let mut journal = Journal::load(&self.state_dir)?;
        if update(&mut journal)? {
            let bytes = serde_json::to_vec(&journal).map_err(|_| ())?;
            crate::vault::write_atomic(&self.state_dir.join(JOURNAL), &bytes).map_err(|_| ())?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone)]
struct ConfigStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: [i64; 2],
}

impl ConfigStamp {
    fn private_file(metadata: &Metadata) -> Result<Self, ()> {
        if !metadata.file_type().is_file() || metadata.len() > MAX_CONFIG {
            return Err(());
        }
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        #[cfg(unix)]
        if metadata.permissions().mode() & 0o077 != 0 || metadata.nlink() != 1 {
            return Err(());
        }
        Ok(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: [metadata.ctime(), metadata.ctime_nsec()],
        })
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Journal {
    config: Option<ConfigStamp>,
    baseline: Option<Boundary>,
    pending: VecDeque<Alert>,
    retry_at: u64,
}

impl Journal {
    fn load(state_dir: &Path) -> Result<Self, ()> {
        match fs::read(state_dir.join(JOURNAL)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| ()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err(()),
        }
    }

    fn observe(
        &mut self,
        config: &ConfigStamp,
        pin: Option<&TrustAnchor>,
        rejoined: bool,
    ) -> Result<bool, ()> {
        let replaced = self.config.as_ref() != Some(config);
        if replaced {
            self.config = Some(config.clone());
            self.retry_at = 0;
        }
        let unchanged = match (self.baseline.as_ref(), pin) {
            (Some(old), Some(pin)) => old.matches(pin),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return Ok(replaced);
        }
        let boundary = pin.map(Boundary::new).transpose()?;
        if !replaced && !rejoined {
            if let Some(alert) = self
                .baseline
                .as_ref()
                .zip(boundary.as_ref())
                .and_then(|(old, new)| old.alert(new))
            {
                self.pending.push_back(alert);
            }
        }
        self.baseline = boundary;
        Ok(true)
    }

    fn ready(&self, now: u64, config: &ConfigStamp) -> Option<&Alert> {
        if self.config.as_ref() != Some(config)
            || (1..=RETRY_INTERVAL).contains(&self.retry_at.saturating_sub(now))
        {
            return None;
        }
        self.pending.front()
    }

    fn finish(&mut self, id: &str, delivered: bool, config: &ConfigStamp, now: u64) -> bool {
        if self.pending.front().is_none_or(|first| first.id != id) {
            return false;
        }
        if delivered {
            self.pending.pop_front();
            self.retry_at = 0;
            true
        } else if self.config.as_ref() == Some(config) {
            self.retry_at = now.saturating_add(RETRY_INTERVAL);
            true
        } else {
            false
        }
    }
}

fn open_lock(path: &Path) -> Result<File, ()> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map_err(|_| ())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn warn(ctx: &mut Context, code: &str, message: &str) {
    ctx.diag(Diagnostic::new(Severity::Warning, code, message));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Globals;
    use crate::fleet_state::{governance_content, governance_digest};
    use crate::manifest::{Machine, Manifest, Member, MemberStatus, Role};
    use serde_json::json;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, Context) {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let state_dir = dir.path().join("state");
        fs::create_dir(&config_dir).unwrap();
        crate::lock::create_private_dir(&state_dir).unwrap();
        let mut ctx = Context::new(Globals {
            config: Some(config_dir),
            ..Globals::default()
        })
        .unwrap();
        ctx.state_dir = state_dir;
        (dir, ctx)
    }

    fn configure(ctx: &Context) {
        crate::vault::write_atomic(
            &ctx.state_dir.join(CONFIG),
            b"destination = 'webhook'\nurl = 'https://example.invalid/alerts'\n",
        )
        .unwrap();
    }

    fn pin(epoch: u64, manifest: &Manifest) -> TrustAnchor {
        TrustAnchor {
            epoch,
            payload_hash: format!("{epoch:064x}"),
            governance: governance_digest(manifest).unwrap(),
            admins: Vec::new(),
            writers: Vec::new(),
            tofu: false,
            vault: Default::default(),
            vault_meta: Default::default(),
            snapshot: Some(governance_content(manifest)),
        }
    }

    fn machine() -> Machine {
        Machine {
            recipient: "private-recipient".into(),
            signing_key: None,
            platform: "linux-x86_64".into(),
            muster_version: "0.2.0".into(),
            agents: Vec::new(),
            host: None,
            last_sync: None,
            role: None,
            profile: None,
            applied_profile: None,
        }
    }

    #[test]
    fn disabled_and_dry_run_leave_no_alert_state() {
        let (_dir, mut ctx) = fixture();
        assert!(Observer::start(&mut ctx).is_none());
        configure(&ctx);
        ctx.dry_run = true;
        assert!(Observer::start(&mut ctx).is_none());
        assert!(!ctx.state_dir.join(JOURNAL).exists());
        assert!(ctx.diagnostics().is_empty());
    }

    #[test]
    fn a_local_pin_is_the_only_source_of_alerts() {
        let (_dir, mut ctx) = fixture();
        configure(&ctx);
        let mut manifest = Manifest::default();
        pin(40, &manifest).save(&ctx.state_dir).unwrap();
        let observer = Observer::start(&mut ctx).unwrap();
        assert!(Journal::load(&ctx.state_dir).unwrap().pending.is_empty());

        manifest.machines.insert("private-name".into(), machine());
        manifest.save(&ctx.config_dir).unwrap();
        observer.record(&mut ctx);
        assert!(Journal::load(&ctx.state_dir).unwrap().pending.is_empty());

        // Model a pin published by an authenticated pull, including after a
        // command stopped between publishing the pin and recording the alert.
        pin(42, &manifest).save(&ctx.state_dir).unwrap();
        let observer = Observer::start(&mut ctx).unwrap();
        observer.record(&mut ctx);
        let contents = fs::read_to_string(ctx.state_dir.join(JOURNAL)).unwrap();
        assert!(!contents.contains("private-name"));
        assert!(!contents.contains("private-recipient"));
        let mut journal = Journal::load(&ctx.state_dir).unwrap();
        assert_eq!(journal.pending.len(), 1);
        let alert = serde_json::to_value(journal.pending.front().unwrap()).unwrap();
        assert_eq!(alert["epoch"], 42);
        assert_eq!(alert["changes"], json!({"machine_enrolled": 1}));

        let id = journal.ready(20, &observer.config).unwrap().id.clone();
        assert!(journal.finish(&id, false, &observer.config, 20));
        let mut restored: Journal =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(restored.ready(79, &observer.config).is_none());
        assert_eq!(restored.ready(80, &observer.config).unwrap().id, id);
        assert!(restored.finish(&id, true, &observer.config, 80));
        assert!(restored.pending.is_empty());

        pin(43, &manifest).save(&ctx.state_dir).unwrap();
        observer.record(&mut ctx);
        assert_eq!(Journal::load(&ctx.state_dir).unwrap().pending.len(), 1);
    }

    #[test]
    fn reports_revocation_and_permissions_together() {
        let mut manifest = Manifest::default();
        manifest.machines.insert("retired".into(), machine());
        manifest.members.insert(
            "colleague".into(),
            Member {
                status: MemberStatus::Active,
                ..Member::default()
            },
        );
        let old = Boundary::new(&pin(3, &manifest)).unwrap();
        let removed = manifest.machines.remove("retired").unwrap();
        manifest.revoked_recipients.push(removed.recipient);
        manifest.members.get_mut("colleague").unwrap().role = Role::Admin;
        manifest.explicit_readers = true;
        let new = Boundary::new(&pin(4, &manifest)).unwrap();
        let alert = serde_json::to_value(old.alert(&new).unwrap()).unwrap();
        assert_eq!(
            alert["changes"],
            json!({
                "machine_removed": 1, "member_access_changed": 1, "group_access_changed": 1, "revocations_changed": 1
            })
        );
    }

    #[test]
    fn installing_config_and_rejoining_establish_baselines() {
        let (_dir, mut ctx) = fixture();
        let mut manifest = Manifest::default();
        configure(&ctx);
        let observer = Observer::start(&mut ctx).unwrap();
        pin(200, &manifest).save(&ctx.state_dir).unwrap();
        observer.record(&mut ctx);
        assert!(Journal::load(&ctx.state_dir).unwrap().pending.is_empty());

        manifest.machines.insert("other-fleet".into(), machine());
        pin(300, &manifest).save(&ctx.state_dir).unwrap();
        ctx.diag(Diagnostic::new(
            Severity::Warning,
            "fleet_rejoined",
            "different fleet",
        ));
        observer.record(&mut ctx);
        assert!(Journal::load(&ctx.state_dir).unwrap().pending.is_empty());

        fs::remove_file(ctx.state_dir.join(CONFIG)).unwrap();
        assert!(Observer::start(&mut ctx).is_none());
        manifest.machines.clear();
        pin(301, &manifest).save(&ctx.state_dir).unwrap();
        crate::vault::write_atomic(
            &ctx.state_dir.join(CONFIG),
            b"destination = 'ntfy'\nurl = 'https://example.invalid/alerts'\n",
        )
        .unwrap();
        let _new = Observer::start(&mut ctx).unwrap();
        assert!(Journal::load(&ctx.state_dir).unwrap().pending.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_repo_cannot_supply_the_local_configuration_through_a_link() {
        let (_dir, mut ctx) = fixture();
        let config = ctx.config_dir.join(CONFIG);
        crate::vault::write_atomic(
            &config,
            b"destination = 'webhook'\nurl = 'https://example.invalid/alerts'",
        )
        .unwrap();
        let local = ctx.state_dir.join(CONFIG);
        std::os::unix::fs::symlink(&config, &local).unwrap();
        assert!(Observer::start(&mut ctx).is_none());
        fs::remove_file(&local).unwrap();
        fs::hard_link(&config, &local).unwrap();
        assert!(Observer::start(&mut ctx).is_none());
        assert!(!ctx.state_dir.join(JOURNAL).exists());
    }
}
