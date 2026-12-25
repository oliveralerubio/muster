//! Every integration test module in one test binary: linking one executable
//! instead of one per file cuts the build's CPU, disk and memory. Add a new
//! `tests/*.rs` file here with a `#[path]` module line (`autotests` is off in
//! `Cargo.toml`); `every_test_file_runs` fails until you do.
//! `test_effective_engine` stays its own binary because it changes `HOME` for
//! the whole process, and `test_usage_allocations` because it also replaces the
//! global allocator.

#[path = "../fake_oauth/mod.rs"]
mod fake_oauth;
#[path = "../support/mod.rs"]
mod support;

#[path = "../test_adapter_definitions.rs"]
mod test_adapter_definitions;
#[path = "../test_adapters.rs"]
mod test_adapters;
#[path = "../test_agent_contract.rs"]
mod test_agent_contract;
#[path = "../test_agent_files.rs"]
mod test_agent_files;
#[path = "../test_agent_import.rs"]
mod test_agent_import;
#[path = "../test_agent_sync_approvals.rs"]
mod test_agent_sync_approvals;
#[path = "../test_autosync.rs"]
mod test_autosync;
#[path = "../test_broker_traits.rs"]
mod test_broker_traits;
#[path = "../test_cli_base.rs"]
mod test_cli_base;
#[path = "../test_cli_ux.rs"]
mod test_cli_ux;
#[path = "../test_cloud_api_surface.rs"]
mod test_cloud_api_surface;
#[path = "../test_cloud_push.rs"]
mod test_cloud_push;
#[path = "../test_cloud_rate_limit.rs"]
mod test_cloud_rate_limit;
#[path = "../test_cloud_reader.rs"]
mod test_cloud_reader;
#[path = "../test_cloud_status.rs"]
mod test_cloud_status;
#[path = "../test_connections.rs"]
mod test_connections;
#[path = "../test_cursor_copilot_adapters.rs"]
mod test_cursor_copilot_adapters;
#[path = "../test_docs.rs"]
mod test_docs;
#[path = "../test_doctor.rs"]
mod test_doctor;
#[path = "../test_doctor_api_keys.rs"]
mod test_doctor_api_keys;
#[path = "../test_doctor_faults.rs"]
mod test_doctor_faults;
#[path = "../test_effective.rs"]
mod test_effective;
#[path = "../test_engine.rs"]
mod test_engine;
#[path = "../test_enroll_revoke.rs"]
mod test_enroll_revoke;
#[path = "../test_experimental_adapters.rs"]
mod test_experimental_adapters;
#[path = "../test_fleet_state.rs"]
mod test_fleet_state;
#[path = "../test_generation_sharing.rs"]
mod test_generation_sharing;
#[path = "../test_git_main_branch.rs"]
mod test_git_main_branch;
#[path = "../test_git_pending_operation.rs"]
mod test_git_pending_operation;
#[path = "../test_git_silence_limits.rs"]
mod test_git_silence_limits;
#[path = "../test_hardening.rs"]
mod test_hardening;
#[path = "../test_hub_invite.rs"]
mod test_hub_invite;
#[path = "../test_importers.rs"]
mod test_importers;
#[path = "../test_init_recovery_key.rs"]
mod test_init_recovery_key;
#[path = "../test_init_status.rs"]
mod test_init_status;
#[path = "../test_install_script.rs"]
mod test_install_script;
#[path = "../test_instructions_overlay.rs"]
mod test_instructions_overlay;
#[path = "../test_invite.rs"]
mod test_invite;
#[path = "../test_joiner_status.rs"]
mod test_joiner_status;
#[path = "../test_machine_add.rs"]
mod test_machine_add;
#[path = "../test_mcp.rs"]
mod test_mcp;
#[path = "../test_mcp_runtime_secrets.rs"]
mod test_mcp_runtime_secrets;
#[path = "../test_mcp_self_register.rs"]
mod test_mcp_self_register;
#[path = "../test_mcp_server.rs"]
mod test_mcp_server;
#[path = "../test_missing_sources.rs"]
mod test_missing_sources;
#[path = "../test_new_machine_sync.rs"]
mod test_new_machine_sync;
#[path = "../test_onboarding_join.rs"]
mod test_onboarding_join;
#[path = "../test_optional_secret_providers.rs"]
mod test_optional_secret_providers;
#[path = "../test_pi_adapter.rs"]
mod test_pi_adapter;
#[path = "../test_pinned_agent_cache.rs"]
mod test_pinned_agent_cache;
#[path = "../test_providers.rs"]
mod test_providers;
#[path = "../test_remote_mcp.rs"]
mod test_remote_mcp;
#[path = "../test_review_fixes.rs"]
mod test_review_fixes;
#[path = "../test_secret_lease_model.rs"]
mod test_secret_lease_model;
#[path = "../test_secret_leases.rs"]
mod test_secret_leases;
#[path = "../test_secrets.rs"]
mod test_secrets;
#[path = "../test_security_properties.rs"]
mod test_security_properties;
#[path = "../test_self_update.rs"]
mod test_self_update;
#[path = "../test_shared_agent_files.rs"]
mod test_shared_agent_files;
#[path = "../test_skill_customization.rs"]
mod test_skill_customization;
#[path = "../test_skill_import.rs"]
mod test_skill_import;
#[path = "../test_skill_local_edits.rs"]
mod test_skill_local_edits;
#[path = "../test_skill_shorthand_discovery.rs"]
mod test_skill_shorthand_discovery;
#[path = "../test_skills.rs"]
mod test_skills;
#[path = "../test_skills_lifecycle.rs"]
mod test_skills_lifecycle;
#[path = "../test_stat_cache.rs"]
mod test_stat_cache;
#[path = "../test_subagents.rs"]
mod test_subagents;
#[path = "../test_support_host_path.rs"]
mod test_support_host_path;
#[path = "../test_sync_fetch_lock.rs"]
mod test_sync_fetch_lock;
#[path = "../test_sync_push_skip.rs"]
mod test_sync_push_skip;
#[path = "../test_sync_recovery.rs"]
mod test_sync_recovery;
#[path = "../test_teams.rs"]
mod test_teams;
#[path = "../test_toggles.rs"]
mod test_toggles;
#[path = "../test_ui.rs"]
mod test_ui;
#[path = "../test_unsigned_secret.rs"]
mod test_unsigned_secret;
#[path = "../test_usage.rs"]
mod test_usage;
#[path = "../test_user_findings.rs"]
mod test_user_findings;
#[path = "../test_ux_pending.rs"]
mod test_ux_pending;
#[path = "../test_web_assets.rs"]
mod test_web_assets;
#[path = "../test_why.rs"]
mod test_why;
#[path = "../vault.rs"]
mod vault;

/// With `autotests` off, a test file nobody lists here would never run.
#[test]
fn every_test_file_runs() {
    let manifest = include_str!("../../Cargo.toml");
    let modules = include_str!("main.rs");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(module) = name.strip_suffix(".rs") else {
            continue;
        };
        assert!(
            modules.contains(&format!("#[path = \"../{name}\"]\nmod {module};"))
                || manifest.contains(&format!("path = \"tests/{name}\"")),
            "tests/{name} is in no test binary: add it to tests/integration/main.rs"
        );
    }
}
