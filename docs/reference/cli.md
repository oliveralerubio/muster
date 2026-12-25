# CLI reference

Generated from `muster::registry::COMMANDS`. Run `MUSTER_BLESS=1 cargo test --test integration test_docs::` to regenerate this file after changing commands.

Every ordinary command accepts the global options `--config <PATH>`, `--format text|json`, `--yes`, `--dry-run`, `--quiet`, `--verbose`, `--expect-signer <KEY>`, and `--expect-state <SHA256>`.

## `agents`

### `muster agents`

List agents and their adapters (files, scopes, capabilities).

Changes state: no.

Parameters: none.

### `muster agents apply`

Write the canonical agent configuration into each agent's native files.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `string` | no | Apply a single adapter (claude, codex, opencode) |

### `muster agents definitions`

Show the adapter definitions in use: tested agent versions and native layouts.

Changes state: no.

Parameters: none.

### `muster agents definitions update`

Download the latest signed adapter definitions (no new Muster binary needed).

Changes state: yes.

Parameters: none.

### `muster agents install`

Install the agent CLIs pinned in muster.lock, verifying each SHA-256.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `string` | no | Install a single agent from muster.lock |

### `muster agents list`

List agents and their adapters (files, scopes, capabilities).

Changes state: no.

Parameters: none.

## `approve`

### `muster approve`

Approve a machine's enrollment request and grant it vault access.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Name of the machine to approve |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |
| `--role` | `string` | no | Role to assign to the approved machine |
| `--profile` | `string` | no | Configuration profile to assign to the approved machine |
| `--member` | `string` | no | Team member who owns the machine (team mode; admins only) |
| `--host` | `string` | no | SSH host alias or user@host of the approved machine |

## `cloud`

### `muster cloud export`

Download a full verified export bundle of a Cloud workspace.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--output` | `string` | no | File to write the bundle to [default: muster-export-&lt;revision&gt;.bundle] |
| `--workspace` | `string` | no | Workspace ID to export [default: the linked workspace] |

### `muster cloud link`

Link this machine to a Cloud workspace.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--workspace` | `string` | no | Workspace ID (required when there is more than one) |

### `muster cloud login`

Sign in to a Cloud account.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--endpoint` | `string` | yes | Cloud service URL |
| `--no-browser` | `bool` | no | Do not open a browser |

### `muster cloud logout`

Remove the local Cloud account.

Changes state: yes.

Parameters: none.

### `muster cloud proposals`

List the open Cloud proposals of the linked workspace (conflicts, enrollment, quorum).

Changes state: no.

Parameters: none.

### `muster cloud proposals list`

List the open Cloud proposals of the linked workspace.

Changes state: no.

Parameters: none.

### `muster cloud proposals resolve`

Close an open Cloud proposal (the service decides who may).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Proposal ID (see muster cloud proposals) |
| `--reject` | `bool` | no | Mark the proposal rejected without incorporating it |

### `muster cloud status`

Show local Cloud link status.

Changes state: no.

Parameters: none.

### `muster cloud unlink`

Remove the local Cloud link.

Changes state: yes.

Parameters: none.

### `muster cloud workspaces`

List Cloud workspaces.

Changes state: no.

Parameters: none.

## `completion`

### `muster completion`

Generate shell completion scripts (bash, zsh, fish, powershell, elvish, nushell).

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<shell>` | `string` | yes | Target shell (bash, zsh, fish, powershell, elvish, nushell) |

## `connection`

### `muster connection add`

Connect an account in the browser (OAuth with PKCE) and declare it as a secret.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<service>` | `string` | yes | Provider id (see `muster connection providers`) |
| `--id` | `string` | no | Connection id, used in its reference oauth://&lt;id&gt; [default: the provider id] |
| `--scope` | `list` | no | Scope to request (repeatable) [default: the provider's default scopes] |
| `--allow` | `list` | no | Agent allowed to use the connection (repeatable): &lt;agent&gt; or &lt;agent&gt;@&lt;project&gt; |
| `--approval` | `string` | no | `each` to require a human approval (lease) before an agent uses it |
| `--temporary` | `bool` | no | Require a provider lifetime of at most one hour and discard the refresh token |
| `--no-browser` | `bool` | no | Print the authorization URL instead of opening the browser |
| `--port` | `int` | no | Loopback port for the callback [default: any free port, or the provider's fixed port] |
| `--redirect-uri` | `string` | no | Redirect URI to send instead of http://127.0.0.1:&lt;port&gt;/callback (an HTTPS forwarder to that port, for providers that refuse http) |
| `--timeout` | `int` | no | Seconds to wait for the browser [default: 300] |

### `muster connection app`

Store the client id and client secret of your OAuth app for a provider (stdin or a graphical prompt, never arguments).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<service>` | `string` | yes | Provider id (see `muster connection providers`) |
| `--value-stdin` | `bool` | no | Read two lines from stdin: the client id, then the client secret |
| `--prompt` | `bool` | no | Ask for the client id and secret in graphical dialogs |

### `muster connection list`

List connections and their state (active, expiring, needs_reconnect), never tokens.

Changes state: no.

Parameters: none.

### `muster connection providers`

List the OAuth providers Muster can connect and whether your app is configured.

Changes state: no.

Parameters: none.

### `muster connection rm`

Disconnect: revoke the grant at the provider when it can, delete the tokens and the declaration.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Connection id (the &lt;id&gt; of oauth://&lt;id&gt;) |

## `disable`

### `muster disable`

Disable an item.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<item>` | `string` | yes | Item as kind:name[@adapter] |
| `--project` | `string` | no | Project directory |
| `--profile` | `string` | no | Profile name |

## `doctor`

### `muster doctor`

Diagnose system health, agent configurations, permissions, repository and vault state.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--fix` | `bool` | no | Apply each diagnostic's repair: safe ones right away, ones that overwrite, move or cancel something after confirmation (backups kept) |
| `--check-keys` | `bool` | no | Opt in to checking OPENROUTER_API_KEY validity, expiry and spending limit with OpenRouter |
| `--offline` | `bool` | no | Skip optional API key network checks |

## `effective`

### `muster effective`

Show the effective configuration and its sources.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--project` | `string` | no | Apply the project layer in DIR/.muster/muster.toml to DIR's project files |
| `--agent` | `string` | no | Restrict output to one adapter |

## `enable`

### `muster enable`

Enable an item.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<item>` | `string` | yes | Item as kind:name[@adapter] |
| `--project` | `string` | no | Project directory |
| `--profile` | `string` | no | Profile name |

## `enroll`

### `muster enroll`

Generate machine identity and create an enrollment request in the config repo.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--name` | `string` | no | Name of this machine in the fleet [default: hostname] |

## `group`

### `muster group create`

Create a secret group with its readers and optional agent profile.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<group>` | `string` | yes | Secret group name |
| `--reader` | `string` | no | Reader to add or remove (member, group, machine or age recipient) |
| `--profile` | `string` | no | Profile name from [profiles] applied to this group's readers |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster group grant`

Grant a member, group, machine or recipient access to a secret group.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<group>` | `string` | yes | Secret group name |
| `--reader` | `string` | yes | Reader to add or remove (member, group, machine or age recipient) |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster group list`

List secret groups, readers, profiles and secret counts.

Changes state: no.

Parameters: none.

### `muster group rekey`

Review and apply manual reader drift for one secret group.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<group>` | `string` | yes | Secret group name |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster group revoke`

Revoke access to a secret group; lists secrets to rotate.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<group>` | `string` | yes | Secret group name |
| `--reader` | `string` | yes | Reader to add or remove (member, group, machine or age recipient) |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

## `history`

### `muster history`

List generations (see `muster rollback`), local events, and config repo commits.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--limit` | `int` | no | Newest items to show of each list (default: 10 as text, everything as JSON). Limited JSON adds `total` and `older`, and gives each generation's `file_count` instead of `files` |
| `--before` | `string` | no | Return only the items older than this cursor, taken from `older` in the previous page (needs --limit and JSON output) |

## `hub`

### `muster hub invite`

Print the one command that adds another machine to this fleet (valid once, for an hour; this machine serves the fleet to it, no Git remote needed).

Changes state: yes.

Parameters: none.

### `muster hub serve`

Serve this fleet to invited machines (started in the background by `muster hub invite` and `muster sync`).

Changes state: no.

Parameters: none.

## `import`

### `muster import agents`

Import what the agents on this machine already use (instructions, MCP servers, models, permissions, hooks, packages, providers, subagents, skills); secret values are never copied.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `list` | no | Agent to import from, repeatable [default: every stable agent with configuration on this machine] |
| `--no-skills` | `bool` | no | Leave unmanaged skills alone (by default they are imported too) |

### `muster import bws`

Import a Bitwarden Secrets Manager project into the native vault (values never shown).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--project` | `string` | no | Bitwarden project ID [default: every project the token can read] |
| `--group` | `string` | no | Vault group to store the secrets in [default: bws] |

### `muster import chezmoi`

Import a chezmoi source directory as managed dotfiles.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<source>` | `string` | yes | Directory to import from |

### `muster import cuartel`

Import a Cuartel configuration (instructions, MCP servers, secret references).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<source>` | `string` | yes | Directory to import from |

## `init`

### `muster init`

Create the config repo, this machine's identity, a recovery key and an empty vault.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--machine` | `string` | no | Name of this machine in the fleet [default: hostname] |
| `--import` | `bool` | no | Import the configuration the agents on this machine already use (same as `muster import agents` right after init) |
| `--only-detected` | `bool` | no | Enable only the agents installed here, or else the ones with configuration here ([agents] enabled), so `agents apply` does not create folders for agents you do not use |
| `--recovery-key-file` | `string` | no | Write the recovery key to this new file (mode 0600) instead of printing it |

## `invite`

### `muster invite`

Invite a person with one link or QR code: their new machine joins with your groups' secrets and configured agents.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name of the person you invite (created if new) |
| `--group` | `list` | no | Secret group the member gets (repeatable) |
| `--role` | `string` | no | Team role for a new member: admin or member [default: member] |
| `--remote` | `string` | no | Git URL the new machine uses for the fleet repo [default: this repo's remote]; give one with a token when the new machine has no Git credentials |
| `--expires` | `string` | no | How long the link works: e.g. 30m, 24h, 7d [default: 24h] |
| `--wait` | `int` | no | Seconds to wait here and approve the new machine [default: 900 on a terminal, 0 otherwise] |

## `join`

### `muster join`

Join an existing fleet from its Git remote and request enrollment, in one step.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<remote>` | `string` | no | Invitation link from `muster invite`, a machine invite (`mj1...`) from `muster hub invite`, or the Git URL of the fleet's config repo (`muster trust show` on an enrolled machine prints the full command) [default: $MUSTER_INVITE] |
| `--name` | `string` | no | Name of this machine in the fleet [default: hostname] |
| `--wait` | `int` | no | With an invitation: seconds to wait for the approval before giving up [default: 600] |

## `machine`

### `muster machine add`

Enroll a remote machine into the fleet over SSH (join, enroll, approve, sync).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<host>` | `string` | yes | SSH host alias or user@host of the machine to add |
| `--name` | `string` | no | Fleet name of the machine [default: its hostname] |
| `--role` | `string` | no | Role to assign to the machine |
| `--profile` | `string` | no | Configuration profile to assign to the machine |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster machine assign`

Assign a role, profile or SSH host to an enrolled machine.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Name of the machine |
| `--role` | `string` | no | Role to assign to the machine |
| `--profile` | `string` | no | Configuration profile to assign to the machine |
| `--member` | `string` | no | Team member who owns the machine (admins only) |
| `--host` | `string` | no | SSH host alias or user@host of the machine (empty to clear) |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster machine isolate`

Make this machine the sole fleet admin and limit each peer to named vault groups.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--allow` | `list` | yes | Repeat peer=group for each grant, or peer=- for no groups. Account for every peer |
| `--current-groups-only` | `bool` | no | Keep legacy defaults for future groups until every client supports explicit_readers |

### `muster machine list`

List all enrolled machines in the fleet.

Changes state: no.

Parameters: none.

### `muster machine rm`

Remove a machine from the fleet (alias for revoke).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Name of the machine to remove |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster machine sync`

Sync one or all remote fleet machines over SSH (first updating their muster when it is older than this one).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | no | Fleet name of the remote machine to sync [default: all remote machines] |

## `mcp`

### `muster mcp`

Run the Muster MCP server over stdio, or over Streamable HTTP with --http.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `string` | no | Pin client agent identity (e.g. claude, codex); stdio only |
| `--http` | `string` | no | Serve remote agents over Streamable HTTP at &lt;addr&gt;/mcp, e.g. 127.0.0.1:8765 behind a TLS proxy |
| `--allow-origin` | `list` | no | Browser Origin allowed to call the HTTP server (repeatable; default none) |
| `--fetch-timeout` | `int` | no | Seconds a secret_fetch call may take (default 30, at most 300) |
| `--max-response-bytes` | `int` | no | Largest upstream response secret_fetch accepts (default 1048576) |

## `mcp-server`

### `muster mcp-server add`

Add or replace an MCP server ([mcp.&lt;name&gt;], command xor url).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Server name (lowercase letters, digits and '-') |
| `--command` | `string` | no | Stdio command to run (e.g. `npx`; arguments via --args) |
| `--url` | `string` | no | Remote server URL (instead of --command) |
| `--args` | `list` | no | Command argument (repeat; use --args=-y for a flag or --args '-c,SCRIPT' for a flag with a value) |
| `--env` | `list` | no | Environment entry KEY=VALUE (repeat; VALUE may be a secret reference) |
| `--runtime-secrets` | `bool` | no | Inject stdio environment secrets when the server starts |
| `--no-runtime-secrets` | `bool` | no | Remove runtime secret injection from an existing server |
| `--header` | `list` | no | Remote header KEY=VALUE (repeat; VALUE may be a secret reference) |

### `muster mcp-server builtin`

Show or change registration of Muster's built-in MCP server.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--on` | `bool` | no | Register the built-in server on sync |
| `--off` | `bool` | no | Remove the built-in server on sync |

### `muster mcp-server list`

List the MCP servers declared in the manifest.

Changes state: no.

Parameters: none.

### `muster mcp-server reveal`

Add or remove a secret reference on the built-in MCP server's reveal list.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<reference>` | `string` | yes | Secret reference (e.g. native://ci/token) |
| `--remove` | `bool` | no | Remove the reference from the reveal list |

### `muster mcp-server rm`

Remove an MCP server from the manifest.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Server name (lowercase letters, digits and '-') |

## `member`

### `muster member add`

Invite a team member (pending until an admin approves).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name |
| `--role` | `string` | no | Team role: admin or member |

### `muster member approve`

Approve a pending member and grant their machines their groups.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster member list`

List team members, roles, status and machines.

Changes state: no.

Parameters: none.

### `muster member profile`

Assign a member's personal agent profile.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name |
| `--profile` | `string` | yes | Profile name from [profiles] (empty to clear) |

### `muster member reject`

Reject a pending member and discard their recorded approvals.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name |

### `muster member rm`

Revoke a member and all their machines; lists secrets to rotate.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster member role`

Change a member's role (admin or member).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Member name |
| `--role` | `string` | yes | Team role: admin or member |

## `plan`

### `muster plan`

Show what sync would change (exact diff, secrets redacted) without writing.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--project` | `string` | no | Apply the project layer in DIR/.muster/muster.toml to DIR's project files |
| `--explain` | `bool` | no | Also report the layer precedence and the layers that apply |
| `--unchanged` | `int` | no | List at most this many unchanged files per agent, and add `unchanged` with how many there are (default: list them all). Changed and drifted files are always listed |

## `profile`

### `muster profile list`

List named configuration profiles and where they are used.

Changes state: no.

Parameters: none.

### `muster profile rm`

Remove a profile from the manifest (refused while assigned).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Profile name |

### `muster profile set`

Create or replace a profile from a TOML file or inline text.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Profile name |
| `--from-file` | `string` | no | TOML file with the profile's [agents] and/or [mcp] tables |
| `--toml` | `string` | no | Profile as inline TOML text (instead of --from-file) |

### `muster profile show`

Show one configuration profile and where it is assigned.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Profile name |
| `--toml` | `bool` | no | Also render the profile as TOML (the `profile set --toml` form) |

## `proposal`

### `muster proposal accept`

Apply a proposed configuration change to the config repository.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Proposal identifier |

### `muster proposal create`

Record a proposed configuration change and return its plan.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--path` | `string` | yes | Relative path in the config repository |
| `--contents` | `string` | yes | Proposed file contents |
| `--message` | `string` | no | Explanation of the proposal |

### `muster proposal list`

List pending configuration proposals.

Changes state: no.

Parameters: none.

## `provider`

### `muster provider add`

Add or replace an AI provider.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | AI provider id (or adapter id for login) |
| `--kind` | `string` | yes | anthropic, openai, openai-compatible, ollama or google |
| `--base-url` | `string` | no | AI provider endpoint |
| `--default-model` | `string` | no | Default model |
| `--key` | `string` | no | Secret reference (never a plaintext key) |
| `--value` | `string` | no | Store this value in the native vault (prefer --value-stdin) |
| `--value-stdin` | `bool` | no | Read the native vault value from stdin |
| `--prompt` | `bool` | no | Prompt for the native vault value via graphical interface (never in chat, argv or stdout) |
| `--reason` | `string` | no | Short reason shown in the graphical prompt (requires --prompt) |
| `--allow` | `list` | no | Agent allowed to receive the native secret (repeatable) |

### `muster provider list`

List AI providers and their receiving agents (never key values).

Changes state: no.

Parameters: none.

### `muster provider login`

Run an agent's native subscription login on this machine.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | AI provider id (or adapter id for login) |

### `muster provider rm`

Remove an AI provider and its default selections.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | AI provider id (or adapter id for login) |

### `muster provider use`

Select or clear an AI provider for one agent.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | no | AI provider id (optional with --clear) |
| `--agent` | `string` | yes | Agent id |
| `--clear` | `bool` | no | Clear this agent's selection |

## `reject`

### `muster reject`

Reject a machine's pending enrollment request and discard its recorded approvals.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Name of the machine whose request to reject |

## `remote-agent`

### `muster remote-agent add`

Create a remote agent identity and print its bearer token once.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Identity id in kebab-case, e.g. claude-web |
| `--label` | `string` | no | Human-readable label, e.g. "Claude web (sales)" |
| `--rotate` | `bool` | no | Replace the token of an active identity (the old one stops working) |

### `muster remote-agent list`

List remote agent identities (never their tokens).

Changes state: no.

Parameters: none.

### `muster remote-agent revoke`

Revoke a remote agent identity; its next request is refused.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Identity id in kebab-case, e.g. claude-web |

## `revoke`

### `muster revoke`

Remove a machine from the fleet and re-encrypt secrets to exclude it.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Name of the machine to revoke |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

## `rollback`

### `muster rollback`

Restore the managed files of a previous generation.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<generation>` | `int` | yes | Generation number to restore |

## `schedule`

### `muster schedule disable`

Stop periodic sync and remove Muster's scheduler units.

Changes state: yes.

Parameters: none.

### `muster schedule enable`

Run `muster sync` periodically (systemd user timer, launchd agent or manual).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--interval` | `int` | no | Minutes between syncs (default 60) |
| `--pull` | `bool` | no | Only pull from the remote during scheduled sync (no push) |
| `--backend` | `string` | no | auto (default), systemd, launchd or manual |
| `--self-update` | `bool` | no | Before each sync, run `muster self update` on this machine (off by default) |

### `muster schedule status`

Show whether periodic sync is scheduled and by which backend.

Changes state: no.

Parameters: none.

## `schema`

### `muster schema`

Export the manifest JSON Schema and the command list.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--command` | `string` | no | Export one command by its dotted name |

## `secret`

### `muster secret add`

Store a new secret in the native vault.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<path>` | `string` | yes | Secret path as group/name (e.g. app/api) |
| `--value-stdin` | `bool` | no | Read the secret value from stdin |
| `--prompt` | `bool` | no | Prompt for the secret value in a graphical dialog (never echoed or returned) |
| `--reason` | `string` | no | Context shown in the graphical prompt explaining why the secret is needed |
| `value` (stdin/body) | `secret` | no | The secret value, supplied out of band (stdin for the CLI, request body for the panel); never an argument |
| `--allow` | `list` | no | Agent allowed to receive the secret (repeatable): &lt;agent&gt; everywhere or &lt;agent&gt;@&lt;project&gt; only in that project. Without it no agent receives it |

### `muster secret allow`

Edit which agents may receive a secret (its allow policy).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<reference>` | `string` | yes | Secret reference (e.g. native://app/api) |
| `--entry` | `list` | no | Agent allowed to receive the secret (repeatable): &lt;agent&gt; everywhere or &lt;agent&gt;@&lt;project&gt; only in that project. The entries replace the current list |
| `--deny-all` | `bool` | no | Set an explicit empty allow list: no agent (and no reveal) without a named, allowed agent |
| `--remove` | `bool` | no | Remove only the allow list; the approval policy (approval, approval_ttl) is preserved |

### `muster secret approve`

Approve a secret request from a human terminal.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Secret request id |
| `--ttl` | `string` | no | Approval duration, at most 24h (default approval_ttl or 15m) |

### `muster secret check`

Check secret provider availability or verify a reference.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<reference>` | `string` | no | Optional secret reference to verify |

### `muster secret cloud-disable`

Stop Muster Cloud from decrypting a secret's group (re-encrypts it without Cloud).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<reference>` | `string` | yes | Secret reference in the native vault (e.g. native://work/api); its whole group is marked |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster secret cloud-enable`

Let Muster Cloud decrypt a secret's group so agents connected to Cloud can use it.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<reference>` | `string` | yes | Secret reference in the native vault (e.g. native://work/api); its whole group is marked |
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |

### `muster secret deny`

Deny a pending secret request.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | yes | Secret request id |

### `muster secret exec`

Inject authorized secrets into a command with inherited stdin, stdout and stderr.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `string` | no | Declared calling agent (checked against secret access policies and approval leases) |
| `--project` | `string` | no | Project name for agent@project secret access policies |
| `--env` | `list` | no | Environment variable binding as VAR=&lt;reference&gt; (repeatable, e.g. API_KEY=native://app/api) |
| `<command>` | `list` | yes | Command and arguments to execute (pass after --) |

### `muster secret fetch`

Make an HTTP request with a secret attached by Muster; the response never contains the value.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<reference>` | `string` | yes | Secret reference, e.g. native://app/github |
| `--url` | `string` | yes | Absolute https:// URL allowed by the secret's usage rule |
| `--method` | `string` | no | HTTP method (default GET) |
| `--header` | `list` | no | Extra request header as "Name: value" (repeatable; never the credential header) |
| `--body` | `string` | no | Request body text |
| `--agent` | `string` | no | Agent identity the policy is checked for (adapter id or declared remote agent) |
| `--timeout` | `int` | no | Seconds before the request is abandoned (default 30, at most 300) |
| `--max-response-bytes` | `int` | no | Largest response body accepted (default 1048576) |

### `muster secret get`

Resolve a secret reference; values require --reveal.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `string` | no | Declared calling agent (checked at reveal time; not an identity boundary) |
| `<reference>` | `string` | yes | Secret reference (e.g. native://app/api, env://VAR, op://...) |
| `--reveal` | `bool` | no | Print the plaintext secret (requires confirmation) |

### `muster secret leases`

List active secret leases.

Changes state: no.

Parameters: none.

### `muster secret list`

List secret names, groups, readers and allowed agents (never values).

Changes state: no.

Parameters: none.

### `muster secret prompt`

Request a secret from the user via a graphical dialog and store it in the native vault without exposing the value.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<path>` | `string` | yes | Secret path as group/name (e.g. app/api) |
| `--reason` | `string` | no | Context shown in the graphical prompt explaining why the secret is needed |
| `--allow` | `list` | no | Agent allowed to receive the secret (repeatable): &lt;agent&gt; everywhere or &lt;agent&gt;@&lt;project&gt; only in that project |
| `--rotate` | `bool` | no | Replace the secret value if it already exists in the native vault |

### `muster secret requests`

List pending secret approvals.

Changes state: no.

Parameters: none.

### `muster secret revoke`

Revoke a secret lease or all leases.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<id>` | `string` | no | Lease id |
| `--all` | `bool` | no | Revoke all active leases |

### `muster secret rm`

Remove a secret from the native vault.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<path>` | `string` | yes | Secret path as group/name (e.g. app/api) |

### `muster secret rotate`

Replace an existing secret's value in the native vault.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<path>` | `string` | yes | Secret path as group/name (e.g. app/api) |
| `--value-stdin` | `bool` | no | Read the new secret value from stdin |
| `--prompt` | `bool` | no | Prompt for the new secret value in a graphical dialog (never echoed or returned) |
| `--reason` | `string` | no | Context shown in the graphical prompt explaining why the secret is rotated |
| `value` (stdin/body) | `secret` | no | The secret value, supplied out of band (stdin for the CLI, request body for the panel); never an argument |

### `muster secret run`

Run a command with resolved secrets injected into its environment or stdin and redacted from output.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--agent` | `string` | no | Declared calling agent (checked against secret access policies and approval leases) |
| `--env` | `list` | no | Environment variable binding as VAR=&lt;reference&gt; (repeatable, e.g. API_KEY=native://app/api) |
| `--stdin` | `string` | no | Secret reference to pipe to the command's stdin (e.g. native://app/api) |
| `<command>` | `list` | yes | Command and arguments to execute (pass after --) |

### `muster secret services`

List the known services a secret can name with `service = "<id>"`.

Changes state: no.

Parameters: none.

## `self`

### `muster self update`

Install the latest Muster release for this machine (or the one given by --version).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--check` | `bool` | no | Only report the current and latest version; change nothing |
| `--version` | `string` | no | Install this exact release (e.g. 0.3.0 or v0.3.0), also to go back to an older one |

## `skill`

### `muster skill add`

Scaffold an own skill, or subscribe to a git repository (owner/repo, owner/repo@skill, or --url).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | no | Name of a new own skill, or GitHub shorthand (owner/repo or owner/repo@skill) |
| `--description` | `string` | no | Description of a new own skill (SKILL.md frontmatter) |
| `--url` | `string` | no | Git URL or owner/repo shorthand of an external skills repository to subscribe to |
| `--ref` | `string` | no | Branch or tag to follow (default: the remote's default branch) |
| `--path` | `string` | no | Directory of the repository holding one directory per skill |
| `--include` | `list` | no | Only vendor these skills (repeatable or comma-separated) |
| `--rename` | `list` | no | Vendor an upstream skill under another local name, as upstream=local (repeatable or comma-separated) |
| `--source-name` | `string` | no | Id of the source in muster.toml and skills.lock (default: from the URL) |
| `--list` | `bool` | no | List available skills in the remote repository without installing anything |

### `muster skill auto-update`

Turn unattended updates of subscribed skills during `muster sync` on or off.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<state>` | `string` | no | on or off (true/false also accepted) |
| `--enabled` | `string` | no | Enable or disable auto-update (true or false) |

### `muster skill check`

Fetch upstream sources and report updates, deprecations and removals.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | no | Only check this skill |

### `muster skill customize`

Customize a skill at render time: append text to its SKILL.md or override frontmatter keys (upstream stays untouched).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Skill to customize |
| `--append` | `string` | no | Markdown appended to SKILL.md after a divider |
| `--frontmatter` | `list` | no | Set a top-level SKILL.md frontmatter key, as key=value (repeatable; true/false and numbers are typed, anything else is text) |
| `--unset-frontmatter` | `list` | no | Drop a frontmatter override by key (repeatable) |
| `--clear` | `bool` | no | Remove the customization of this skill |

### `muster skill file get`

Read a UTF-8 file inside a skill.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Skill name |
| `--path` | `string` | yes | Relative file path inside the skill |

### `muster skill file list`

List all files inside a skill with sizes.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Skill name |

### `muster skill file set`

Write a UTF-8 file inside a skill (at most 256 KB).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Skill name |
| `--path` | `string` | yes | Relative file path inside the skill |
| `--content` | `string` | yes | UTF-8 file content |

### `muster skill files`

List all files inside a skill with sizes.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Skill name |

### `muster skill import`

Import skills found in an agent's skills folder (subscribes when the upstream repository is known, else as own skills).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | no | Name of the skill folder to import (omit with --all) |
| `--all` | `bool` | no | Import every importable unmanaged skill in one run |
| `--adapter` | `string` | no | Agent whose skills folder holds it (default: the only one that has it) |

### `muster skill list`

List skills with origin, version and last known upstream status (offline).

Changes state: no.

Parameters: none.

### `muster skill pin`

Approve the current contents of an own skill in skills.lock.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Own skill to pin |

### `muster skill rm`

Remove a skill, or with --detach keep a subscribed skill as an own skill.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | yes | Skill name |
| `--detach` | `bool` | no | Keep the files as an own skill and stop following its source |

### `muster skill update`

Apply upstream changes to subscribed skills (never removes; see `skill rm`).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<name>` | `string` | no | Skill to update |
| `--all` | `bool` | no | Update every subscribed skill |
| `--force` | `bool` | no | Overwrite local modifications |

## `start`

### `muster start`

Set up this machine with no questions: create the fleet (importing what your agents already use), apply it, and print the one command that adds your next machine.

Changes state: no.

Parameters: none.

## `status`

### `muster status`

Show fleet status and this machine's membership.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--quick` | `bool` | no | Do not check whether this machine matches the shared setup: leaves out `convergence` and the diagnostics of that check |

## `sync`

### `muster sync`

Pull/push the config repo, then apply the desired state (backup, generation).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--expect-state` | `string` | no | Payload SHA-256 (from `muster trust show` on a trusted machine) of the one fleet state this machine may take as its origin when it pins a fleet for the first time |
| `--expect-signer` | `string` | no | Full public key (musterpk1...) or full 256-bit fingerprint (SHA256:&lt;64 hex&gt;) the fleet signer must have when this machine pins the fleet for the first time |
| `--remote` | `string` | no | Set the git remote URL of the config repo (joins an existing fleet) |
| `--pull` | `bool` | no | Only pull from the remote (no push) |
| `--push` | `bool` | no | Only push to the remote (no pull) |
| `--project` | `string` | no | Apply the project layer in DIR/.muster/muster.toml to DIR's project files |

## `trust`

### `muster trust checkpoint`

Mark the current accepted state as a bootstrap origin (recovery key or k admins).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |
| `--yes` | `bool` | no | Confirm the checkpoint without an interactive prompt |

### `muster trust cosign`

Add an admin co-signature to a pending governance change.

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |
| `--yes` | `bool` | no | Confirm the co-signing without an interactive prompt |
| `--reject` | `bool` | no | Reject and discard the pending governance proposal, reverting to the last accepted pin |

### `muster trust resign`

Re-sign fleet state after deliberate manual changes to muster.toml (admins only).

Changes state: yes.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--recovery-key` | `string` | no | Rejected: use --recovery-key-stdin or MUSTER_RECOVERY_KEY instead |
| `--recovery-key-stdin` | `bool` | no | Read offline recovery key from standard input |
| `--yes` | `bool` | no | Confirm the re-signing without an interactive prompt |

### `muster trust show`

Print the current fleet state, local trust pin, and signer fingerprints.

Changes state: no.

Parameters: none.

## `ui`

### `muster ui`

Serve the web admin interface on 127.0.0.1 with a one-time login token (a second call reuses the running panel).

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--port` | `int` | no | Port to listen on (default 47821; 0 = random free port) |
| `--no-open` | `bool` | no | Do not open a browser; only print the URL |

## `uninstall`

### `muster uninstall`

Remove Muster's scheduler units and local state; agent files stay as last applied.

Changes state: yes.

Parameters: none.

## `usage`

### `muster usage`

Report local agent usage.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `--since` | `string` | no | Lookback in days (e.g. 14d) |
| `--agent` | `string` | no | Filter by agent |
| `--max-file-bytes` | `int` | no | Maximum transcript size |
| `--project` | `string` | no | Filter by project directory |

## `version`

### `muster version`

Print Muster version and platform information.

Changes state: no.

Parameters: none.

## `why`

### `muster why`

Find text in agent context.

Changes state: no.

| Parameter | Kind | Required | Description |
|---|---|---|---|
| `<text>` | `string` | yes | Text to find |
| `--project` | `string` | no | Apply the project layer in DIR/.muster/muster.toml to DIR's project files |
| `--agent` | `string` | no | Limit to one agent |
| `--regex` | `bool` | no | Interpret text as a regular expression |
| `--limit` | `int` | no | Return only the first matches, and add `total` with how many there are (default: every match) |
