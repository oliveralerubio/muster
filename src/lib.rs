//! Muster: sync machines, AI agent configuration and secrets.
#![forbid(unsafe_code)]
// Without `native` (the WebAssembly build) the command-line frontends are
// left out, so helpers only they use are dead there. Its std process types
// are stubs without `Drop`, which `clippy::drop_non_drop` would flag.
#![cfg_attr(
    not(feature = "native"),
    allow(
        dead_code,
        unused_imports,
        unused_variables,
        unused_mut,
        clippy::drop_non_drop
    )
)]

pub mod adapters;
pub mod audit;
pub mod broker;
#[cfg(feature = "native")]
pub mod cli;
#[cfg(feature = "native")]
pub(crate) mod cli_help;
#[cfg(feature = "native")]
pub(crate) mod cli_suggest;
#[cfg(feature = "native")]
pub mod cloud_client;
#[cfg(not(feature = "native"))]
#[path = "offline/cloud_client.rs"]
pub mod cloud_client;
pub mod cloud_protocol;
pub mod commands;
pub mod connections;
pub mod context;
pub mod dispatch;
pub mod doctor;
pub mod engine;
pub mod errors;
pub mod fleet;
pub mod fleet_state;
pub mod git;
pub mod hash;
#[cfg(feature = "native")]
pub(crate) mod http_listener;
#[cfg(feature = "native")]
pub mod hub;
pub mod identity;
pub mod importers;
pub mod installer;
pub mod invite;
pub mod lock;
pub mod machine;
pub mod manifest;
#[cfg(feature = "native")]
pub mod mcp;
#[cfg(not(feature = "native"))]
mod offline;
pub mod output;
pub mod platform;
pub mod providers;
pub mod receipts;
pub mod registry;
pub mod remedy;
pub mod revocation_tx;
#[cfg(feature = "native")]
mod rotation;
pub mod secret_leases;
pub mod secrets;
#[cfg(feature = "native")]
mod security_alerts;
pub mod signing;
pub mod skills;
pub mod team;
pub mod trust;
pub mod usage;
pub mod vault;
#[cfg(feature = "native")]
pub mod web;

#[cfg(feature = "native")]
pub mod signed_replay;
#[cfg(feature = "native")]
pub mod sync_transport;
#[cfg(not(feature = "native"))]
#[path = "offline/sync_transport.rs"]
pub mod sync_transport;
#[cfg(kani)]
mod verification;
