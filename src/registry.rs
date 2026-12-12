//! The central command registry.
//!
//! Shared by the CLI, MCP server, web interface, and `muster schema`.
//! Subcommands use dotted names (e.g. `secret.add`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;

use crate::context::Context;
use crate::errors::MusterError;
use crate::secrets::SecretValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamKind {
    String,
    Bool,
    Int,
    List,
    /// A secret value: never in argv, `cli_line`, audit, envelopes or Debug.
    /// Adapters fill it out of band (CLI stdin, web body); see [`Params::set_secret`].
    Secret,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParamSpec {
    pub name: &'static str,
    pub about: &'static str,
    pub kind: ParamKind,
    pub required: bool,
    /// Taken by position (`muster approve bob`) instead of `--name`.
    pub positional: bool,
}

/// One operation. `handler` never prints, exits or reads stdin: it returns the
/// envelope `result` and reports through `ctx` (`ctx.diag`, `ctx.confirm`).
#[derive(Serialize)]
pub struct CommandSpec {
    pub name: &'static str,
    pub about: &'static str,
    pub params: &'static [ParamSpec],
    pub mutating: bool,
    #[serde(skip)]
    pub handler: fn(&mut Context, &Params) -> Result<Value, MusterError>,
}

/// Fleet access is the default; only explicitly listed local operations (the
/// Cloud account, this machine's own binary) may run without consulting or
/// recovering fleet state.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CommandScope {
    Fleet,
    LocalAccount,
}

impl CommandSpec {
    pub fn scope(&self) -> CommandScope {
        match self.name {
            "cloud.status"
            | "cloud.unlink"
            | "cloud.login"
            | "cloud.logout"
            | "cloud.workspaces"
            | "cloud.export"
            | "cloud.proposals"
            | "cloud.proposals.list"
            | "cloud.proposals.resolve"
            | "completion"
            | "self.update"
            | "version" => CommandScope::LocalAccount,
            _ => CommandScope::Fleet,
        }
    }
}

/// Typed accessor over parsed command parameters.
#[derive(Debug, Default, Clone)]
pub struct Params {
    values: HashMap<String, Value>,
    /// Out-of-band secret input: not serialisable, redacted by `Debug`, and
    /// consumed at most once so the plaintext leaves this slot as soon as used.
    secret: SecretSlot,
}

#[derive(Default, Clone)]
struct SecretSlot(Arc<Mutex<Option<SecretValue>>>);

impl std::fmt::Debug for SecretSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Params {
    /// Hand the adapter-supplied secret to the command (web body, tests).
    pub fn set_secret(&mut self, value: SecretValue) {
        *self.secret.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    }

    /// Take the secret supplied by the adapter, if any (single use).
    pub fn take_secret(&self) -> Option<SecretValue> {
        self.secret
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn set(&mut self, name: impl Into<String>, value: Value) {
        self.values.insert(name.into(), value);
    }

    pub fn get_string(&self, name: &str) -> Option<&str> {
        self.values.get(name).and_then(|v| v.as_str())
    }

    pub fn get_bool(&self, name: &str) -> bool {
        self.values
            .get(name)
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn get_int(&self, name: &str) -> Option<i64> {
        self.values.get(name).and_then(|v| v.as_i64())
    }

    pub fn get_list(&self, name: &str) -> Vec<String> {
        self.values
            .get(name)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Every command Muster knows. Register new commands here.
pub static COMMANDS: &[CommandSpec] = &[
    #[cfg(feature = "native")]
    crate::commands::cloud::LINK,
    #[cfg(feature = "native")]
    crate::commands::cloud::WORKSPACES,
    #[cfg(feature = "native")]
    crate::commands::cloud::LOGIN,
    #[cfg(feature = "native")]
    crate::commands::cloud::LOGOUT,
    #[cfg(feature = "native")]
    crate::commands::cloud::EXPORT,
    #[cfg(feature = "native")]
    crate::commands::cloud::STATUS,
    #[cfg(feature = "native")]
    crate::commands::cloud::UNLINK,
    #[cfg(feature = "native")]
    crate::commands::cloud::PROPOSALS,
    #[cfg(feature = "native")]
    crate::commands::cloud::PROPOSALS_LIST,
    #[cfg(feature = "native")]
    crate::commands::cloud::PROPOSALS_RESOLVE,
    crate::commands::provider::LIST,
    crate::commands::provider::ADD,
    crate::commands::provider::RM,
    crate::commands::provider::LOGIN,
    crate::commands::provider::USE,
    crate::commands::agents::SPEC,
    crate::commands::agents::LIST_SPEC,
    crate::commands::agents::APPLY_SPEC,
    crate::commands::agents::INSTALL_SPEC,
    crate::commands::agents::DEFINITIONS_SPEC,
    crate::commands::agents::DEFINITIONS_UPDATE_SPEC,
    crate::commands::init::SPEC,
    crate::commands::schema::SPEC,
    crate::commands::status::SPEC,
    crate::commands::why::SPEC,
    crate::commands::sync::SPEC,
    crate::commands::plan::SPEC,
    crate::commands::effective::SPEC,
    crate::commands::plan::ROLLBACK_SPEC,
    crate::commands::enroll::SPEC,
    crate::commands::join::SPEC,
    crate::commands::invite::SPEC,
    #[cfg(feature = "native")]
    crate::commands::hub::INVITE,
    #[cfg(feature = "native")]
    crate::commands::hub::START,
    #[cfg(feature = "native")]
    crate::commands::hub::SERVE,
    crate::commands::approve::SPEC,
    crate::commands::reject::SPEC,
    crate::commands::revoke::SPEC,
    crate::commands::machine::LIST,
    crate::commands::machine::ADD,
    crate::commands::machine::ASSIGN,
    crate::commands::isolate::SPEC,
    crate::commands::machine::SYNC,
    crate::commands::machine::RM,
    crate::commands::secret::ADD,
    crate::commands::secret::PROMPT,
    crate::commands::secret::LIST,
    crate::commands::secret::ALLOW,
    crate::commands::secret::CLOUD_ENABLE,
    crate::commands::secret::CLOUD_DISABLE,
    crate::commands::secret::ROTATE,
    crate::commands::secret::RM,
    crate::commands::secret::GET,
    crate::commands::secret::RUN,
    crate::commands::secret::EXEC,
    crate::commands::secret::CHECK,
    crate::commands::secret::REQUESTS,
    crate::commands::secret::APPROVE,
    crate::commands::secret::DENY,
    crate::commands::secret::LEASES,
    crate::commands::secret::REVOKE,
    #[cfg(feature = "native")]
    crate::commands::connection::PROVIDERS,
    #[cfg(feature = "native")]
    crate::commands::connection::APP,
    #[cfg(feature = "native")]
    crate::commands::connection::ADD,
    #[cfg(feature = "native")]
    crate::commands::connection::LIST,
    #[cfg(feature = "native")]
    crate::commands::connection::RM,
    #[cfg(feature = "native")]
    crate::commands::secret_fetch::FETCH,
    #[cfg(feature = "native")]
    crate::commands::secret_fetch::SERVICES,
    crate::commands::remote_agent::ADD,
    crate::commands::remote_agent::LIST,
    crate::commands::remote_agent::REVOKE,
    crate::commands::skill::LIST,
    crate::commands::skill::ADD,
    crate::commands::skill::CHECK,
    crate::commands::skill::IMPORT,
    crate::commands::skill::AUTO_UPDATE,
    crate::commands::skill::CUSTOMIZE,
    crate::commands::skill::PIN,
    crate::commands::skill::UPDATE,
    crate::commands::skill::RM,
    crate::commands::skill::FILE_GET,
    crate::commands::skill::FILE_SET,
    crate::commands::skill::FILE_LIST,
    crate::commands::skill::FILES_LIST,
    crate::commands::member::ADD,
    crate::commands::member::APPROVE,
    crate::commands::member::REJECT,
    crate::commands::member::LIST,
    crate::commands::member::ROLE_SPEC,
    crate::commands::member::PROFILE,
    crate::commands::member::RM,
    crate::commands::group::CREATE,
    crate::commands::group::LIST,
    crate::commands::group::GRANT,
    crate::commands::group::REVOKE,
    crate::commands::group::REKEY,
    crate::commands::profile::LIST,
    crate::commands::profile::SHOW,
    crate::commands::profile::SET,
    crate::commands::profile::RM,
    crate::commands::mcp_server::LIST,
    crate::commands::mcp_server::ADD,
    crate::commands::mcp_server::RM,
    crate::commands::mcp_server::BUILTIN,
    crate::commands::mcp_server::REVEAL,
    crate::commands::schedule::ENABLE,
    crate::commands::schedule::DISABLE,
    crate::commands::schedule::STATUS,
    crate::commands::self_update::UPDATE,
    crate::commands::doctor::SPEC,
    crate::commands::import::AGENTS,
    crate::commands::import::BWS,
    crate::commands::import::CHEZMOI,
    crate::commands::import::CUARTEL,
    #[cfg(feature = "native")]
    crate::commands::ui::SPEC,
    crate::commands::uninstall::SPEC,
    crate::commands::proposal::CREATE,
    crate::commands::proposal::ACCEPT,
    crate::commands::proposal::LIST,
    crate::commands::toggle::ENABLE,
    crate::commands::toggle::DISABLE,
    #[cfg(feature = "native")]
    crate::mcp::SPEC,
    crate::commands::usage::SPEC,
    crate::commands::trust::SHOW,
    crate::commands::trust::RESIGN,
    crate::commands::trust::COSIGN,
    crate::commands::trust::CHECKPOINT,
    crate::commands::history::SPEC,
    #[cfg(feature = "native")]
    crate::commands::completion::SPEC,
    crate::commands::version::SPEC,
];

pub fn find(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.name == name)
}

/// Machine-readable command list (`muster schema`, MCP, web).
pub fn commands_json() -> Value {
    serde_json::to_value(COMMANDS).expect("commands serialize")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_slot_is_redacted_in_debug_and_single_use() {
        let mut params = Params::default();
        params.set_secret(SecretValue::new("registry-unit-secret".into()));
        assert!(!format!("{params:?}").contains("registry-unit-secret"));
        assert_eq!(
            params
                .take_secret()
                .map(|s| s.expose().to_owned())
                .as_deref(),
            Some("registry-unit-secret")
        );
        assert!(params.take_secret().is_none());
    }
}
