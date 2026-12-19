//! Help styling, grouped root help layout, and real usage examples for every
//! command and command group.

use std::collections::HashSet;
use std::fmt::Write as _;

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::Command;

/// Color palette matching modern Rust CLIs (`cargo`, `uv`): bold cyan headings,
/// bold green command/flag literals, cyan value placeholders, and clear error
/// accents. Emits ANSI codes only when attached to a TTY and `NO_COLOR` is unset.
pub fn styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::BrightCyan.on_default() | Effects::BOLD)
        .usage(AnsiColor::BrightCyan.on_default() | Effects::BOLD)
        .literal(AnsiColor::BrightGreen.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Cyan.on_default())
        .valid(AnsiColor::BrightGreen.on_default() | Effects::BOLD)
        .invalid(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .error(AnsiColor::BrightRed.on_default() | Effects::BOLD)
}

/// Top-level `muster --help` categories, modeled after `gh` and `vercel`.
pub const ROOT_CATEGORIES: &[(&str, &[&str])] = &[
    (
        "Core commands",
        &[
            "init",
            "sync",
            "plan",
            "status",
            "effective",
            "why",
            "doctor",
            "ui",
            "rollback",
            "history",
        ],
    ),
    (
        "Agents, skills & integrations",
        &[
            "agents",
            "skill",
            "provider",
            "mcp-server",
            "mcp",
            "remote-agent",
            "connection",
            "enable",
            "disable",
            "usage",
        ],
    ),
    ("Secrets & trust", &["secret", "group", "trust"]),
    (
        "Fleet, team & cloud",
        &[
            "machine", "member", "profile", "cloud", "proposal", "invite", "enroll", "join",
            "approve", "reject", "revoke",
        ],
    ),
    (
        "Setup & utilities",
        &[
            "import",
            "schedule",
            "completion",
            "schema",
            "self",
            "version",
            "uninstall",
            "help",
        ],
    ),
];

/// Examples shown at the bottom of `muster --help`.
pub const ROOT_EXAMPLES: &str = "\
Examples:
  # Initialize this machine and import existing agent configuration
  muster init --import --yes

  # Preview changes before syncing across your agents
  muster plan
  muster sync

  # Store a secret from stdin and allow Claude Code to use it
  printf '%s' \"$GITHUB_TOKEN\" | muster secret add ci/github --value-stdin --allow claude

  # Install shell tab-completion (bash, zsh, fish, powershell, elvish, nushell)
  eval \"$(muster completion bash)\"

  # Query fleet status as structured JSON
  muster status --format json

Use 'muster <command> --help' for more information about a command.";

/// Build a `help_template` for the root command with categorized subcommands.
///
/// Using a template built once during parser construction keeps startup zero-cost
/// on non-help paths while ensuring `clap`'s `--help` formatter handles global
/// options, wrapping, and color styling natively.
pub fn render_root_help_template(root: &Command) -> String {
    let subs: Vec<&Command> = root
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .collect();
    let max_name = subs
        .iter()
        .map(|s| s.get_name().len())
        .max()
        .unwrap_or(10)
        .max(12);

    let mut sections = String::new();
    let mut placed: HashSet<&str> = HashSet::new();

    for (heading, names) in ROOT_CATEGORIES {
        let items: Vec<&Command> = names
            .iter()
            .filter_map(|name| subs.iter().copied().find(|s| s.get_name() == *name))
            .collect();
        let needs_synthetic_help =
            *heading == "Setup & utilities" && !items.iter().any(|s| s.get_name() == "help");
        if items.is_empty() && !needs_synthetic_help {
            continue;
        }
        if !sections.is_empty() {
            sections.push('\n');
        }
        let _ = writeln!(sections, "{heading}:");
        for sub in items {
            placed.insert(sub.get_name());
            append_command_row(&mut sections, sub, max_name);
        }
        if needs_synthetic_help {
            let _ = writeln!(
                sections,
                "  {:<max_name$}  Print this message or the help of the given subcommand(s)",
                "help"
            );
        }
    }

    let uncategorized: Vec<&Command> = subs
        .into_iter()
        .filter(|s| !placed.contains(s.get_name()))
        .collect();
    if !uncategorized.is_empty() {
        if !sections.is_empty() {
            sections.push('\n');
        }
        let _ = writeln!(sections, "Other commands:");
        for sub in uncategorized {
            append_command_row(&mut sections, sub, max_name);
        }
    }

    format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{sections}\nGlobal options:\n{{options}}\n{{after-help}}"
    )
}

fn append_command_row(out: &mut String, sub: &Command, width: usize) {
    let name = sub.get_name();
    let about = sub
        .get_about()
        .map(std::string::ToString::to_string)
        .unwrap_or_default();
    let escaped = about.replace('{', "{{").replace('}', "}}");
    let _ = writeln!(out, "  {name:<width$}  {escaped}");
}

/// Usage examples for every command group that is not itself a runnable leaf.
pub fn group_examples(dotted_group: &str) -> &'static str {
    match dotted_group {
        "cloud" => "\
Examples:
  # Sign in and link this fleet to Muster Cloud
  muster cloud login --endpoint https://cloud.muster.dev
  muster cloud link --workspace team-prod

  # Check link status or inspect open Cloud proposals
  muster cloud status
  muster cloud proposals",
        "provider" => "\
Examples:
  # List configured AI providers
  muster provider list

  # Register an Anthropic-compatible provider with a vault secret
  muster provider add acme --kind anthropic --base-url https://llm.acme.dev --key native://llm/acme

  # Assign a provider as Claude Code's active provider
  muster provider use acme --agent claude",
        "machine" => "\
Examples:
  # List enrolled machines
  muster machine list

  # Enroll and sync a remote workstation over SSH
  muster machine add dev@workstation.local --name workstation --role member
  muster machine sync workstation",
        "secret" => "\
Examples:
  # Add a secret from stdin and allow an agent to use it
  printf '%s' \"$API_KEY\" | muster secret add app/api --value-stdin --allow claude

  # List secrets (metadata only, never values)
  muster secret list

  # Run a command with an authorized secret injected in its environment
  muster secret exec --agent claude --env API_KEY=native://app/api -- env",
        "connection" => "\
Examples:
  # List available OAuth providers
  muster connection providers

  # Connect a GitHub account over OAuth and allow Claude Code
  muster connection add github --allow claude

  # List active connections
  muster connection list",
        "remote-agent" => "\
Examples:
  # Issue a bearer token for a remote agent reaching `muster mcp --http`
  muster remote-agent add hermes-cloud --label \"Hermes remote runner\"

  # List registered remote agents
  muster remote-agent list",
        "skill" => "\
Examples:
  # List managed skills
  muster skill list

  # Scaffold a new skill or subscribe to a Git skill repository
  muster skill add code-review --description \"Structured PR review checklist\"
  muster skill add --url https://github.com/org/skills --include review

  # Check and apply upstream skill updates
  muster skill check
  muster skill update --all",
        "skill.file" => "\
Examples:
  # List all files inside a skill
  muster skill file list my-skill

  # Read or update a file inside a skill
  muster skill file get my-skill --path SKILL.md
  muster skill file set my-skill --path notes.md --content \"# Notes\"",
        "member" => "\
Examples:
  # Invite a new team member and inspect membership
  muster member add alice --role member
  muster member list

  # Approve a pending member invitation
  muster member approve alice --recovery-key-stdin",
        "group" => "\
Examples:
  # List secret groups and their readers
  muster group list

  # Create a secret group and grant access to a member
  muster group create backend --reader alice --profile backend-dev
  muster group grant backend --reader bob",
        "profile" => "\
Examples:
  # List configuration profiles
  muster profile list

  # Show or update a profile from a TOML file
  muster profile show backend --toml
  muster profile set backend --from-file backend.toml",
        "mcp-server" => "\
Examples:
  # List declared MCP servers
  muster mcp-server list

  # Add a stdio MCP server with a runtime secret
  muster mcp-server add github --command npx --args=-y,@modelcontextprotocol/server-github --env GITHUB_TOKEN=native://ci/github --runtime-secrets

  # Enable Muster's built-in MCP server
  muster mcp-server builtin --on",
        "hub" => "\
Examples:
  # Print a line that adds another machine through this one
  muster hub invite",
        "schedule" => "\
Examples:
  # Enable periodic background sync every 15 minutes
  muster schedule enable --interval 15 --pull

  # Inspect or disable the schedule
  muster schedule status
  muster schedule disable",
        "self" => "\
Examples:
  # Check if a newer release is available
  muster self update --check

  # Update the installed muster binary
  muster self update",
        "import" => "\
Examples:
  # Import existing configuration from local coding agents
  muster import agents

  # Import dotfiles from chezmoi or secrets from Bitwarden Secrets Manager
  muster import chezmoi ~/.local/share/chezmoi
  muster import bws --group prod",
        "proposal" => "\
Examples:
  # List pending configuration proposals
  muster proposal list

  # Propose a manifest change and accept it
  muster proposal create --path muster.toml --contents \"$(cat muster.toml)\" --message \"Enable cursor\"
  muster proposal accept prop-123 --yes",
        "trust" => "\
Examples:
  # Inspect the signed fleet state and local trust pin
  muster trust show

  # Re-sign after deliberate manual edits to muster.toml
  muster trust resign --yes",
        _ => "",
    }
}

/// Usage examples for every leaf command in `registry::COMMANDS`.
pub fn command_examples(dotted_name: &str) -> &'static str {
    match dotted_name {
        "cloud.link" => "\
Examples:
  # Link this fleet to a specific Cloud workspace
  muster cloud link --workspace team-prod",
        "cloud.workspaces" => "\
Examples:
  # List Cloud workspaces visible to your account
  muster cloud workspaces
  muster cloud workspaces --format json",
        "cloud.login" => "\
Examples:
  # Authenticate to a Muster Cloud server in the browser
  muster cloud login --endpoint https://cloud.muster.dev

  # Print the sign-in URL instead of opening a browser
  muster cloud login --endpoint https://cloud.muster.dev --no-browser",
        "cloud.logout" => "\
Examples:
  # Remove stored local Cloud credentials
  muster cloud logout --yes",
        "cloud.export" => "\
Examples:
  # Export a verified workspace bundle
  muster cloud export --workspace team-prod --output workspace-backup.json",
        "cloud.status" => "\
Examples:
  # Check whether this fleet is linked to Muster Cloud
  muster cloud status",
        "cloud.unlink" => "\
Examples:
  # Detach this machine from Muster Cloud
  muster cloud unlink --yes",
        "cloud.proposals" | "cloud.proposals.list" => "\
Examples:
  # List open Cloud proposals (conflicts, enrollment, quorum)
  muster cloud proposals
  muster cloud proposals list --format json",
        "cloud.proposals.resolve" => "\
Examples:
  # Accept or reject an open Cloud proposal
  muster cloud proposals resolve prop-42 --yes
  muster cloud proposals resolve prop-42 --reject --yes",
        "provider.list" => "\
Examples:
  # List registered AI providers and which agents use them
  muster provider list",
        "provider.add" => "\
Examples:
  # Add an OpenAI-compatible provider referencing a vault secret
  muster provider add openrouter --kind openai --base-url https://openrouter.ai/api/v1 --default-model openai/gpt-4o --key native://llm/openrouter

  # Add a provider while reading its API key from stdin
  printf '%s' \"$API_KEY\" | muster provider add acme --kind anthropic --value-stdin --allow claude",
        "provider.rm" => "\
Examples:
  # Remove an AI provider
  muster provider rm acme --yes",
        "provider.login" => "\
Examples:
  # Run native subscription login for an agent provider
  muster provider login claude",
        "provider.use" => "\
Examples:
  # Point Claude Code at a specific provider, or clear the override
  muster provider use acme --agent claude
  muster provider use --agent claude --clear",
        "agents" | "agents.list" => "\
Examples:
  # List all agent adapters, scopes, and detected binaries
  muster agents
  muster agents list --format json",
        "agents.apply" => "\
Examples:
  # Render canonical config into all enabled agents, or just one
  muster agents apply
  muster agents apply --agent claude",
        "agents.definitions" => "\
Examples:
  # Show the adapter definitions in use and each agent's active layout
  muster agents definitions
  muster agents definitions --format json",
        "agents.definitions.update" => "\
Examples:
  # Download newer signed adapter definitions now
  muster agents definitions update
  muster agents definitions update --dry-run",
        "agents.install" => "\
Examples:
  # Install pinned agent CLIs from muster.lock
  muster agents install
  muster agents install --agent codex",
        "init" => "\
Examples:
  # Initialize this machine and import existing local agent config
  muster init --import --yes

  # Initialize a headless machine and save the recovery key to a file
  muster init --machine build-box --recovery-key-file ~/muster-recovery.key --yes",
        "schema" => "\
Examples:
  # Export the full manifest JSON Schema and command registry
  muster schema --format json

  # Inspect one command's parameter schema
  muster schema --command secret.add --format json",
        "status" => "\
Examples:
  # Show fleet status, machine role, and last sync
  muster status
  muster status --format json",
        "why" => "\
Examples:
  # Find where a rule or token appears across agent context layers
  muster why \"strict mode\" --agent claude
  muster why \"TODO|FIXME\" --regex --project .",
        "sync" => "\
Examples:
  # Pull/push the config repo and apply desired state
  muster sync

  # Join an existing fleet over Git with pinned trust
  muster sync --remote git@github.com:org/muster-config.git --expect-signer SHA256:abcd1234

  # Apply a project overlay in the current directory
  muster sync --project .",
        "plan" => "\
Examples:
  # Show exact pending changes without modifying any files
  muster plan
  muster plan --explain --project .",
        "effective" => "\
Examples:
  # Inspect merged instructions, skills, and MCP servers for one agent
  muster effective --agent claude --project .",
        "rollback" => "\
Examples:
  # Restore managed files to generation 4
  muster rollback 4 --yes",
        "invite" => "\
Examples:
  # Invite a teammate with access to a secret group (prints link and QR code)
  muster invite alice --group backend --role member

  # Invite with an expiring link and non-interactive exit
  muster invite bob --group ops --expires 48h --wait 0",
        "enroll" => "\
Examples:
  # Create an enrollment request for this machine in the shared repo
  muster enroll --name laptop-linux",
        "join" => "\
Examples:
  # Join with a machine invite from `muster hub invite` (kept out of the process list)
  MUSTER_INVITE=mj1... muster join

  # Clone an existing fleet repository and request enrollment
  muster join git@github.com:org/muster-config.git --name workstation",
        "start" => "\
Examples:
  # Create a fleet from what your agents use and print the line for your next machine
  muster start",
        "hub.invite" => "\
Examples:
  # Print a one-use, one-hour line that adds another machine
  muster hub invite

  # Put a VPN address first in the invite
  MUSTER_HUB_ADDRS=100.64.0.5 muster hub invite",
        "hub.serve" => "\
Examples:
  # Serve the fleet in the foreground (`muster hub invite` and `muster sync` start it in the background)
  muster hub serve",
        "approve" => "\
Examples:
  # Approve a pending machine and assign it to a member and profile
  muster approve workstation --role member --member alice --profile backend",
        "reject" => "\
Examples:
  # Reject a pending machine enrollment request
  muster reject unknown-host --yes",
        "revoke" => "\
Examples:
  # Revoke a machine and re-encrypt secret groups to exclude it
  muster revoke old-laptop --recovery-key-stdin --yes",
        "machine.list" => "\
Examples:
  # List all machines in the fleet
  muster machine list
  muster machine list --format json",
        "machine.add" => "\
Examples:
  # Enroll a remote Linux/macOS host over SSH
  muster machine add admin@server.internal --name prod-worker --role member",
        "machine.assign" => "\
Examples:
  # Update a machine's profile or SSH host
  muster machine assign workstation --profile backend --host oliver@10.0.0.5",
        "machine.isolate" => "\
Examples:
  # Preview a single-owner migration from the trusted admin workstation
  muster machine isolate --allow server=deploy --allow tablet=- --dry-run",
        "machine.sync" => "\
Examples:
  # Trigger `muster sync` on one or all remote machines over SSH
  muster machine sync workstation
  muster machine sync",
        "machine.rm" => "\
Examples:
  # Remove a machine from the fleet and re-encrypt vault groups
  muster machine rm old-laptop --yes",
        "secret.add" => "\
Examples:
  # Store a secret from stdin and authorize Claude Code
  printf '%s' \"$TOKEN\" | muster secret add ci/token --value-stdin --allow claude

  # Prompt via GUI dialog for a project-scoped secret
  muster secret add db/pass --prompt --reason \"Local staging DB\" --allow codex@api",
        "secret.prompt" => "\
Examples:
  # Ask the user for a secret through a graphical dialog
  muster secret prompt openai/key --reason \"Needed for integration tests\" --allow claude",
        "secret.list" => "\
Examples:
  # List secret references, groups, and allow policies
  muster secret list
  muster secret list --format json",
        "secret.allow" => "\
Examples:
  # Grant Codex access to a secret in a specific project
  muster secret allow native://ci/token --entry codex@web-app

  # Remove an agent or deny all agents
  muster secret allow native://ci/token --entry codex --remove
  muster secret allow native://ci/token --deny-all",
        "secret.cloud-enable" => "\
Examples:
  # Allow Muster Cloud to decrypt a secret's group for remote agents
  muster secret cloud-enable native://ci/token --recovery-key-stdin --yes",
        "secret.cloud-disable" => "\
Examples:
  # Exclude Muster Cloud and re-encrypt the group locally
  muster secret cloud-disable native://ci/token --recovery-key-stdin --yes",
        "secret.rotate" => "\
Examples:
  # Replace an existing secret's value from stdin
  printf '%s' \"$NEW_TOKEN\" | muster secret rotate ci/token --value-stdin",
        "secret.rm" => "\
Examples:
  # Remove a secret from the native vault
  muster secret rm ci/token --yes",
        "secret.get" => "\
Examples:
  # Check metadata/resolution without printing the plaintext value
  muster secret get native://ci/token

  # Explicitly reveal a secret value for an authorized agent
  muster secret get native://ci/token --agent claude --reveal --yes",
        "secret.run" => "\
Examples:
  # Run a subprocess with resolved secrets injected and redacted from logs
  muster secret run --agent claude --env API_KEY=native://app/api --yes -- curl -s https://api.example.com",
        "secret.exec" => "\
Examples:
  # Exec a command with inherited stdio and injected secrets (used by MCP wrappers)
  muster secret exec --agent claude --env GITHUB_TOKEN=native://ci/github -- npx -y @modelcontextprotocol/server-github",
        "secret.check" => "\
Examples:
  # Verify configured secret backends or one specific secret reference
  muster secret check
  muster secret check native://ci/token",
        "secret.requests" => "\
Examples:
  # List pending secret approval requests
  muster secret requests",
        "secret.approve" => "\
Examples:
  # Approve a pending secret lease request for 30 minutes
  muster secret approve req-abc123 --ttl 30m",
        "secret.deny" => "\
Examples:
  # Deny a pending secret approval request
  muster secret deny req-abc123",
        "secret.leases" => "\
Examples:
  # List active secret approval leases
  muster secret leases",
        "secret.revoke" => "\
Examples:
  # Revoke one lease or all active leases
  muster secret revoke lease-123
  muster secret revoke --all --yes",
        "connection.providers" => "\
Examples:
  # List supported OAuth connection providers
  muster connection providers",
        "connection.app" => "\
Examples:
  # Store OAuth client credentials from stdin
  printf 'id\nsecret\n' | muster connection app github --value-stdin",
        "connection.add" => "\
Examples:
  # Connect an account in your browser and allow Claude Code to use it
  muster connection add github --allow claude --scope repo,read:org",
        "connection.list" => "\
Examples:
  # List active and expiring OAuth connections
  muster connection list",
        "connection.rm" => "\
Examples:
  # Disconnect and revoke an OAuth connection
  muster connection rm github --yes",
        "secret.fetch" => "\
Examples:
  # Make an HTTP request with a credential attached by Muster's broker
  muster secret fetch native://github/pat --url https://api.github.com/user --agent claude",
        "secret.services" => "\
Examples:
  # List built-in API service rules for `secret fetch`
  muster secret services",
        "remote-agent.add" => "\
Examples:
  # Issue a bearer token for a remote agent identity
  muster remote-agent add hermes-prod --label \"Hermes Cloud\"",
        "remote-agent.list" => "\
Examples:
  # List remote agent identities
  muster remote-agent list",
        "remote-agent.revoke" => "\
Examples:
  # Immediately revoke a remote agent's token
  muster remote-agent revoke hermes-prod --yes",
        "skill.list" => "\
Examples:
  # List all managed skills and their sync state
  muster skill list
  muster skill list --format json",
        "skill.add" => "\
Examples:
  # Scaffold a new local skill
  muster skill add deploy-check --description \"Pre-deploy verification checklist\"

  # List skills available in a remote Git repository before installing
  muster skill add --url https://github.com/org/skills --list

  # Subscribe to specific skills from a Git repository
  muster skill add --url https://github.com/org/skills --include deploy-check

  # Vendor an upstream skill under another local name
  muster skill add --url https://github.com/org/skills --include teach --rename teach=learn",
        "skill.check" => "\
Examples:
  # Check upstream repositories for skill updates or deprecations
  muster skill check
  muster skill check deploy-check",
        "skill.import" => "\
Examples:
  # Import all unmanaged skills from detected agents
  muster skill import --all

  # Import one skill from a specific agent
  muster skill import my-skill --adapter claude",
        "skill.auto-update" => "\
Examples:
  # Enable or disable automatic skill updates during `muster sync`
  muster skill auto-update on
  muster skill auto-update off",
        "skill.customize" => "\
Examples:
  # Append local guidance to a subscribed skill
  muster skill customize code-review --append \"Always check SQL migrations.\"

  # Override frontmatter keys at render time
  muster skill customize learn --frontmatter \"description=Teach me a topic step by step\" --frontmatter disable-model-invocation=false

  # Drop one frontmatter override
  muster skill customize learn --unset-frontmatter description

  # Clear custom additions from a skill
  muster skill customize code-review --clear",
        "skill.pin" => "\
Examples:
  # Approve local changes to an own skill in skills.lock
  muster skill pin deploy-check",
        "skill.update" => "\
Examples:
  # Apply upstream updates to subscribed skills
  muster skill update --all
  muster skill update code-review --force",
        "skill.rm" => "\
Examples:
  # Remove a skill completely, or detach it from upstream tracking
  muster skill rm deploy-check --yes
  muster skill rm code-review --detach",
        "skill.file.get" => "\
Examples:
  # Read a file inside a managed skill
  muster skill file get deploy-check --path SKILL.md",
        "skill.file.set" => "\
Examples:
  # Write or update a file inside a managed skill
  muster skill file set deploy-check --path notes.md --content \"# Checklist\"",
        "skill.files" | "skill.file.list" => "\
Examples:
  # List all files and byte sizes inside a skill
  muster skill files deploy-check
  muster skill file list deploy-check",
        "member.add" => "\
Examples:
  # Invite a new team member
  muster member add alice --role member",
        "member.approve" => "\
Examples:
  # Approve a pending team member invitation
  muster member approve alice --recovery-key-stdin",
        "member.reject" => "\
Examples:
  # Reject a pending member invitation
  muster member reject bob --yes",
        "member.list" => "\
Examples:
  # List team members, roles, and attached machines
  muster member list",
        "member.role" => "\
Examples:
  # Promote or demote a team member
  muster member role alice --role admin",
        "member.profile" => "\
Examples:
  # Assign a personal configuration profile to a member
  muster member profile alice --profile backend",
        "member.rm" => "\
Examples:
  # Revoke a team member and all their machines
  muster member rm bob --recovery-key-stdin --yes",
        "group.create" => "\
Examples:
  # Create an encrypted secret group with readers
  muster group create infra --reader alice --profile ops",
        "group.list" => "\
Examples:
  # List secret groups, readers, and secret counts
  muster group list",
        "group.grant" => "\
Examples:
  # Grant a member or machine access to a secret group
  muster group grant infra --reader bob",
        "group.revoke" => "\
Examples:
  # Revoke a reader from a secret group
  muster group revoke infra --reader bob --yes",
        "group.rekey" => "\
Examples:
  # Re-encrypt a group after manual reader changes in muster.toml
  muster group rekey infra",
        "profile.list" => "\
Examples:
  # List configuration profiles
  muster profile list",
        "profile.show" => "\
Examples:
  # Inspect a profile in text or raw TOML
  muster profile show backend
  muster profile show backend --toml",
        "profile.set" => "\
Examples:
  # Create or update a profile from a TOML file
  muster profile set backend --from-file backend.toml",
        "profile.rm" => "\
Examples:
  # Remove an unused profile
  muster profile rm legacy --yes",
        "mcp-server.list" => "\
Examples:
  # List MCP servers configured in muster.toml
  muster mcp-server list",
        "mcp-server.add" => "\
Examples:
  # Add a stdio MCP server with runtime secret injection
  muster mcp-server add github --command npx --args=-y,@modelcontextprotocol/server-github --env GITHUB_TOKEN=native://ci/github --runtime-secrets

  # Add a remote HTTP MCP server
  muster mcp-server add docs --url https://mcp.example.com/sse",
        "mcp-server.rm" => "\
Examples:
  # Remove an MCP server from muster.toml
  muster mcp-server rm github --yes",
        "mcp-server.builtin" => "\
Examples:
  # Check whether Muster's built-in MCP server is enabled
  muster mcp-server builtin

  # Enable or disable Muster's built-in MCP server
  muster mcp-server builtin --on",
        "mcp-server.reveal" => "\
Examples:
  # Allow or disallow a secret reference to be revealed by Muster's MCP server
  muster mcp-server reveal native://app/api
  muster mcp-server reveal native://app/api --remove",
        "schedule.enable" => "\
Examples:
  # Sync every 15 minutes and pull from Git remote
  muster schedule enable --interval 15 --pull",
        "schedule.disable" => "\
Examples:
  # Disable periodic background sync
  muster schedule disable",
        "schedule.status" => "\
Examples:
  # Check scheduler status and backend (systemd / launchd)
  muster schedule status",
        "self.update" => "\
Examples:
  # Check whether a newer Muster release exists
  muster self update --check

  # Update to the latest release (or pin a specific version)
  muster self update
  muster self update --version 0.2.5",
        "doctor" => "\
Examples:
  # Diagnose local health, keys, and agent configs
  muster doctor

  # Apply safe automated repairs offline
  muster doctor --fix --offline",
        "import.agents" => "\
Examples:
  # Import instructions, MCP servers, and skills from local agents
  muster import agents

  # Import only from Claude Code without copying skills
  muster import agents --agent claude --no-skills",
        "import.bws" => "\
Examples:
  # Import secrets from Bitwarden Secrets Manager into the native vault
  muster import bws --project my-project --group prod",
        "import.chezmoi" => "\
Examples:
  # Import dotfiles from a chezmoi source directory
  muster import chezmoi ~/.local/share/chezmoi",
        "import.cuartel" => "\
Examples:
  # Import an existing Cuartel configuration directory
  muster import cuartel ~/.config/cuartel",
        "ui" => "\
Examples:
  # Launch the local web admin panel on 127.0.0.1
  muster ui

  # Print the one-time login URL as JSON without opening a browser
  muster ui --no-open --port 0 --format json",
        "uninstall" => "\
Examples:
  # Remove Muster scheduler units and local state (keeps agent files)
  muster uninstall --yes",
        "proposal.create" => "\
Examples:
  # Create a configuration proposal for review
  muster proposal create --path muster.toml --contents \"$(cat muster.toml)\" --message \"Add MCP server\"",
        "proposal.accept" => "\
Examples:
  # Accept a pending configuration proposal
  muster proposal accept prop-123 --yes",
        "proposal.list" => "\
Examples:
  # List pending configuration proposals
  muster proposal list",
        "enable" => "\
Examples:
  # Enable a skill or MCP server globally or for a project
  muster enable code-review
  muster enable code-review --project .",
        "disable" => "\
Examples:
  # Disable a skill or MCP server for a profile or project
  muster disable code-review --profile minimal",
        "mcp" => "\
Examples:
  # Run the MCP server over stdio pinned to a client agent
  muster mcp --agent claude

  # Serve remote agents over Streamable HTTP
  muster mcp --http 127.0.0.1:8765 --allow-origin https://claude.ai",
        "usage" => "\
Examples:
  # Summarize local agent usage over the last 7 days
  muster usage --since 7d --agent claude",
        "trust.show" => "\
Examples:
  # Print the fleet state digest, trust pin, and signer fingerprints
  muster trust show",
        "trust.resign" => "\
Examples:
  # Re-sign fleet state after deliberate manual edits to muster.toml
  muster trust resign --yes",
        "trust.cosign" => "\
Examples:
  # Co-sign or reject a pending governance change
  muster trust cosign --yes
  muster trust cosign --reject --yes",
        "trust.checkpoint" => "\
Examples:
  # Mark the current state as a new bootstrap origin
  muster trust checkpoint --recovery-key-stdin --yes",
        "history" => "\
Examples:
  # View apply generations, local events, and config commits
  muster history
  muster history --format json",
        "completion" => "\
Examples:
  # Bash (~/.bashrc)
  eval \"$(muster completion bash)\"

  # Zsh (~/.zshrc)
  muster completion zsh > \"${fpath[1]}/_muster\"

  # Fish (~/.config/fish/completions/muster.fish)
  muster completion fish > ~/.config/fish/completions/muster.fish

  # PowerShell ($PROFILE)
  muster completion powershell | Out-String | Invoke-Expression

  # Nushell
  muster completion nushell | save -f ~/.cache/muster/completions.nu",
        "version" => "\
Examples:
  # Show Muster version and target platform
  muster version
  muster version --format json",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::COMMANDS;

    #[test]
    fn every_registered_command_has_examples() {
        for spec in COMMANDS {
            let ex = command_examples(spec.name);
            assert!(
                ex.contains("Examples:") && ex.contains("muster "),
                "command `{}` is missing real examples",
                spec.name
            );
        }
    }
}
