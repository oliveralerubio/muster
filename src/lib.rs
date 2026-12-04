//! Muster: sync machines, AI agent configuration and secrets.
#![forbid(unsafe_code)]

pub mod adapters;
pub mod audit;
pub mod broker;
pub mod cli;
pub(crate) mod cli_help;
pub(crate) mod cli_suggest;
pub mod cloud_client;
pub mod cloud_protocol;
pub mod commands;
pub mod connections;
pub mod context;
pub mod doctor;
pub mod engine;
pub mod errors;
pub mod fleet;
pub mod fleet_state;
pub mod git;
pub mod hash;
pub mod hub;
pub mod identity;
pub mod importers;
pub mod installer;
pub mod invite;
pub mod lock;
pub mod machine;
pub mod manifest;
pub mod mcp;
pub mod output;
pub mod providers;
pub mod receipts;
pub mod registry;
pub mod remedy;
pub mod revocation_tx;
pub mod secret_leases;
pub mod secrets;
pub mod signing;
pub mod skills;
pub mod team;
pub mod trust;
pub mod usage;
pub mod vault;
pub mod web;

pub mod signed_replay;
pub mod sync_transport;
#[cfg(kani)]
mod verification;
