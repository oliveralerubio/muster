//! Receives the OAuth redirect on `http://127.0.0.1:<port>/callback`
//! (RFC 8252 section 7.3, loopback interface redirection).

use std::time::Duration;

use crate::errors::MusterError;
use crate::secrets::SecretValue;

/// A one-shot loopback listener for one authorization attempt.
pub struct Listener {
    server: tiny_http::Server,
    port: u16,
}

impl Listener {
    /// Listen on `127.0.0.1:<port>` (`None`: a free port picked by the OS).
    pub fn bind(port: Option<u16>) -> Result<Self, MusterError> {
        let server = tiny_http::Server::http(("127.0.0.1", port.unwrap_or(0))).map_err(|e| {
            MusterError::Operational(format!(
                "cannot listen on 127.0.0.1:{} for the OAuth callback: {e}",
                port.unwrap_or(0)
            ))
        })?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .ok_or_else(|| MusterError::Operational("callback listener has no TCP port".into()))?;
        Ok(Self { server, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The redirect URI to register and to send: `http://127.0.0.1:<port>/callback`.
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Wait for the provider's redirect and return the authorization code.
    pub fn wait(
        &self,
        expected_state: &SecretValue,
        timeout: Duration,
    ) -> Result<String, MusterError> {
        let _ = (&self.server, expected_state, timeout);
        Err(MusterError::Operational("not implemented".into()))
    }
}
