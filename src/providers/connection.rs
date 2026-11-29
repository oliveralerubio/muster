//! `oauth://<id>` references: OAuth connections. Locating one renews its
//! token when needed; resolving one to plaintext is always refused, because
//! the access token never leaves Muster (`secret_fetch` uses it instead).

use std::path::{Path, PathBuf};

use crate::errors::MusterError;
use crate::providers::{Description, Provider};
use crate::secrets::{Scheme, SecretRef, SecretValue};

pub struct Connection {
    config_dir: PathBuf,
    state_dir: PathBuf,
}

impl Connection {
    pub fn new(config_dir: &Path, state_dir: &Path) -> Self {
        Self {
            config_dir: config_dir.to_owned(),
            state_dir: state_dir.to_owned(),
        }
    }
}

/// The error for any attempt to read a connection's token as plaintext.
pub fn not_revealable(reference: &str) -> MusterError {
    MusterError::Security(format!(
        "the access token of {reference} never leaves Muster: an agent uses the connection \
         through the `secret_fetch` MCP tool, which makes the HTTP request for it"
    ))
    .with_diagnostic("connection_token_not_revealable", None)
}

impl Provider for Connection {
    fn describe(&self) -> Description {
        Description {
            scheme: Scheme::Oauth,
            name: "OAuth connection",
            builtin: true,
            binary: None,
        }
    }

    fn check(&mut self) -> Result<(), MusterError> {
        Ok(())
    }

    /// Confirms the connection is usable here, renewing its access token
    /// first when it is about to expire. The token is dropped unread.
    fn locate(&mut self, reference: &SecretRef) -> Result<bool, MusterError> {
        let local = crate::connections::Local::open(&self.config_dir, &self.state_dir)?;
        let token = crate::connections::credential_for(&local.connections(), reference.as_str())?;
        Ok(token.is_some())
    }

    fn resolve(&mut self, reference: &SecretRef) -> Result<SecretValue, MusterError> {
        Err(not_revealable(reference.as_str()))
    }
}
