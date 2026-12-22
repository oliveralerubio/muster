//! The remedy catalog: for every diagnostic code, why it usually happens and
//! the exact command that fixes it.
//!
//! [`explain`] fills a diagnostic's `cause` and `fix` from here when the site
//! that raised it did not set them; every envelope passes through it, so the
//! CLI, the web panel and MCP all show the same three parts: what happened
//! (`message`), why (`cause`) and how to fix it (`fix`).
//!
//! `fix` is a command line. [`DOCTOR`] and [`DOCTOR_YES`] mark the codes that
//! `muster doctor --fix` repairs on its own (see `doctor::AUTO_REPAIRED`).
//! `{command}` stands for the command that failed (`muster sync`, ...). An
//! empty `fix` means the diagnostic is informational and needs no action.

use crate::output::Diagnostic;

/// `muster doctor --fix` repairs it without asking.
pub const DOCTOR: &str = "muster doctor --fix";
/// `muster doctor --fix` repairs it after confirmation (it overwrites or moves
/// a file; the previous version is kept as a backup).
pub const DOCTOR_YES: &str = "muster doctor --fix --yes";

pub struct Remedy {
    pub code: &'static str,
    pub cause: &'static str,
    pub fix: &'static str,
}

const fn r(code: &'static str, cause: &'static str, fix: &'static str) -> Remedy {
    Remedy { code, cause, fix }
}

/// Fill in `cause` and `fix` from the catalog when the site left them empty.
pub fn explain(mut diagnostic: Diagnostic, command: &str) -> Diagnostic {
    let Some(remedy) = lookup(&diagnostic.code) else {
        if diagnostic.suggestion.is_none() {
            diagnostic.suggestion = diagnostic.fix.clone();
        }
        return diagnostic;
    };
    if diagnostic.cause.is_none() && !remedy.cause.is_empty() {
        diagnostic.cause = Some(remedy.cause.to_string());
    }
    // A site that suggested one exact muster command knows the instance
    // better than the catalog does.
    if diagnostic.fix.is_none() {
        diagnostic.fix = diagnostic
            .suggestion
            .as_deref()
            .filter(|s| exact_command(s))
            .map(str::to_string);
    }
    if diagnostic.fix.is_none() && !remedy.fix.is_empty() {
        let command = format!("muster {}", command.replace('.', " "));
        diagnostic.fix = Some(remedy.fix.replace("{command}", command.trim()));
    }
    // Older clients only read `suggestion`: it carries the fix when the site
    // gave no hint of its own.
    if diagnostic.suggestion.is_none() {
        diagnostic.suggestion = diagnostic.fix.clone();
    }
    diagnostic
}

/// Whether `text` is a single runnable muster command line (no prose, no
/// placeholders).
fn exact_command(text: &str) -> bool {
    text.starts_with("muster ")
        && !text.contains(['<', '`', '(', ';'])
        && !text.contains(". ")
        && !text.ends_with('.')
}

pub fn lookup(code: &str) -> Option<&'static Remedy> {
    CATALOG.iter().find(|r| r.code == code)
}

pub const CATALOG: &[Remedy] = &[
    // -- Generic error classes (`MusterError` variants without a specific code)
    r(
        "approvals_not_carried",
        "the MCP server and hook approvals of this machine could not be copied to the new host (SSH, permissions or its Muster version), so its first sync asks for them again",
        "",
    ),
    r(
        "hub_not_running",
        "this machine is the fleet's hub and its background `muster hub serve` could not be started (port in use, permissions or a crashed earlier hub)",
        "muster hub serve",
    ),
    r(
        "invite_approval_failed",
        "a machine used an invitation but approving it failed; the message gives the reason",
        "",
    ),
    r(
        "invite_approved",
        "machines that used an invitation of this fleet were approved during sync",
        "",
    ),
    r(
        "invite_reads_open_groups",
        "secret groups with no declared readers are read by every machine, the invited one included",
        "",
    ),
    r(
        "invite_remote_needs_credentials",
        "the fleet repo URL needs SSH keys or Git credentials that a new, empty machine does not have",
        "",
    ),
    r(
        "invite_request_proposes_assignment",
        "the machine that used the invitation asks for a member, role, profile or host of its own, so it is not approved automatically",
        "",
    ),
    r(
        "literal_secret_imported",
        "an imported MCP server config held a credential in plain text; Muster moved it into the encrypted vault",
        "",
    ),
    r(
        "operational",
        "a step of the command failed: a file could not be read or written, or git or another program returned an error (the message names it)",
        DOCTOR,
    ),
    r(
        "usage",
        "the command line does not match what this command accepts",
        "{command} --help",
    ),
    r(
        "invalid_config",
        "a Muster configuration file does not parse or breaks a rule of the schema, usually after a manual edit or a bad merge",
        DOCTOR_YES,
    ),
    r(
        "unavailable",
        "something the command needs is not reachable from this machine: a program that is not installed, a service that is down or no network",
        "muster doctor",
    ),
    r(
        "security",
        "Muster refused because going on would weaken a guarantee: an invalid signature, a key that is not authorized, a revoked machine or a policy that forbids it",
        "muster status",
    ),
    r(
        "revision_conflict",
        "another machine published to Muster Cloud first; this machine's change was kept there as a proposal",
        "muster sync --pull",
    ),
    r(
        "cloud_rate_limited",
        "Muster Cloud is throttling this machine after too many requests in a short time",
        "{command}",
    ),
    r(
        "interrupted",
        "the command was stopped (Ctrl-C or a signal) before it finished",
        DOCTOR,
    ),
    r(
        "confirmation_required",
        "the command changes or deletes something and no terminal was available to confirm it",
        "{command} --yes",
    ),
    // -- Secret providers
    r(
        "provider_unavailable",
        "the secret provider cannot be used here: its CLI is not installed, or this machine has no Muster identity for the vault",
        "muster doctor",
    ),
    r(
        "provider_unauthorized",
        "this machine is not allowed to read the secret: it is not signed in to the provider, or its key is not (or no longer) a reader of the vault group",
        "muster status",
    ),
    r(
        "secret_not_found",
        "the secret named by the reference does not exist (never added, removed, or a typo in the reference)",
        "muster secret list",
    ),
    r(
        "provider_rate_limited",
        "the secret provider is throttling requests",
        "{command}",
    ),
    r(
        "invalid_secret_reference",
        "the secret reference is not in a format Muster understands (`native://<group>/<name>`, `op://...`, ...)",
        "muster schema",
    ),
    r(
        "secret_reference_unresolved",
        "a configured secret cannot be read on this machine: it is missing, or this machine cannot decrypt it",
        "muster secret list",
    ),
    // -- muster doctor: machine
    r(
        "git_missing",
        "git is Muster's only external dependency and it is not installed or not on PATH",
        "",
    ),
    r(
        "not_initialized",
        "this machine has no Muster configuration yet",
        "muster init",
    ),
    r(
        "identity_missing",
        "this machine's private key (identity.txt) is missing: it was never created here or it was deleted",
        "muster enroll",
    ),
    r(
        "insecure_permissions",
        "a file with keys or resolved secrets can be read by other users of this computer, usually after a copy, a restore from backup or a umask change",
        DOCTOR,
    ),
    r(
        "recovery_key_on_disk",
        "`muster init` wrote the recovery key to a file and it is still there; anyone who copies it can approve machines for your fleet",
        "",
    ),
    r(
        "secret_requests_pending",
        "agents asked for secrets that need your approval",
        "muster secret requests",
    ),
    r(
        "mcp_builtin_not_registered",
        "Muster's own MCP server was turned off in muster.toml",
        "muster mcp-server builtin --on",
    ),
    r(
        "config_invalid",
        "muster.toml does not parse or breaks the schema, usually after a manual edit or a merge that left conflict markers",
        DOCTOR_YES,
    ),
    // -- muster doctor: agents
    r(
        "config_deleted",
        "muster.toml was deleted from the config directory while the config repo still has it",
        DOCTOR,
    ),
    r(
        "secret_leases_corrupt",
        "the file that records approved secret leases and pending requests was damaged (a crash while writing it, or a manual edit)",
        DOCTOR_YES,
    ),
    r(
        "invalid_agent_lock",
        "muster.lock does not parse, usually after a manual edit or a bad merge",
        DOCTOR_YES,
    ),
    r(
        "agent_unpinned",
        "the agent is enabled but muster.lock has no pinned version for it, so `muster agents install` cannot install it",
        "",
    ),
    r(
        "adapter_unavailable",
        "an experimental adapter is enabled in muster.toml but this build cannot use it yet",
        DOCTOR_YES,
    ),
    r(
        "agent_unknown",
        "[agents] enabled in muster.toml names an agent id that does not exist, usually a typo",
        DOCTOR_YES,
    ),
    r(
        "missing_binary",
        "the agent is enabled in muster.toml but its CLI is not installed on this machine, or it is installed outside PATH",
        DOCTOR,
    ),
    r(
        "outdated_binary",
        "the installed agent CLI is older than the oldest version Muster supports",
        DOCTOR,
    ),
    r(
        "version_unknown",
        "the agent CLI did not print a version Muster can read; it may be broken or a wrapper script",
        DOCTOR,
    ),
    r(
        "agent_version_untested",
        "the installed agent version is outside the range Muster's adapter definitions were tested with, so its configuration format may have changed",
        "muster agents definitions update",
    ),
    r(
        "adapter_definitions_invalid",
        "the downloaded adapter definitions failed their signature or validity check, so Muster uses the copy built into the binary",
        "muster agents definitions update",
    ),
    r(
        "adapter_definitions_update_failed",
        "Muster could not download newer adapter definitions (offline, or the release is unreachable); the sync went on with the definitions in use",
        "muster agents definitions update",
    ),
    r(
        "agent_config_left_behind",
        "the installed agent version reads its configuration from a new place, and entries you wrote in the old place stayed there",
        "muster agents",
    ),
    // -- muster doctor: config repo
    r(
        "repo_invalid",
        "the config directory is not a working git repository (its .git folder is missing or damaged)",
        DOCTOR,
    ),
    r(
        "repo_dirty",
        "files in the config repo were changed and not committed, usually by a manual edit or an interrupted command",
        DOCTOR,
    ),
    r(
        "repo_unpushed",
        "commits were made on this machine and not pushed yet (offline, or the last sync failed)",
        DOCTOR,
    ),
    r(
        "repo_unpulled",
        "other machines pushed changes this machine has not pulled yet",
        DOCTOR,
    ),
    r(
        "git_operation_pending",
        "a merge, rebase or cherry-pick in the config repo stopped on a conflict and was never finished, so Muster will not commit, pull or push",
        DOCTOR_YES,
    ),
    r(
        "git_index_locked",
        "a git process was killed while it held the config repo's index.lock, so every later git command fails",
        DOCTOR,
    ),
    r(
        "repo_detached",
        "the config repo is not on a branch (detached HEAD), so new commits would not be pushed",
        DOCTOR,
    ),
    r(
        "trust_pin_unconfirmed",
        "this machine trusted the fleet's signer on first use; nobody has confirmed its fingerprint yet",
        "",
    ),
    // -- muster doctor: vault
    r(
        "vault_corrupt",
        "a vault file is truncated, edited by hand, missing its pair or left half-written by an interrupted command",
        DOCTOR_YES,
    ),
    r(
        "vault_revoked_reader",
        "a vault group is still encrypted for a machine that was revoked, usually because an older copy of the file came back with a merge or a restore",
        DOCTOR,
    ),
    r(
        "machine_revoked",
        "this machine's key was revoked by an admin: it can no longer read the fleet's secrets",
        "muster enroll",
    ),
    // -- muster doctor: managed agent files
    r(
        "drift",
        "a managed key in an agent's config file was edited by hand or by the agent itself",
        DOCTOR_YES,
    ),
    r(
        "sync_pending",
        "the configuration changed (or a managed file was deleted) and has not been applied to the agents yet",
        DOCTOR,
    ),
    r(
        "apply_interrupted",
        "a previous `muster sync` stopped while writing agent files",
        DOCTOR,
    ),
    r(
        "adapter_failed",
        "an agent's config file cannot be read or parsed (invalid JSON or TOML), usually after a manual edit or a crash while it was being written",
        DOCTOR_YES,
    ),
    r(
        "instructions_missing",
        "the instructions file named in muster.toml was deleted or moved",
        DOCTOR_YES,
    ),
    r(
        "unsupported_feature",
        "this agent cannot express part of the configuration; the other agents still get it",
        "",
    ),
    r(
        "mcp_runtime_secret_binding_invalid",
        "an MCP server's runtime secret binding names an environment variable or reference Muster cannot use",
        "muster schema",
    ),
    r(
        "mcp_plaintext_secret",
        "this MCP server's secrets are resolved when files are written, so their values end up in the agent's config file",
        "",
    ),
    r(
        "provider_login_required",
        "the agent uses a subscription and is not signed in on this machine",
        "",
    ),
    r(
        "fixes_applied",
        "",
        "muster doctor",
    ),
    r(
        "no_automatic_fixes",
        "the remaining problems need a decision or a credential only you have",
        "",
    ),
    // -- agents
    r(
        "agent_approval_needed",
        "the config pins agent installs or upgrades and this run had no terminal or --yes to approve running new code",
        "muster sync --yes",
    ),
    r(
        "agent_install_failed",
        "the download or install of the pinned agent failed: no network, the file does not match its pinned checksum, or ~/.local/bin cannot be written",
        "muster agents install",
    ),
    r(
        "agent_newer_than_pin",
        "the installed agent was updated outside Muster and is now newer than the version pinned in muster.lock, so Muster left it alone",
        "",
    ),
    r(
        "agent_platform_unsupported",
        "the pin in muster.lock lists no download for this operating system or CPU",
        "muster agents",
    ),
    r(
        "agents_detected",
        "agents are already installed on this machine with settings that Muster has not imported yet",
        "muster import agents",
    ),
    r(
        "unknown_agent_id",
        "the agent id does not match any agent Muster supports",
        "muster agents",
    ),
    r(
        "codex_hook_trust_record",
        "the Codex trust record cannot be written, usually a permissions problem in the Codex folder",
        "muster sync",
    ),
    r(
        "codex_hooks_trusted",
        "Muster recorded trust in the hooks it installed for Codex",
        "",
    ),
    r(
        "codex_hooks_untrusted",
        "Codex has not recorded trust in the hooks Muster installed, or Codex is not installed or cannot report its version",
        "muster sync",
    ),
    r(
        "no_agents_detected",
        "no installed agent or agent settings were found on this machine",
        "",
    ),
    // -- API key checks (muster doctor --check-keys)
    r(
        "api_key_check_unavailable",
        "the key provider did not answer the optional key check with usable data, usually a temporary outage or a network problem",
        "muster doctor --check-keys",
    ),
    r(
        "api_key_endpoint_invalid",
        "MUSTER_OPENROUTER_KEY_CHECK_URL points somewhere other than the official endpoint, and Muster will not send a key to an unknown address",
        "muster doctor --check-keys",
    ),
    r(
        "api_key_expired",
        "the key reached its expiry date at the provider",
        "muster provider list",
    ),
    r(
        "api_key_invalid",
        "the key is malformed, was revoked or was copied incompletely, so the provider rejects it",
        "muster provider list",
    ),
    r(
        "api_key_limit_reached",
        "the spending limit set on the key at the provider is used up",
        "muster doctor --check-keys",
    ),
    r(
        "api_key_near_limit",
        "the key has used almost all of the spending limit set at the provider",
        "muster doctor --check-keys",
    ),
    r(
        "api_key_rate_limited",
        "the provider is throttling key checks because they were repeated too quickly",
        "muster doctor --check-keys",
    ),
    // -- generic
    r(
        "approval_required",
        "the command needs your confirmation and no terminal was available to ask for it",
        "{command} --yes",
    ),
    r(
        "locked",
        "another Muster command is already running and holding the lock",
        "{command}",
    ),
    // -- secrets
    r(
        "audit_failed",
        "the audit log in the Muster state directory cannot be written (full disk or wrong permissions), and a secret is never used without leaving a record",
        "muster doctor",
    ),
    r(
        "secret_approval_required",
        "this secret needs a person to approve each use and no approval has been given yet",
        "muster secret requests",
    ),
    r(
        "secret_not_allowed_for_agent",
        "the secret's access policy does not list this agent",
        "muster secret list",
    ),
    r(
        "secret_policy_requires_agent",
        "the secret has an access policy that depends on which agent asks, and the command did not say which",
        "{command} --help",
    ),
    r(
        "secret_allow_list_empty",
        "the secret's allow list is empty, which means nobody may reveal it",
        "muster secret list",
    ),
    r(
        "secret_allow_unchanged",
        "the access policy already had the requested value",
        "",
    ),
    r(
        "secret_agent_inferred",
        "no agent was named, so Muster used the single agent it detected from the environment",
        "",
    ),
    r(
        "secret_in_argv",
        "the value was typed on the command line, where shell history and process lists can read it",
        "{command} --prompt",
    ),
    r(
        "secret_output_redacted",
        "the output contained the secret itself, so Muster removed it before showing it",
        "",
    ),
    r(
        "command_failed",
        "the program that Muster ran with the secret exited with an error of its own",
        "{command}",
    ),
    r(
        "existence_unverified",
        "this provider cannot tell whether a secret exists without reading its value",
        "",
    ),
    r(
        "rotate_after_cloud_disable",
        "turning off Cloud for a group leaves the old values readable to Cloud, so they should be replaced",
        "muster secret list",
    ),
    r(
        "rotate_exposed_secrets",
        "the removed reader could already read these secrets, so their values should be treated as leaked",
        "muster secret list",
    ),
    r(
        "rotation_not_queued",
        "the local rotation policy or queue could not be used at revocation. Replace exposed credentials at the provider",
        "muster secret list",
    ),
    r(
        "rotation_pending",
        "the admin machine is waiting for a published revocation, the provider's current version or a successful vault update",
        "muster sync",
    ),
    r(
        "rotation_status",
        "the admin machine processed its local queue of provider rotations",
        "",
    ),
    r(
        "rotation_unavailable",
        "the local rotation policy, queue or AWS CLI is unavailable. Check the local files, permissions and executable before retrying",
        "muster sync",
    ),
    r(
        "security_alerts_config",
        "security-alerts.toml must be a private local file with a valid destination",
        "",
    ),
    r(
        "security_alerts_record",
        "Muster could not persist the accepted state in the local notification journal",
        "muster sync",
    ),
    r(
        "security_alerts_delivery",
        "the notification destination was unavailable. A later sync retries pending alerts",
        "muster sync",
    ),
    // -- connections
    r(
        "connection_app_missing",
        "no OAuth app (client id and secret) is stored on this machine for that service yet",
        "muster connection providers",
    ),
    r(
        "connection_needs_reconnect",
        "the provider no longer accepts the saved login: it expired, was revoked, or its password or permissions changed",
        "muster connection list",
    ),
    r(
        "connection_not_connected",
        "the connection was set up on another machine, and its tokens never leave the machine that created them",
        "muster connection list",
    ),
    r(
        "connection_not_found",
        "no connection has that name: it was never added, already removed, or the name has a typo",
        "muster connection list",
    ),
    r(
        "connection_not_revoked",
        "the tokens were deleted here but the provider could not be told, usually because it was offline or has no revocation endpoint",
        "",
    ),
    r(
        "connection_refresh_failed",
        "the provider refused to renew the access token, usually because the grant was withdrawn or the provider is down",
        "muster connection list",
    ),
    r(
        "connection_service_conflict",
        "that connection name is already used by a different service",
        "muster connection list",
    ),
    r(
        "connection_token_not_revealable",
        "connection tokens are never shown: an agent uses them through the fetch command, which makes the request for it",
        "muster secret fetch --help",
    ),
    r(
        "oauth_exchange_failed",
        "the provider rejected the authorization code, usually because the client id or secret is wrong or the code was already used",
        "muster connection list",
    ),
    r(
        "oauth_state_mismatch",
        "the browser returned from a different sign-in attempt than the one Muster started, so it was refused for safety",
        "muster connection list",
    ),
    r(
        "oauth_missing_code",
        "the provider sent the browser back without an authorization code, usually because sign-in was cancelled",
        "muster connection list",
    ),
    r(
        "oauth_denied",
        "the provider refused the authorization, usually because you pressed deny or the app is not allowed to ask for those permissions",
        "muster connection list",
    ),
    r(
        "oauth_timeout",
        "nobody finished the sign-in in the browser before the waiting time ran out",
        "muster connection list",
    ),
    r(
        "oauth_callback_failed",
        "Muster could not receive the sign-in answer on its local callback address, usually because the port is taken or blocked",
        "muster connection list",
    ),
    // -- secret fetch (broker)
    r(
        "fetch_destination_blocked",
        "the address is a cloud metadata, link-local or reserved address, which Muster never sends credentials to",
        "",
    ),
    r(
        "fetch_destination_private",
        "the address is on a loopback or private network and the secret's usage rule does not allow private networks",
        "muster secret services",
    ),
    r(
        "fetch_dns_failed",
        "the host name could not be resolved: a typo in the address, no network or a DNS outage",
        "{command}",
    ),
    r(
        "fetch_failed",
        "the request to the remote service failed for a reason outside Muster, such as a dropped connection",
        "{command}",
    ),
    r(
        "fetch_header_reserved",
        "the request sets a header that Muster controls itself, such as the credential, cookie or connection headers",
        "muster secret fetch --help",
    ),
    r(
        "fetch_host_not_allowed",
        "the secret's usage rule only allows certain hosts and this address is not one of them",
        "muster secret services",
    ),
    r(
        "fetch_https_required",
        "the address uses plain http and credentials only travel over https",
        "muster secret fetch --help",
    ),
    r(
        "fetch_invalid_header",
        "a header was not written as Name: value or contains characters that are not allowed",
        "muster secret fetch --help",
    ),
    r(
        "fetch_invalid_request",
        "the request could not be built from the given address, method or headers",
        "muster secret fetch --help",
    ),
    r(
        "fetch_invalid_url",
        "the address is not an absolute https address, or it contains a user name or password",
        "muster secret fetch --help",
    ),
    r(
        "fetch_method_not_allowed",
        "the secret's usage rule does not allow that HTTP method",
        "muster secret services",
    ),
    r(
        "fetch_path_not_allowed",
        "the secret's usage rule limits the paths it can be sent to, or the address has dot segments or encoded separators",
        "muster secret services",
    ),
    r(
        "fetch_redirect_refused",
        "the service redirected to another site or to an invalid address, and Muster will not follow it carrying the credential",
        "",
    ),
    r(
        "fetch_request_too_large",
        "the request body is bigger than the size limit for fetches",
        "muster secret fetch --help",
    ),
    r(
        "fetch_response_too_large",
        "the answer is bigger than the size limit for fetches",
        "muster secret fetch --help",
    ),
    r(
        "fetch_rule_missing",
        "the secret has no usage rule saying where it may be sent, so a fetch has nowhere safe to go",
        "muster secret services",
    ),
    r(
        "fetch_timeout",
        "the remote service did not answer within the time limit",
        "{command}",
    ),
    r(
        "fetch_too_many_redirects",
        "the service kept redirecting past the allowed number of hops",
        "{command}",
    ),
    r(
        "identity_revoked",
        "the remote agent's access was revoked by an admin",
        "muster remote-agent list",
    ),
    r(
        "identity_unknown",
        "no remote agent with that name has been created on this fleet",
        "muster remote-agent list",
    ),
    r(
        "invalid_reference",
        "the secret reference is not written in a format Muster understands",
        "muster secret list",
    ),
    r(
        "secret_approval_rejected",
        "a person rejected the agent's request to use this secret",
        "muster secret requests",
    ),
    // -- import
    r(
        "secret_skipped",
        "the secret's name or value is not valid for Muster, so it was not imported",
        "{command} --help",
    ),
    r(
        "literal_secret_dropped",
        "an MCP server setting held a literal key or token, and Muster never copies those into the shared config",
        "muster secret list",
    ),
    r(
        "subagent_import_skipped",
        "the other agent's subagent file is not in a format Muster can read",
        "",
    ),
    r(
        "import_conflict",
        "something with the same name already exists in the config with different contents, so the existing one was kept",
        "muster effective",
    ),
    r(
        "import_failed",
        "the fleet was created but copying the agents' existing settings failed, usually because a settings file could not be read",
        "muster import agents",
    ),
    r(
        "import_key_ignored",
        "that key holds personal values that Muster does not import",
        "",
    ),
    r(
        "import_nothing_found",
        "none of the supported agents has settings on this machine",
        "",
    ),
    r(
        "import_skipped",
        "that item is disabled, unsupported or of a kind Muster does not import",
        "",
    ),
    r(
        "import_unreadable",
        "an agent's settings file cannot be read or is not valid JSON or TOML, so nothing was imported from it",
        "muster import agents",
    ),
    r(
        "import_untranslated",
        "the setting uses something Muster cannot express, so it was left in the agent's own file",
        "",
    ),
    r(
        "chezmoi_ignore_unsupported",
        "the .chezmoiignore rule uses a template or negation that Muster cannot apply",
        "muster schema",
    ),
    r(
        "chezmoi_template_untranslated",
        "the file uses chezmoi template syntax, which Muster cannot translate",
        "muster schema",
    ),
    r(
        "instructions_overlay_imported",
        "the agent's instructions differ from the shared ones, so they were saved as that agent's own overlay",
        "",
    ),
    // -- AI providers
    r(
        "provider_kind_unsupported",
        "this agent cannot use that AI provider type",
        "muster provider list",
    ),
    r(
        "provider_plaintext_key",
        "this agent stores the provider key in its settings file in plain text",
        "",
    ),
    // -- skills & subagents
    r(
        "skill_auto_update_failed",
        "the automatic skill update stopped on an error, usually a network or git problem",
        "muster skill update",
    ),
    r(
        "skill_auto_update_skipped",
        "the automatic skill update could not start, usually because the skills source could not be read",
        "muster skill update",
    ),
    r(
        "skill_deprecated",
        "the skill's author marked it as deprecated upstream",
        "muster skill list",
    ),
    r(
        "skill_import_failed",
        "the skills found on this machine could not be copied into the config repo",
        "muster skill import --all",
    ),
    r(
        "skill_import_skipped",
        "that skill could not be imported, for example its name is invalid or it already exists in the config repo",
        "muster skill list",
    ),
    r(
        "skill_invalid",
        "the skill folder has no SKILL.md, or its SKILL.md lacks the name and description header, or the name is not allowed",
        "muster skill list",
    ),
    r(
        "skill_lock_unreadable",
        "skills.lock is damaged or unreadable, often after a manual edit or a bad merge, so skills are treated as your own",
        "muster doctor",
    ),
    r(
        "skill_modified",
        "the subscribed skill was edited here, and an update would overwrite those edits",
        "muster skill list",
    ),
    r(
        "skill_name_taken",
        "a subscribed source published a skill whose name another skill here already uses",
        "muster skill list",
    ),
    r(
        "skill_new_available",
        "a source subscribed without an include list published a skill you do not have yet",
        "muster skill update --all",
    ),
    r(
        "skill_path_selected",
        "the source repository has several skill folders, so Muster picked one",
        "",
    ),
    r(
        "skill_source_unreachable",
        "the skill's upstream repository cannot be reached: no network, a changed address, or it is now private",
        "muster skill check",
    ),
    r(
        "skill_status_cache",
        "the skill status cache in the Muster state directory cannot be written",
        "muster doctor",
    ),
    r(
        "skill_unreadable",
        "a skill file could not be read, so the previously installed copy was kept",
        "muster sync",
    ),
    r(
        "skill_unreviewed",
        "the skill is in the config repo but has no pin in skills.lock, so nobody has reviewed it",
        "muster skill list",
    ),
    r(
        "skill_verification_failed",
        "the skill's files no longer match the pin in skills.lock, because they were edited or changed by a merge",
        "muster skill list",
    ),
    r(
        "skill_update_available",
        "the skill's upstream repository has a newer version",
        "muster skill update",
    ),
    r(
        "skill_upstream_removed",
        "the skill was deleted from its upstream repository, or the repository was removed or made private",
        "muster skill list",
    ),
    r(
        "skills_missing",
        "the skills folder does not exist in the config repo on this machine, usually because it was not pulled yet",
        "muster sync --pull",
    ),
    r(
        "subagents_missing",
        "the subagents folder does not exist in the config repo on this machine, usually because it was not pulled yet",
        "muster sync --pull",
    ),
    r(
        "subagent_invalid",
        "the subagent file lacks its header, or a required field in it is missing or wrong",
        "muster doctor",
    ),
    r(
        "subagent_unreadable",
        "a subagent file could not be read, so the previously installed copy was kept",
        "muster sync",
    ),
    r(
        "subagent_field_untranslated",
        "this agent has no equivalent for one of the subagent's settings, so it was left out for it",
        "",
    ),
    r(
        "subscribed_skill_modified",
        "the skill is subscribed to an upstream, and local edits block its updates",
        "",
    ),
    r(
        "sync_required",
        "the customization is saved in muster.toml but the agents' own skill files have not been rewritten yet",
        "muster sync",
    ),
    // -- instructions overlays
    r(
        "instructions_overlay_shared_project_file",
        "the agent reads the project's shared AGENTS.md, so its own overlay has nowhere separate to go",
        "muster doctor",
    ),
    r(
        "instructions_overlay_skipped",
        "the agent's instruction overlay could not be used, so only the shared instructions were written",
        "muster doctor",
    ),
    r(
        "instructions_overlay_unknown_agent",
        "an instruction overlay folder is named after an agent Muster does not know, usually a typo",
        "muster agents",
    ),
    // -- MCP servers
    r(
        "mcp_runtime_secrets_unsupported",
        "runtime secrets can only be injected into MCP servers that run as a local command",
        "muster mcp-server list",
    ),
    // -- toggles
    r(
        "toggle_unknown_item",
        "a skill, MCP server or other item that is switched on or off does not exist, usually a typo or a removed item",
        "muster effective",
    ),
    // -- dotfiles
    r(
        "dotfile_conflict",
        "two entries manage the same file, or an agent adapter already manages it",
        "muster doctor",
    ),
    r(
        "dotfile_source_invalid",
        "the dotfile's source path is outside the config repo or cannot be read",
        "muster schema",
    ),
    r(
        "dotfile_source_missing",
        "the dotfile's source file is not in the config repo, often because it was added on another machine and not pulled yet",
        "muster sync --pull",
    ),
    // -- sync & apply
    r(
        "orphaned_modified_file",
        "a file Muster once created was edited by hand and is no longer managed, so Muster kept it instead of deleting it",
        "",
    ),
    r(
        "rollback_agents_unchanged",
        "a rollback only restores files that Muster manages, not the agent programs",
        "",
    ),
    r(
        "rollback_kept",
        "the file already existed before Muster managed it, so a rollback leaves it as it is",
        "",
    ),
    r(
        "symlink_replaced",
        "a managed file path was a symbolic link, often created by a dotfiles manager, and Muster wrote a real file in its place",
        "",
    ),
    r(
        "sync_skipped_locked",
        "another Muster command was already running, so this one did nothing",
        "{command}",
    ),
    r(
        "push_failed",
        "the change was saved locally but could not be pushed to the remote, usually because there is no network or no write access",
        "muster sync --push",
    ),
    // -- fleet & trust
    r(
        "joined_fleet",
        "this machine's history was unrelated to the remote one, so it was replaced and this machine must enroll again",
        "muster enroll",
    ),
    r(
        "fleet_rejoined",
        "this machine's own starter fleet was replaced by the real remote fleet after you confirmed it",
        "muster status",
    ),
    r(
        "fleet_signer_pinned",
        "this machine trusted the fleet's signer on first use and nobody has checked its fingerprint yet",
        "muster trust show",
    ),
    r(
        "fleet_state_initialized",
        "the repository had no signed fleet state, so this machine signed the first one",
        "muster trust show",
    ),
    r(
        "fleet_state_invalid",
        "muster.toml, fleet.state.json or a vault file no longer matches what the fleet's signature covers: it was damaged, deleted, edited by hand or replaced (if you changed governance on purpose, `muster trust resign` signs it instead)",
        DOCTOR_YES,
    ),
    r(
        "vault_unsigned",
        "a vault group is in the working tree but no fleet signature covers it: usually a secret command on this machine that could not sign, sometimes ciphertext someone else planted",
        DOCTOR_YES,
    ),
    r(
        "cannot_sign_fleet_state",
        "this machine's key may not sign this change under the fleet's last accepted state, so the change was refused before anything was written",
        "muster trust show",
    ),
    r(
        "interrupted_change_restored",
        "a muster command stopped (crash, kill, power loss) in the middle of a change it had not signed yet",
        "",
    ),
    r(
        "signing_key_pending",
        "this machine joined before the fleet was signed, so the fleet does not know its signing key yet",
        "",
    ),
    r(
        "signing_key_approval_needed",
        "a machine that joined before the fleet was signed asks for its signing key to be approved",
        "",
    ),
    r(
        "skills_pinned",
        "own skills edited on this machine were pinned so the edits take effect",
        "",
    ),
    r(
        "unsigned_change_left",
        "a command failed after the repo had moved on, so its unsigned leftovers could not be undone from the copy taken when it started",
        DOCTOR_YES,
    ),
    r(
        "state_refused_by_peers",
        "the signed state would be refused by other machines, so it was not accepted here or published",
        "muster trust show",
    ),
    r(
        "governance_mismatch",
        "governed files were edited without an admin signing the change",
        "muster trust resign",
    ),
    r(
        "governance_pending",
        "a governance change is waiting for more admin signatures before it takes effect",
        "muster trust cosign",
    ),
    r(
        "proposal_governance_field",
        "the proposal touches fleet governance settings, which need admin signatures instead of a plain proposal",
        "muster trust resign",
    ),
    r(
        "proposal_not_found",
        "no proposal has that id: it was already accepted, rejected or the id has a typo",
        "muster proposal list",
    ),
    r(
        "verification_failed",
        "the fleet state could not be verified: the signature, the pin or the history does not match",
        "muster trust show",
    ),
    r(
        "revocation_recovered",
        "a revocation was interrupted earlier and Muster completed it on its own",
        "muster doctor",
    ),
    r(
        "revocation_recovery_waiting",
        "an interrupted revocation cannot finish while a Git merge or rebase is unfinished in the config repo",
        "muster doctor",
    ),
    r(
        "self_grant_sole_admin",
        "you are the only admin, so you can change your own access, but a second admin would protect the fleet",
        "muster member list",
    ),
    r(
        "already_approved_by_caller",
        "the same admin cannot approve a request twice, so another admin must approve it",
        "muster member list",
    ),
    r(
        "approval_pending",
        "the request has fewer admin approvals than the fleet requires",
        "",
    ),
    r(
        "invalid_approval_ignored",
        "some approvals were ignored because they were altered, from an unknown signer, duplicated or given for an older fleet state",
        "muster status",
    ),
    r(
        "legacy_approval_ignored",
        "some approvals were ignored because they are old unsigned ones, and approvals must now be signed by an admin",
        "muster status",
    ),
    r(
        "shared_key",
        "another machine uses the same key as the revoked one, so the vault was not re-encrypted",
        "muster machine list",
    ),
    r(
        "reader_drift",
        "the readers of a vault group no longer match the machines and members that should read it",
        "muster group list",
    ),
    r(
        "request_preserved",
        "an enrollment request for this machine already exists, so it was kept with its approvals",
        "muster sync --push",
    ),
    r(
        "recovery_key_guide",
        "this is the one time the recovery key is shown or saved, and it cannot be printed again",
        "",
    ),
    r(
        "recovery_key_saved_to_file",
        "a calling agent was detected, so the recovery key was written to a file instead of being shown in its output",
        "",
    ),
    // -- Cloud sync
    r(
        "cloud_pull_journal_unusable",
        "the record of an interrupted Cloud pull is unreadable or cannot be rolled back, so the repository is used as it is",
        "muster sync --pull",
    ),
    r(
        "cloud_pull_left_to_user",
        "an interrupted Cloud pull was not rolled back because you started a Git operation in the config repo since",
        "muster doctor",
    ),
    r(
        "cloud_pull_recovered",
        "a Cloud pull was interrupted and Muster rolled the repository back to where it started",
        "muster sync --pull",
    ),
    r(
        "cloud_proposal_held",
        "Cloud kept the publication as a proposal because it still needs admin signatures or an earlier proposal is open",
        "muster cloud proposals",
    ),
    r(
        "cloud_proposal_not_ours",
        "an earlier held proposal was created by another device, so this machine did not close it",
        "muster cloud proposals",
    ),
    r(
        "cloud_proposal_not_superseded",
        "Cloud would not let this machine close its older held proposal after replacing it",
        "muster cloud proposals",
    ),
    r(
        "cloud_publication_unconfirmed",
        "Cloud accepted the publication but reported a different revision than the one sent",
        "muster sync --pull",
    ),
    r(
        "cloud_revision_mismatch",
        "the revision Cloud reported does not match the one that was requested or fetched",
        "muster sync --pull",
    ),
    r(
        "cloud_revision_missing",
        "Cloud's answer did not include the revision header, so the accepted revision could not be recorded",
        "muster sync --pull",
    ),
    r(
        "cloud_revision_stale",
        "Cloud served a revision older than what this machine has already verified",
        "muster sync --pull",
    ),
    r(
        "cloud_revision_unaccepted",
        "Cloud served a revision whose governance change still lacks admin co-signatures",
        "muster trust cosign",
    ),
    r(
        "own_request_superseded",
        "this machine's own enrollment request was replaced by a newer one on the remote",
        "",
    ),
    r(
        "signed_change_conflict",
        "this machine and the accepted state changed the same item differently, and the accepted version was kept",
        "muster status",
    ),
    r(
        "signed_fork_pending",
        "this machine's unpublished commits forked from a governance change that is still waiting for admin signatures",
        "muster sync --pull",
    ),
    r(
        "signed_fork_reconciled",
        "this machine's unpublished commits were rebuilt on top of the accepted state and now need publishing",
        "muster sync --push",
    ),
    r(
        "receipt_delivered",
        "a queued apply receipt reached Cloud",
        "",
    ),
    r(
        "receipt_not_accepted",
        "Cloud refused or did not confirm an apply receipt, so it stays queued",
        "muster sync",
    ),
    r(
        "receipt_queue_unreadable",
        "the file that queues apply receipts cannot be read, so receipts stay queued",
        "muster doctor",
    ),
    r(
        "receipt_queue_unwritable",
        "the file that queues apply receipts cannot be written, so a delivered receipt may be sent again",
        "muster doctor",
    ),
    r(
        "receipt_queued",
        "an apply receipt is waiting to be delivered to Cloud, usually because Cloud was unreachable",
        "muster sync",
    ),
    r(
        "receipt_sequence_deferred",
        "Cloud's receipt history for this device could not be read when linking",
        "muster cloud status",
    ),
    r(
        "receipt_skipped",
        "no apply receipt was created because the applied files could not be tied to a verified accepted revision",
        "muster sync --pull",
    ),
    // -- remote machines
    r(
        "machine_sync_empty",
        "no remote machine has an SSH host assigned, so there is nothing to sync",
        "muster machine list",
    ),
    r(
        "remote_sync_approval_needed",
        "the remote machine has agent installs waiting for approval and cannot ask for it without a terminal",
        "muster machine list",
    ),
    r(
        "remote_self_update_failed",
        "Muster on the remote machine is older than this one and `muster self update` failed there, usually no network, a package-manager install or a read-only directory; the sync still ran",
        "muster machine sync",
    ),
    r(
        "remote_self_updated",
        "Muster on the remote machine was older than this one, so it was updated before syncing",
        "muster machine list",
    ),
    r(
        "remote_sync_failed",
        "syncing a remote machine over SSH failed, usually because it is offline, SSH was refused or Muster is not installed there",
        "muster machine sync",
    ),
    // -- scheduling
    r(
        "scheduler_activation_failed",
        "the system scheduler refused to turn on the timer, usually a systemd or launchd permission problem",
        "muster schedule status",
    ),
    r(
        "scheduler_manual",
        "neither systemd nor launchd is available on this machine, so Muster cannot schedule itself",
        "muster schedule status",
    ),
    r(
        "scheduler_not_loaded",
        "the scheduler program is not on PATH, so the timer files were written but not started",
        "muster schedule enable",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Every code literal raised anywhere in `src/`.
    fn codes_in_source() -> BTreeSet<String> {
        let pattern = regex::Regex::new(
            r#"(?s)(?:Diagnostic::(?:error|new)\(\s*(?:[\w:]*Severity::\w+,\s*)?|with_diagnostic\(\s*)"([a-z_]+)""#,
        )
        .unwrap();
        let mut codes = BTreeSet::new();
        let mut stack = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for cap in pattern.captures_iter(&text) {
                        codes.insert(cap[1].to_string());
                    }
                }
            }
        }
        codes
    }

    #[test]
    fn every_code_in_the_source_has_a_remedy() {
        let missing: Vec<String> = codes_in_source()
            .into_iter()
            .filter(|code| lookup(code).is_none())
            .collect();
        assert!(missing.is_empty(), "codes without a remedy: {missing:?}");
    }

    #[test]
    fn remedies_are_unique_and_complete() {
        let mut seen = BTreeSet::new();
        for remedy in CATALOG {
            assert!(seen.insert(remedy.code), "duplicate remedy {}", remedy.code);
            assert!(
                !remedy.cause.is_empty() || remedy.code == "fixes_applied",
                "{} has no cause",
                remedy.code
            );
            assert!(
                !remedy.fix.contains('<'),
                "{}: a catalog fix must be an exact command, not a template",
                remedy.code
            );
        }
    }

    #[test]
    fn explain_fills_only_what_is_missing() {
        let d = explain(Diagnostic::error("usage", "bad flag"), "secret.add");
        assert_eq!(d.fix.as_deref(), Some("muster secret add --help"));
        assert!(d.cause.is_some());
        let d = explain(
            Diagnostic::error("drift", "x").with_fix("muster sync"),
            "doctor",
        );
        assert_eq!(d.fix.as_deref(), Some("muster sync"));
        let d = explain(
            Diagnostic::error("confirmation_required", "x").with_suggestion(DOCTOR_YES),
            "doctor",
        );
        assert_eq!(d.fix.as_deref(), Some(DOCTOR_YES));
        let d = explain(
            Diagnostic::error("usage", "x").with_suggestion("muster sync --help for details."),
            "sync",
        );
        assert_eq!(d.fix.as_deref(), Some("muster sync --help"));
    }
}
