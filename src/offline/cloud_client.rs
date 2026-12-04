//! Offline `cloud_client` (see [`crate::offline`]): no machine is linked.

use std::path::Path;

use crate::errors::MusterError;
use crate::offline::Never;
use crate::signing::Signer;

/// A Cloud link. None can exist without the network transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudLink {
    pub endpoint: String,
    pub workspace: String,
    pub device: String,
    never: Never,
}

impl CloudLink {
    /// Never linked.
    pub fn load(_state_dir: &Path) -> Result<Option<Self>, MusterError> {
        Ok(None)
    }

    /// A link cannot exist, so code holding one is unreachable.
    pub(crate) fn absurd(&self) -> ! {
        match self.never {}
    }
}

/// A Cloud login. None can exist without the network transport.
#[derive(Debug, Clone)]
pub struct CloudAccount {
    pub endpoint: String,
    pub account_id: String,
    never: Never,
}

impl CloudAccount {
    pub fn load(_state_dir: &Path) -> Result<Self, MusterError> {
        Err(MusterError::Operational(
            "Cloud account not available; run muster cloud login".into(),
        ))
    }
}

pub fn submit_enrollment_proposal(
    _state_dir: &Path,
    link: &CloudLink,
    _request: &serde_json::Value,
    _idempotency_key: &str,
) -> Result<String, MusterError> {
    link.absurd()
}

pub fn fetch_open_enrollment_proposal(
    _state_dir: &Path,
    _config_dir: &Path,
    link: &CloudLink,
    _name: &str,
) -> Result<Option<String>, MusterError> {
    link.absurd()
}

pub fn fetch_agent_key(
    account: &CloudAccount,
    _workspace: &str,
) -> Result<crate::cloud_protocol::AgentKeyResponse, MusterError> {
    match account.never {}
}

pub(crate) fn device_request(
    link: &CloudLink,
    _signer: &Signer,
    _method: &str,
    _path: &str,
    _body: &[u8],
    _base_revision: &str,
    _idempotency_key: &str,
) -> Result<(u16, Vec<u8>), MusterError> {
    link.absurd()
}
