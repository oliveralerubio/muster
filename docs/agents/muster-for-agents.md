# Muster for AI Agents

Guide for autonomous and human-supervised AI agents interacting with Muster via the CLI or over the Model Context Protocol (MCP).

## Operating Modes

Agents interact with Muster through two surfaces:

1. **MCP stdio server (`muster mcp`):** Native JSON-RPC 2.0 tool interface with safety boundaries. Mutating actions are gated behind a proposal workflow.
2. **CLI (`muster --format json <command>`):** The CLI writes a JSON envelope to stdout and logs to stderr. Use the diagnostic code to decide how to handle a confirmation.

## Output Contract & JSON Envelope

Every CLI command with `--format json`, and every MCP tool call result, produces exactly one JSON envelope:

```json
{
  "schema_version": 1,
  "command": "status",
  "ok": true,
  "result": { ... },
  "diagnostics": []
}
```

- `schema_version`: Always `1`.
- `command`: Canonical dotted command name (e.g., `status`, `proposal.create`, `secret.list`).
- `ok`: `true` when the operation succeeded, `false` otherwise.
- `result`: Command-specific payload on success (`null` on failure).
- `diagnostics`: Array of structured diagnostic items:
  - `code`: Stable machine-readable error/warning code (e.g., `usage`, `security`, `invalid_config`, `outdated_binary`, `drift`).
  - `message`: Human-readable summary.
  - `severity`: `"error"`, `"warning"`, or `"info"`.
  - `path`: (Optional) Associated filesystem path.
  - `suggestion`: (Optional) Command or hint to resolve the diagnostic.

## Recover from a command failure

Each failure in the table produces one error diagnostic. Read `diagnostics[].code` and `diagnostics[].suggestion` to choose the next step.

| Code | Exit | What to do |
|---|---|---|
| `not_initialized` | 1 | Run `muster init` for a new fleet. Follow the join command in the message for an existing fleet. |
| `confirmation_required` | 2 | Repeat the command with `--yes` when you have permission to confirm. |
| `approval_required` | 2 | Ask the user to run `muster sync` in a terminal or approve the listed items in `muster ui`. Never add `--yes` to pass this check. |
| `secret_not_found` | 1 | Run `muster secret list` to check the reference. |
| `secret_policy_requires_agent` | 5 | Use `suggestion` to add your agent ID to the original command. For `secret.run`, keep everything after `--`. |
| `secret_not_allowed_for_agent` | 5 | Ask the user to run the suggested `muster secret allow <ref> --entry <agent>` command. |
| `secret_approval_required` | 5 | Ask the user to run the suggested `muster secret approve <id>` command. |
| `unknown_agent_id` | 2 | Choose an ID from `suggestion`. |
| `governance_mismatch` | 5 | If the changes were intentional, ask an admin to run `muster trust resign`. |
| `proposal_governance_field` | 5 | Ask an admin to make the change. |
| `proposal_not_found` | 1 | Run `muster proposal list` to check the ID. |
| `locked` | 1 | Wait for the other command to finish, then retry. |

For CLI syntax errors, `command` names the deepest resolved subcommand or `muster`. The suggestion includes the usage line, any parser tip, and a help command.
Use `muster schema --command secret.get --format json` to look up flags for one command. Pass the command's dotted name.
For remote sync, review and approve on the target machine. For a remote enrollment that can install Muster, repeat the enrollment command in a terminal.

## Exit Codes

Muster CLI exits with predictable process codes:

| Code | Name | Description |
|---|---|---|
| `0` | Success | Command succeeded (including valid `--dry-run`). |
| `1` | Operational | State or environment failure (uninitialized repo, missing secret, doctor failure). |
| `2` | Usage | Invalid flags, syntax, missing arguments, or interactive prompt without `--yes` in non-TTY. |
| `3` | Invalid Config | Parse failure in `muster.toml` or invalid manifest schema. |
| `4` | Unavailable | External dependency (git) or secret provider CLI unavailable. |
| `5` | Security | Unauthorized action, recipient key mismatch, or self-approval attempt. |
| `130` | Interrupted | SIGINT received (clean termination). |

## MCP server (`muster mcp`)

The MCP server runs over stdio using newline-delimited JSON-RPC 2.0. On a new
fleet, `muster sync` registers it in each enabled agent that supports stdio MCP.
Each entry starts `muster mcp --agent <id>` with that agent's ID.

On an existing fleet, run `muster mcp-server builtin --on` followed by
`muster sync`. Run `muster mcp-server builtin --off` and sync to remove the
built-in entries. In team mode, an admin changes this setting. Run
`muster mcp-server builtin` to check the setting. A declared `[mcp.muster]`
takes precedence. Use `muster disable mcp:muster@<id>` and sync to disable the
server for one agent. The `effective` command reports the built-in server with
`"layer": "builtin"`.

### Supported tools

| Tool | Registry Equivalent | Description | Mutating? |
|---|---|---|---|
| `status` | `status` | Fleet machines, sync state, local machine identity | No |
| `doctor` | `doctor` | Machine health, binary versions, permissions (`fix` is hidden) | No |
| `plan` | `plan` | Desired vs. current state diff (secrets redacted) | No |
| `effective` | `effective` | Effective configuration and its sources | No |
| `why` | `why` | Find text in agent context | No |
| `usage` | `usage` | Local agent usage | No |
| `provider_list` | `provider.list` | AI endpoint settings, key references and receiving agents | No |
| `skill_list` | `skill.list` | Skills, their origins and versions | No |
| `mcp_server_list` | `mcp-server.list` | MCP servers declared in the manifest | No |
| `proposal_list` | `proposal.list` | Pending configuration proposals | No |
| `secret_list_meta` | `secret.list` | Secret metadata, groups, readers, allowed agents (never secret values) | No |
| `propose_change` | `proposal.create` | Stashes a proposed config change and returns its plan | Proposal only |
| `secret_reveal` | `secret.get --reveal` | Reveals an explicitly allowlisted secret reference | Read-only |

The `effective`, `why`, and `usage` tools use global scope. Use the CLI for
`--project` or `usage --max-file-bytes`.

### Over HTTP (`muster mcp --http`)

`muster mcp --http 127.0.0.1:8765` serves the same tools over Streamable HTTP
to remote agents (Claude web, Hermes, OpenClaw), plus `secret_fetch`: the agent
names a secret and an HTTP request, Muster attaches the credential within the
secret's usage rule and returns the response without the value. Each remote
agent authenticates with its own bearer token (`muster remote-agent add`). See
[Connect remote agents](../guides/remote-agents.md).

### Safety boundaries

Use `propose_change` to request configuration changes. A human accepts the
proposal and runs `muster sync`.

To grant an agent access to a secret over MCP, set both the secret's allow
policy and the server's reveal list.

```sh
muster secret allow native://ci/deploy_token --entry claude
muster mcp-server reveal native://ci/deploy_token
```

Use `muster mcp-server reveal native://ci/deploy_token --remove` to remove the
MCP grant. In team mode, an admin manages the reveal list.

When you configure the server by hand, pass `--agent <id>` to pin its agent.
Without that flag, Muster checks the exact client name in the MCP
`initialize` request, such as `codex-mcp-client`. A denied reveal returns a
`security` diagnostic and `isError: true`.

If the server lists the reference but the secret's policy excludes the identified
agent, the diagnostic code is `secret_not_allowed_for_agent`.

- **Secret isolation in generated configs:** deny by default. When Muster renders an agent's MCP `env`/`headers`, a secret reference resolves only if its `[secrets."<ref>"] allow` grants that agent (`agent` everywhere, `agent@project` only in that project's scope). Otherwise the key is omitted and a `secret_not_allowed_for_agent` warning is emitted.

## Effective configuration

`muster effective --format json` reports active layers, origins, instructions, skills, MCP servers, subagents, per-adapter disk states, unmanaged extras, approximate token totals, and warnings. Use `--project DIR` for a project and `--agent ID` to select an adapter. The read-only web route `GET /api/effective` returns the same result as the CLI.

## Agent Skills

`[agents.skills] source = "skills"` in `muster.toml` points to a folder with one subfolder per skill (`SKILL.md` with `name` and `description` frontmatter, plus any files). `agents apply` / `sync` install them for every supported agent:

| Agent | User scope | Project scope |
|---|---|---|
| Claude Code | `~/.claude/skills/<skill>/` | `.claude/skills/<skill>/` |
| Codex | `~/.agents/skills/<skill>/` | `.agents/skills/<skill>/` |
| OpenCode | `$XDG_CONFIG_HOME/opencode/skills/<skill>/` | `.opencode/skills/<skill>/` |
| Antigravity CLI | `~/.gemini/antigravity-cli/skills/<skill>/` | `.agents/skills/<skill>/` |

- Project scope uses `<project>/.muster/muster.toml`; Codex and Antigravity share `.agents/skills`.
- Removed skills are deleted on the next apply; hand-added skills are never touched.
- Invalid skills (no `SKILL.md`, or missing `name`/`description`) are skipped with a `skill_invalid` warning; exit code stays `0`.

### Skill lifecycle commands

- Own skills: `muster skill add <name> --description "..."` scaffolds `<source>/<name>/SKILL.md`.
- Subscriptions: `muster skill add --url <git> [--ref <ref>] [--path <dir>] [--include a,b] [--source-name <id>]` adds `[[agents.skills.remote]]` to `muster.toml` and vendors the skills into the skills folder.
- `skill.list` is offline: it reads `skills.lock`, the per-machine status cache (`<state>/skills-status.json`) and on-disk hashes. Each skill has `origin`, `version`, `updated_at`, `status`, `modified`, `needs_attention`.
- `skill.check [name]` fetches sources (shallow git into `$XDG_CACHE_HOME/muster/skill-sources/`). Diagnostics: `skill_update_available`, `skill_new_available` (also listed under `new`), `skill_deprecated`, `skill_upstream_removed`, `skill_source_unreachable`.
- `skill.update <name>|--all [--force] [--dry-run] --yes`: result `updated[].files` has `added`, `changed`, `removed`. Refuses `upstream_removed` and locally `modified` skills (unless `--force`).
- `skill.rm <name> --yes` deletes; `--detach` keeps a subscribed skill as `origin = "local"`.
- Statuses: `local | up_to_date | update_available | deprecated | upstream_removed | unknown`. Deprecated wins over update_available. Nothing is updated or deleted without an explicit command.
- Team mode: `add`, `update`, `rm` need an admin (exit 5 otherwise); `list` and `check` are open to members.
- Web API: `GET /api/skills`, `POST /api/skills/check|add|update|rm` (`{"confirm": true}` for update/rm).

## Scheduled sync and adding machines

- `muster schedule enable [--pull]` installs the systemd timer / launchd agent. With `--pull` the scheduled command is `sync --pull --quiet` (fetch and apply, never push). Scheduled runs never pass `--yes`, so new hooks and declared MCP servers wait for a human. `schedule status` reports `pull`, `self_update` and `last_self_update`.
- `muster self update [--check] [--version <tag>]` (CLI only, not an MCP tool or web route) installs the latest Muster release for this machine, or the exact `--version` (also older). Without `--version` it never downgrades. Result: `current`, `latest`, `target_version`, `update_available`, `updated` (false when already current, exit 0), `asset`, `sha256`, `path`, `check`, `dry_run`. Checksum mismatch exits 5; a missing build for this platform exits 4; a binary that does not start, an unwritable directory or a package-manager path (`/Cellar/`, `/homebrew/`, `/nix/store/`) fail without changing anything. `muster schedule enable --self-update` runs it before each scheduled sync on this machine; a failed update never stops the sync and is recorded in `status.self_update`. See [Updating Muster](../guides/updating.md).
- `muster machine add <ssh-host> [--name N] [--role R] [--profile P] [--recovery-key-stdin]` enrolls a remote machine in one go (mutating; without a terminal it stops with `confirmation_required`, so repeat it with `--yes` when the user asked to add the machine). It runs, over `ssh -o BatchMode=yes`: probe platform/hostname, ensure `muster` exists on the host (copied to `~/.local/bin/muster` only if OS and architecture match this machine, else it fails with an install hint), `sync --remote <origin> --pull` on the host (skipped if it already has a config repo), `enroll`, then here: pull, approve, push; then it copies this machine's approved MCP server and hook definitions to the new host's pre-approvals and runs `sync` on the host.
- Requirements: the config repo has a git remote, this machine is a fleet member (or gives the recovery key), a clean config repo, and the host has its own git access to the remote (read, plus write for the enrollment request). Muster never copies credentials, and refuses remote URLs with embedded passwords.
- The host sync runs without `--yes`. An MCP server or hook whose definition is exactly one this machine approved (or imported from its own agent files) applies; one that differs, for example a change pushed to the repo in between, makes the sync exit 2. The result then has `status: "enrolled_needs_approval"`, `applied: false` and `pending_approvals`; the human runs `muster sync` on the host. Agent installs stay pending. Nothing else is auto-approved.
- A machine that does not answer is given up on after 10 s (60 s behind a `ProxyJump` or `ProxyCommand`), and a link that goes silent after 60 s; a slow but answering machine is not cut off. `ConnectTimeout` and `ServerAliveInterval` in your ssh config win (an interval of 0 is ssh's default and counts as unset). `muster sync` then warns `remote_sync_failed` with the machine's name and goes on.
- `--dry-run` prints the steps without running ssh. Tests (and unusual setups) can replace the programs with `MUSTER_SSH` / `MUSTER_SCP`.
- Result: `machine`, `host`, `recipient`, `platform`, `status`, `steps`, `applied`, `pending_approvals`.
- A host with no config yet can also join by hand: `muster sync --remote <url> --pull` fetches the repo without applying anything.

## Proposal Flow (Agents Proposing Changes)

When an agent needs to adjust Muster configuration (e.g. adding an MCP server, tuning agent instructions, modifying dotfiles):

1. **Agent proposes a change (`propose_change` tool):**
   ```json
   {
     "path": "muster.toml",
     "contents": "...",
     "message": "add postgres MCP server"
   }
   ```
   To propose enabling or disabling an item, supply the complete `muster.toml`
   with the item moved between the `enable` and `disable` arrays under
   `[agents.toggles]` (or `[profiles.<name>.agents.toggles]` for a profile).
   For example, `disable = ["skill:demo@claude"]` disables that skill for
   Claude. Preserve the rest of the manifest. Project configuration outside
   the config repository cannot be proposed through this flow.
2. **Muster validates and stashes:**
   - Validates paths: restricted to configuration files (cannot escape, cannot touch `vault/`, `.git/`, or `proposals/`).
   - If targeting `muster.toml`, checks manifest syntax and schema.
   - Computes an isolated plan showing the exact diff and required approvals.
   - Writes proposal files to `<config>/proposals/<id>/`.
   - Returns the proposal ID and engine plan.
3. **Human reviews and accepts:**
   - Human inspects: `muster proposal list` or checks the plan.
   - Human accepts: `muster proposal accept <id>` (copies files into config repo and creates git commit).
   - Human syncs: `muster sync` (runs standard plan and interactive approval for new hooks and declared MCP servers).


## AI providers

`muster provider list --format json` reports named AI endpoints and key
references, never resolved values. Configure `[providers.<id>]` with `kind`,
optional `base_url`, `default_model`, and a secret reference `key`; select it
with `muster provider use <id> --agent <agent> --yes`. Add `--clear` to unset
the base selection. Profile fields override individually and `plan --explain`
shows their sources. A per-agent model wins over the provider default.
The result also has `subscriptions`: per `claude`/`codex`, `installed` and
`logged_in` (null when not installed), from the agent's native status command.

Use `provider add ... --value-stdin` with a `native://` key to vault a piped
value. Do not use `--value` in scripts; it can leak through shell history and
process arguments. Keys written to native agent configs are plaintext there,
even though the repository vault remains encrypted. For Codex `env://` keys,
export the referenced variable in Codex's own environment too.

**Subscription logins are one command per agent per machine.** Run
`muster provider login claude --yes` or `muster provider login codex --yes`
in that machine's terminal. Muster runs native status/login commands, never
copies OAuth tokens or reads `auth.json`, `.credentials.json` or Keychain.
This is not a zero-setup login sync. The panel does not offer an interactive
login route; it directs users to their terminal.

MCP exposes `provider_list`, but not `provider_add`, `provider_rm`,
`provider_use` or `provider_login`. Propose endpoint/selection edits to
`muster.toml` with `propose_change`; a person reviews and accepts them before
normal sync. This preserves the existing mutation policy, not accidental
surface parity. The web panel offers list/add/remove/use routes with its
normal session and confirmation requirements.

`muster import agents --dry-run --format json` reports what the agents on
this machine already use (instructions, MCP servers, models, Claude
permissions and hooks, Pi packages, providers, subagents, skills) before
`muster import agents` commits it. Literal secrets are dropped with
`literal_secret_dropped`; `${VAR}` becomes `env://VAR`. Existing entries are
kept and reported as `import_conflict`. `muster init --import` runs it right
after init, and `--only-detected` enables only the agents installed here.

`muster import cuartel <directory> --dry-run --format json` detects native
`.claude/settings.json`, `.codex/config.toml` and
`.config/opencode/opencode.json` endpoints. `import chezmoi` detects their
normalized source-tree equivalents. Both propose `[providers]` entries with
placeholder `env://MUSTER_IMPORTED_<ID>_KEY` references instead of copying key
values; fill these references and configure `allow`, then select receiving
agents. Native login stores are not imported. `doctor --offline` checks local
availability and subscription login; `doctor --check-keys` opts into online key
checks. Codex `wire_api = "chat"` for OpenAI-compatible kinds is an assumption
not documented by installed CLI help; Anthropic and Google kinds are skipped.


## Runtime secret approvals

For a secret that needs human approval, configure:

```toml
[secrets."native://app/key"]
allow = ["claude"]
approval = "each"
approval_ttl = "15m"
```

The default is `approval = "none"`. Durations accept `s`, `m`, or `h`, up to
24h. Use `muster secret get native://app/key --agent claude --reveal --yes`
for agent calls. The current `allow` is checked on every reveal, even with a
lease. Denial returns exit 5 and `secret_not_allowed_for_agent`. Without a
lease, exit 5 and `secret_approval_required` include a suggested approval
command. Repeated requests reuse the pending request. MCP `secret_reveal`
uses its initialized agent and follows the same approval check.

A person reviews `muster secret requests` and runs `muster secret approve <id>`
in a real terminal, or approves in the panel with a confirmed session.
`--yes` without a terminal cannot approve. `--ttl 5m` overrides the configured
duration, up to 24h. `secret deny <id>` removes a request. `secret leases` lists active
approvals, and `secret revoke <id>` or `secret revoke --all` removes them.
Approve, deny, and revoke are never MCP tools. Human CLI reveals without an
agent retain ordinary confirmation. Local state and audit contain no values.

Agent ids for `--agent` are the Muster adapter ids: `claude`, `codex`,
`opencode`, `antigravity`, `pi`, `hermes`. Use the id, not the product name,
though aliases such as `claude-code`, `claudecode`, `codex-cli`, `agy` and
`pi-coding-agent` are accepted and recorded under the canonical id. The exact
call is `muster secret get native://<group>/<name> --agent claude --reveal --quiet --yes`;
`--yes` is required without a terminal. When `--agent` is missing and the secret
has a policy, Muster infers the agent from the environment (`CLAUDECODE`,
`CODEX_THREAD_ID`, `OPENCODE_SESSION_ID`, `ANTIGRAVITY_AGENT`,
`PI_CODING_AGENT`, `AI_AGENT`) only if exactly one is detected, and reports
`secret_agent_inferred`. With none or several (nested agents),
`secret_policy_requires_agent` lists the candidates or the known ids in the
message and puts the command to rerun in `suggestion`. An unknown id returns
exit 2 and `unknown_agent_id`. A valid id the policy excludes returns exit 5
and `secret_not_allowed_for_agent`. The message lists the current allow entries.

CLI agent names and MCP client names are self-declared, not authenticated.
These controls provide traceability and prevent accidental delivery, not
isolation from malicious processes running as the same OS user. Leases allow
repeated reveals until expiry. Revocation cannot erase delivered credentials.

Claude providers with `api_key_helper = true` include `--agent claude` in the
helper. With approval `each`, the generated cache interval is at most 60s and
never exceeds `approval_ttl`. Claude's
[documented default](https://code.claude.com/docs/en/settings-reference#apikeyhelper)
is five minutes. Cached keys can outlive revocation or lease expiry until the
next refresh. OpenCode `env://VAR` providers use
[documented environment substitution](https://opencode.ai/docs/config/#env-vars)
and require that variable in OpenCode's environment. This avoids writing the
value into settings but does not enforce leases. Use the runtime Claude helper
or MCP for lease checks; static configuration injection does not check them.

Agent installs preserve versions newer than `muster.lock` and emit the warning
`agent_newer_than_pin`, suggesting a pin bump. Status includes `kept_newer` and a
note for these agents; they count as converged when a platform artifact exists.

## Graphical secret capture & blind secret use

Agents must never ask a human to paste a secret in chat or pass a secret in CLI
arguments (`argv`). Instead, an agent can trigger an out-of-band graphical
prompt and subsequently consume the secret by reference without the plaintext
ever entering conversation transcripts or model-accessible output.

### 1. Requesting a secret via GUI (`secret.prompt`)

```sh
muster secret prompt <group>/<name> [--reason "<text>"] [--allow <agent>] [--rotate] --format json
```

Equivalent flags `--prompt [--reason "<text>"]` are also accepted on
`muster secret add`, `muster secret rotate`, and `muster provider add` (with a
`native://` key reference).

- **Out-of-band capture:** Muster opens a native graphical dialog (`MUSTER_ASKPASS`
  when configured, macOS `osascript` native dialog, Linux `zenity`, `kdialog`,
  or Assuan `pinentry-*` when `DISPLAY`/`WAYLAND_DISPLAY` is present) or falls
  back to an ephemeral localhost browser dialog (`127.0.0.1:0`).
- **No model-visible token or value:** For the localhost browser fallback, Muster
  launches the browser directly with a one-time URL token, exchanges it on first
  visit for an `HttpOnly; SameSite=Strict` session cookie plus a per-session
  CSRF token, and shuts down immediately after the single write-only `POST /submit`
  or `POST /cancel`. Neither the one-time token nor the submitted secret is ever
  printed to `stdout`, `stderr`, diagnostics, or audit history.
- **Fail-closed on headless sessions:** If no graphical display or browser launcher
  is available, the command fails with exit code `4` (`unavailable`). Empty
  submissions and user cancellations fail without modifying the vault or
  manifest.
- **Metadata-only result:** The JSON envelope returns only `group`, `name`,
  `reference` (`native://<group>/<name>`), `action` (`"added"` or `"rotated"`),
  and `allow`.

### 2. Using a secret without exposing it (`secret.run` and `sync`)

Once stored in Muster, a secret can be used in two ways without exposing its
plaintext to the model:

1. **Declarative config injection (`muster sync` / `muster agents apply`):**
   Reference `native://<group>/<name>` in `[providers.<id>]` or
   `[mcp_servers.<id>]` alongside `[secrets."native://<group>/<name>"] allow = ["<agent>"]`,
   then run `muster sync`.
2. **Scoped subprocess execution (`muster secret run`):**
   ```sh
   muster secret run --agent <agent> [--env VAR=native://<group>/<name>...] [--stdin native://<group>/<name>] --yes -- <command> [args...]
   ```
   - Enforces the same fail-closed policy and runtime lease checks as
     `secret.get --reveal`: if `[secrets."<ref>"]` exists, `allow` must be
     non-empty, `--agent` is required, the agent must be allowed, and
     `approval = "each"` requires an active human-approved lease.
   - Rejects dangerous environment variable names (`PATH`, `HOME`, `SHELL`,
     `IFS`, `ENV`, `BASH_ENV`, `PROMPT_COMMAND`, `LD_*`, `DYLD_*`, `MUSTER_*`)
     with exit code `5` (`security`).
   - Injects resolved secrets only into the child process's environment or
     `stdin` pipe, never into `argv` or `cli_line`.
   - Scrubs exact, line-split, JSON/TOML/shell-escaped, URL-percent-encoded, and
     Base64-encoded occurrences of every resolved secret from the child's
     captured `stdout` and `stderr` before emitting the output or JSON envelope
     (replacing matches with `<redacted:ref>` and emitting warning
     `secret_output_redacted`).

### 3. Security boundaries & residual risks

- **Same-UID local process boundary:** An autonomous agent that can execute
  arbitrary shell commands as the same OS user could bypass `muster secret run`
  (for example, by invoking a custom binary under `secret.run` that transforms
  the secret using an arbitrary cipher/hash or writes it to an external file or
  socket, or by reading native agent config files where `sync` materialised the
  key). Output scrubbing is a defense-in-depth guard against accidental echoes,
  debug logs, and standard encodings (`raw`, `JSON`, `TOML`, `URL`, `Base64`),
  not a cryptographic enclaved sandbox against a hostile process running under
  the same OS UID.
- **Mitigation for sensitive secrets:** Set `approval = "each"` (with a short
  `approval_ttl`) on `[secrets."native://..."]` so every agent-initiated
  `secret.run` or `secret.get --reveal` requires explicit human approval in a
  real terminal (`muster secret approve <id>`) or authenticated web panel session.
- **Self-declared `--agent`:** As with `secret.get`, `--agent` on the CLI is
  self-declared for policy selection and audit attribution, not cryptographically
  authenticated per process.

## Recovery key during init

Running `muster init --yes` from an agent environment writes the recovery key to a file with permissions 0600 instead of printing it to stdout. Muster detects the caller with the environment variables `CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, `CODEX_THREAD_ID`, `OPENCODE_SESSION_ID`, `ANTIGRAVITY_AGENT`, `PI_CODING_AGENT`, and `AI_AGENT`.

Pass `--recovery-key-file <path>` to choose the file path for any caller, interactive or non-interactive. Muster refuses to overwrite an existing file and exits with code 2. When no flag is given and an agent is detected in non-interactive mode, Muster writes to `<state_dir>/recovery.key`. When no agent is detected and no flag is given, `result.recovery_key` returns the key as before and no file is written.

Result fields when a file is written:

```json
{
  "recovery_key": null,
  "recovery_key_file": "/abs/path/to/recovery.key"
}
```

Diagnostics:

- `recovery_key_saved_to_file`: warning emitted by `init` when Muster writes `<state_dir>/recovery.key` for a detected agent. `path` holds the file path. `suggestion` tells the user to move the file offline and delete it.
- `recovery_key_on_disk`: warning emitted by `doctor` while `<state_dir>/recovery.key` exists. `path` holds the file path. `suggestion` repeats the offline move and delete instruction.

Agents must not read or print the recovery key file. Tell the user the path from `result.recovery_key_file` so they can move it to a password manager or printed copy and delete it from disk.
