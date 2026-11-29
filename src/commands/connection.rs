//! `muster connection`: connect accounts through OAuth ("connect with ...")
//! so agents use them without anyone copying an API key.

use serde_json::Value;

use crate::context::Context;
use crate::errors::MusterError;
use crate::registry::{CommandSpec, ParamKind, ParamSpec, Params};

pub const APP: CommandSpec = CommandSpec {
    name: "connection.app",
    about: "Store the client id and client secret of your OAuth app for a provider (stdin or a \
            graphical prompt, never arguments)",
    params: &[
        ParamSpec {
            name: "service",
            about: "Provider id (see `muster connection providers`)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "value-stdin",
            about: "Read two lines from stdin: the client id, then the client secret",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "prompt",
            about: "Ask for the client id and secret in graphical dialogs",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: app,
};

pub const ADD: CommandSpec = CommandSpec {
    name: "connection.add",
    about: "Connect an account in the browser (OAuth with PKCE) and declare it as a secret",
    params: &[
        ParamSpec {
            name: "service",
            about: "Provider id (see `muster connection providers`)",
            kind: ParamKind::String,
            required: true,
            positional: true,
        },
        ParamSpec {
            name: "id",
            about: "Connection id, used in its reference oauth://<id> [default: the provider id]",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "scope",
            about: "Scope to request (repeatable) [default: the provider's default scopes]",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "allow",
            about: "Agent allowed to use the connection (repeatable): <agent> or <agent>@<project>",
            kind: ParamKind::List,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "approval",
            about: "`each` to require a human approval (lease) before an agent uses it",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "no-browser",
            about: "Print the authorization URL instead of opening the browser",
            kind: ParamKind::Bool,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "port",
            about: "Loopback port for the callback [default: any free port, or the provider's fixed port]",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "redirect-uri",
            about: "Redirect URI to send instead of http://127.0.0.1:<port>/callback (an HTTPS \
                    forwarder to that port, for providers that refuse http)",
            kind: ParamKind::String,
            required: false,
            positional: false,
        },
        ParamSpec {
            name: "timeout",
            about: "Seconds to wait for the browser [default: 300]",
            kind: ParamKind::Int,
            required: false,
            positional: false,
        },
    ],
    mutating: true,
    handler: add,
};

pub const LIST: CommandSpec = CommandSpec {
    name: "connection.list",
    about: "List connections and their state (active, expiring, needs_reconnect), never tokens",
    params: &[],
    mutating: false,
    handler: list,
};

pub const PROVIDERS: CommandSpec = CommandSpec {
    name: "connection.providers",
    about: "List the OAuth providers Muster can connect and whether your app is configured",
    params: &[],
    mutating: false,
    handler: providers,
};

pub const RM: CommandSpec = CommandSpec {
    name: "connection.rm",
    about: "Disconnect: revoke the grant at the provider when it can, delete the tokens and the declaration",
    params: &[ParamSpec {
        name: "id",
        about: "Connection id (the <id> of oauth://<id>)",
        kind: ParamKind::String,
        required: true,
        positional: true,
    }],
    mutating: true,
    handler: rm,
};

fn not_implemented() -> MusterError {
    MusterError::Operational("not implemented".into())
}

fn app(_ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    Err(not_implemented())
}

fn add(_ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    Err(not_implemented())
}

fn list(_ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    Err(not_implemented())
}

fn providers(_ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    Err(not_implemented())
}

fn rm(_ctx: &mut Context, _params: &Params) -> Result<Value, MusterError> {
    Err(not_implemented())
}
