//! Offline `sync_transport` (see [`crate::offline`]): with no Cloud link
//! there is no Cloud pull or push, and no interrupted pull to recover.

use std::path::Path;

use crate::cloud_client::CloudLink;
use crate::context::Context;
use crate::errors::MusterError;

pub(crate) use crate::hash::is_canonical_object_id;

/// Outcome of a Cloud push. Unreachable: no [`CloudLink`] exists.
pub struct PushOutcome(crate::offline::Never);

impl PushOutcome {
    pub fn report(&self) -> serde_json::Value {
        match self.0 {}
    }
}

/// Outcome of a Cloud pull. Unreachable: no [`CloudLink`] exists.
pub struct PullOutcome(crate::offline::Never);

impl PullOutcome {
    pub fn label(self) -> &'static str {
        match self.0 {}
    }
}

pub fn push(_ctx: &mut Context, link: &CloudLink) -> Result<PushOutcome, MusterError> {
    link.absurd()
}

pub fn pull(_ctx: &mut Context, link: &CloudLink) -> Result<PullOutcome, MusterError> {
    link.absurd()
}

/// No Cloud pull ever ran, so none was interrupted.
pub fn pull_interrupted(_state_dir: &Path) -> bool {
    false
}

#[derive(Debug, PartialEq, Eq)]
pub enum PullRecovery {
    None,
    RolledBack(std::path::PathBuf),
    SetAside(String),
    LeftToUser { aside: String, operation: String },
}

pub fn recover_interrupted_pull(_state_dir: &Path) -> Result<PullRecovery, MusterError> {
    Ok(PullRecovery::None)
}
