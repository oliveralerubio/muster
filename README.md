# Muster

> Sync your machines, AI coding agents and secrets — local-first, team-ready.

Muster keeps the configuration of your AI coding agents identical across every
machine you own (and every member of your team): instructions, MCP servers,
models, permissions, hooks, Agent Skills, subagents and the secrets they need, all in one
Git repository you control. Each machine decrypts secrets with its own key; no
accounts, no third-party servers. Git is the only required dependency (`curl`
is needed only when you let Muster download an agent CLI for you).

## Supported agents

One canonical configuration is rendered into each agent's native files.
Capabilities are as implemented in v1; unsupported features are skipped with a
warning, never silently lost.

| Agent | Binary | Capabilities | Skills — user scope | Skills — project scope |
|---|---|---|---|---|
| Claude Code | `claude` | instructions, MCP (stdio + remote), models, permissions, hooks, skills, subagents | `~/.claude/skills/<skill>/` | `.claude/skills/<skill>/` |
| Codex | `codex` | instructions, MCP (stdio + remote), models, skills, subagents | `~/.agents/skills/<skill>/` | `.agents/skills/<skill>/` |
| OpenCode | `opencode` | instructions, MCP (stdio + remote), models, skills, subagents | `$XDG_CONFIG_HOME/opencode/skills/<skill>/` | `.opencode/skills/<skill>/` |
| Antigravity CLI | `agy` | instructions, MCP (stdio + remote), skills, subagents | `~/.gemini/antigravity-cli/skills/<skill>/` | `.agents/skills/<skill>/` |
| Pi | `pi` | instructions, MCP (stdio + remote), models, skills, subagents, packages | `~/.pi/agent/skills/<skill>/` | `.pi/skills/<skill>/` |
| Cursor | `cursor` | instructions, MCP (stdio + remote), skills, subagents | `~/.cursor/skills/<skill>/` | `.cursor/skills/<skill>/` |
| GitHub Copilot | `copilot` | instructions, MCP (stdio + remote), skills, subagents | `~/.copilot/skills/<skill>/` | `.github/skills/<skill>/` |

- Instructions are written once in `AGENTS.md`; each agent gets its native copy (Claude Code's `CLAUDE.md` imports it through a managed block).
- MCP servers, models, permissions and hooks are merged into the agent's own config files, rewriting only the keys Muster manages.
- Project scope comes from `<project>/.muster/muster.toml`. Codex and Antigravity share `.agents/skills` in a project; the file is written once.
- Skills removed from the source are deleted on the next apply; skills you add by hand are left alone (bring them under Muster with `muster skill import`).

Cursor uses `AGENTS.md` and `.cursor/mcp.json` at the project root. For user scope, Muster writes `~/.cursor/rules/muster.mdc` and `~/.cursor/mcp.json`. Copilot CLI uses `.github/copilot-instructions.md` and `.mcp.json` in projects, and `copilot-instructions.md` and `mcp-config.json` under `~/.copilot/` for user scope.

With both Claude Code and Copilot enabled for a project, disabling a managed MCP server for either agent removes it from their shared `.mcp.json`. Muster writes a secret to that file only when both agents have a grant.

## Effective configuration

Run `muster effective` to see the active layers, instructions, skills, MCP servers, and subagents, their origins, and their state on disk for each adapter. Use `--project DIR` to inspect a project, `--agent ID` to select an adapter, and `--format json` for machine-readable output. The web panel also has an **Effective** tab. Unmanaged entries found on disk are listed separately. Token counts are approximate.

States describe each adapter's files:

- `in_sync`: the managed configuration matches the expected content.
- `drifted`: the files differ from the expected content.
- `missing`: the expected files or configuration are absent.
- `skipped`: Muster does not apply that configuration for the adapter.
- `installed`: the item is present on disk.

## Agent Skills

Declare a skills folder in `muster.toml` (`[agents.skills] source = "skills"`), one subfolder per skill with a `SKILL.md` (YAML frontmatter with `name` and `description`) plus any extra files. Muster verifies each skill against `skills.lock`, then installs its reviewed files byte for byte into the skill folders listed in the table above. Missing or mismatching pins produce a warning and keep the previously installed copy; other configuration and verified skills still sync. Empty directories are ignored. A skill without `SKILL.md` or without `name`/`description` is skipped with a `skill_invalid` warning.

Skill files must be UTF-8; unreadable skills are skipped with a warning and their installed copies kept. Muster ignores dot-names, names ending in `~`, `.bak`, `.orig`, `.rej`, `.swp`, `.swo`, or `.tmp`, names containing `.bak-`, and the directories `node_modules` and `__pycache__`.

### Skill lifecycle (own and subscribed skills)

Write your own skills in the config repo, or subscribe to an external Git repository of skills. Subscribed skills are copied (vendored) into the skills folder under `skills/<name>/`, so every machine gets them through the normal sync, even offline.

```toml
[agents.skills]
source = "skills"

[[agents.skills.remote]]
name = "anthropic"                         # source id
url = "https://github.com/org/skills"      # any git URL
ref = "main"                               # optional branch or tag
path = "skills"                            # optional folder inside the repo
include = ["pdf"]                          # optional: only these skills
```

`skills.lock` (next to `muster.toml`, committed to Git) records for each skill its `origin` (`local` or the source id), upstream `commit`, `content_hash` (`sha256:` over its files), `version` (from `SKILL.md` frontmatter) and `updated_at`.

| Command | What it does |
|---|---|
| `muster skill list` | List every skill with origin, version, last update and status. Offline. |
| `muster skill add <name> [--description <text>]` | Scaffold an own skill at `skills/<name>/SKILL.md`. |
| `muster skill add <owner>/<repo>[@<skill>] [--list] [--ref <ref>] [--path <dir>] [--include <skill>]` | Subscribe to a GitHub repository of skills (or preview available skills with `--list`). Auto-discovers root subdirs, `skills/`, `.agents/skills/`, `.claude/skills/`, and single-skill root `SKILL.md` when `--path` is omitted, and defaults source IDs to `<owner>-<repo>`. |
| `muster skill add --url <git-url> [--list] [--ref <ref>] [--path <dir>] [--include <skill>]` | Subscribe to any Git repository URL (HTTPS, SSH, or `file://`) or preview it with `--list`. |
| `muster skill import <name> [--adapter <id>]` / `--all` | Bring skills installed directly in an agent's skills folder (not managed by Muster) under Muster. When `~/.agents/.skill-lock.json` (written by `npx skills`) says which repository a skill came from, it is subscribed to that repository so it keeps receiving updates (the result reports `replaced_local_copy` when your copy differed from upstream); otherwise it is copied in as an own skill. `--all` imports every importable one in a single commit. The original folder is left untouched; `skill list` shows these under `unmanaged`, with their `source`. |
| `muster skill auto-update on\|off` | Let `muster sync` (including a scheduled one) apply upstream updates of subscribed skills unattended. See below. |
| `muster skill pin <name>` | Record the reviewed files of an own skill in `skills.lock` after editing. |
| `muster skill check [name]` | Query upstream repositories for updates, deprecations and removals. |
| `muster skill update [name] [--all] [--force]` | Apply upstream changes, showing files added, changed or removed (`--force` overwrites local edits). |
| `muster skill rm <name> [--detach]` | Delete a skill, or with `--detach` keep a subscribed skill as your own. |

Editing an own skill through Muster (`skill file set`, or the panel) re-pins it in `skills.lock` in the same commit, so the edit spreads on the next sync. Edits made by hand outside Muster still need `muster skill pin <name>`. Subscribed skills use `skill update` and are never re-pinned.

**Auto-update.** With `[agents.skills] auto_update = true` (`muster skill auto-update on`), `muster sync` checks the subscribed sources after pulling and before pushing, updates the skills, pushes the commit and applies the new files in the same run, and lists them as `skills_updated`. It needs no `--yes`, so a scheduled sync (`muster schedule enable`) keeps skills current; `--yes` is not used because it would also approve new hooks and MCP servers. Locally modified skills are skipped with a warning, never overwritten; an unreachable source is a warning, not a failure; in a team only admins update skills. It is off by default; see [ADR 0004](docs/adr/0004-skill-auto-update.md).

Every command accepts `--format json`, `--dry-run` and `--yes`.

Statuses: `local`, `up_to_date`, `update_available`, `deprecated` (upstream `SKILL.md` has `deprecated: true` or `deprecated: "<reason>"`), `upstream_removed`, `unknown` (not checked yet, or the source could not be reached). Nothing is applied or deleted on its own: updates need `muster skill update`, and a skill removed upstream stays until you run `muster skill rm` (with or without `--detach`). A skill edited by hand shows `modified` and `update` refuses to overwrite it without `--force`. In a team, only admins add, update or remove skills; members can list and check.

The web admin panel (`muster ui`) includes a **Skills** tab showing installed skills, upstream status, and an attention indicator when updates are available, with buttons to check sources, update skills and toggle auto-update. A section "On disk, not managed by Muster" lists skills found in the agents' skills folders with their source (or "own"), and subscribes to the source or imports them as own skills, one at a time or all at once.

## Subagents

Declare a subagents folder in `muster.toml` (`[agents.subagents] source = "subagents"`), one Markdown file per subagent (`<name>.md`) with YAML frontmatter (`name` and `description` required, optional `tools` and `model`) and the body as the system prompt. The frontmatter is parsed as YAML (block scalars, quoted strings and list-form `tools` all work). `name` must match `[a-z0-9][a-z0-9._-]*` (no `/`, `\`, `..` or leading dot) and equal the file stem. Muster installs the file byte for byte where that is the agent's native format, and translates it where it differs:

| Agent | User scope | Project scope |
|---|---|---|
| Claude Code | `~/.claude/agents/<name>.md` | `.claude/agents/<name>.md` |
| Codex | `~/.codex/agents/<name>.toml` | `.codex/agents/<name>.toml` |
| OpenCode | `$XDG_CONFIG_HOME/opencode/agents/<name>.md` | `.opencode/agents/<name>.md` |
| Antigravity CLI | `~/.gemini/antigravity-cli/agents/<name>.md` | `.agents/agents/<name>.md` |
| Pi | `~/.pi/agent/agents/<name>.md` | `.pi/agents/<name>.md` |
| Cursor | `~/.cursor/agents/<name>.md` | `.cursor/agents/<name>.md` |
| GitHub Copilot | `~/.copilot/agents/<name>.agent.md` | `.github/agents/<name>.agent.md` |

Pi has no built-in subagents: its subagent extension (for example Pi's official example) discovers these files, so install it with `[agents.packages]` (below). Codex gets a TOML custom-agent file (`developer_instructions`); OpenCode gets a Markdown agent file with `mode: subagent` (the file name is the agent name); generated frontmatter is serialized as proper YAML/TOML, so descriptions with colons, quotes or line breaks stay valid. Fields a target cannot express (`tools`, and any other non-canonical frontmatter key, for Codex and OpenCode) are skipped with a `subagent_field_untranslated` warning. Subagents removed from the source are deleted on the next apply; files you add by hand are left alone. A file without valid frontmatter (missing fields or malformed YAML) is skipped with a `subagent_invalid` warning.

### Pi packages

Only Pi supports `[agents.packages]`. List package sources per adapter id:

```toml
[agents.packages]
pi = ["npm:some-extension@1.0.0", "git:github.com/acme/ext@v1", "./pi/my-ext"]
```

Muster writes them to the `packages` array of Pi's `settings.json` (`~/.pi/agent/settings.json`, or `.pi/settings.json` in a project). Entries starting with `./` or `../` are resolved against the config repository and written as absolute paths; everything else is written as-is. Empty entries are rejected. While `[agents.packages].pi` is declared, Muster owns the whole `packages` list, so packages added with `pi install` are replaced on the next apply; remove the declaration and the key is removed. Declaring packages for an agent that does not support them gives an `unsupported_feature` warning.

## Platforms

Linux, WSL2 and macOS. Native Windows is not supported.

## Install

**Option 1 — install script (recommended):**

```sh
curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | bash
```

The script is tested in CI. It detects
your OS and architecture (Linux and macOS, x86_64 and aarch64), downloads the
release tarball, verifies the tarball's SHA-256 checksum against `SHA256SUMS`,
and installs the binary to `~/.local/bin`, telling you how to extend your `PATH`
if the directory is not on it.

Override defaults with optional environment variables:
- `MUSTER_VERSION`: release tag to install, e.g. `v0.1.0` or `0.1.0` (default: latest published release).
- `MUSTER_INSTALL_DIR`: directory where the executable will be placed (default: `~/.local/bin`).
- `MUSTER_REPO`: GitHub repository to download from (default: `oliveralerubio/muster`).

**Option 2 — from source with Cargo:**

```sh
git clone https://github.com/oliveralerubio/muster
cd muster
cargo install --path .
```

Requires a Rust toolchain and Git. You get a single executable — no interpreter
or runtime to install — dynamically linked against your system libraries (glibc
on GNU/Linux), like any standard Rust build.

### Pinned agent CLIs

After enrollment is approved, `muster sync --yes` installs agent CLIs pinned in
`muster.lock` into `~/.local/bin`, alongside configuration, secrets and verified
skills. Make sure that directory is on `PATH`. Preview with `muster plan` or
`muster sync --dry-run`; neither downloads artifacts. Pins are written by a
person, not resolved automatically from release feeds:

```toml
[agents.claude]
version = "1.2.3"

[agents.claude.artifacts.linux-x86_64]
url = "https://example.com/claude-1.2.3-linux-x86_64"
sha256 = "<64 hexadecimal characters from the trusted release>"
```

Artifact keys follow the machine platform reported by Muster (for example,
`linux-x86_64` or `macos-aarch64`). Legacy pins with `url` and `sha256` directly
under `[agents.claude]` still work. No artifact for this platform means a warning,
not an attempted install. You can also use `muster agents install [--agent claude]`
without applying configuration.

Interactive sync asks before installing a new pinned version and shows the old
and new versions, URL and checksum. Without a terminal and without `--yes`, sync
never changes agent binaries, even previously approved ones: it applies the rest and
records approval needed. New hooks or MCP servers still refuse unattended sync
as before. A failed download or checksum keeps the previous binary, lets the
rest of sync continue and returns a partial-failure exit code (1). Check
`muster status` for versions, skipped skills and pending approvals. Rollback
restores managed files only; it never downgrades agent binaries.

## Quick start

```sh
muster init --only-detected --import  # config repo, identity, recovery key, vault; imports what your agents already use
muster agents apply                   # write the canonical config into each enabled agent's files
muster ui                             # web admin on 127.0.0.1 with a one-time login token
```

1. **`muster init`** creates your config repository (`$XDG_CONFIG_HOME/muster` by default), generates this machine's identity and an empty age vault, and shows your recovery key once — store it somewhere safe. `--only-detected` enables only the agents installed on this machine. `--import` runs `muster import agents` right away (an interactive `init` asks instead).
2. **`muster agents apply`** renders your configuration into the native files of every agent in `[agents].enabled` — by default every stable adapter (the five in the table above), whether or not its binary is installed on this machine. List the agents you want in `muster.toml` to restrict the set; preview first with `muster plan` if you want the exact diff.
3. **`muster ui`** opens the web admin interface in your browser: machines, secrets, agents, skills and history in one panel.

Everything the UI does has a CLI equivalent, and every ordinary command answers `--format json` with a stable envelope for scripts and AI agents. Two commands are their own protocol: `muster mcp` speaks JSON-RPC over stdio, and `muster ui` prints one startup JSON object (`url`, `port`, `token`) before serving.

To keep an agent's user-scope instructions personal, set `skip_instructions = ["hermes"]` under `[agents]`. For only one machine, set it under `[profiles.personal.agents]` and assign that profile to the machine. This leaves Hermes `~/.hermes/SOUL.md` untouched except for removing any previously managed block; MCP, models, and skills still sync. Project-scope instructions are unaffected. Higher-precedence lists replace lower ones; use `skip_instructions = []` to clear the setting.

## Importing what your agents already use

`muster import agents` reads the user-scope files of Claude Code, Codex, OpenCode, Antigravity CLI and Pi (or only those named with `--agent`) and adds what it finds to the config repo, then commits:

- Instructions become `AGENTS.md`, from the first agent that has any (Claude, Codex, OpenCode, Antigravity, Pi). An agent whose text differs gets it in `AGENTS.<agent>.md`. Muster's own managed block markers and Claude's `@AGENTS.md` line are removed first. The native files keep their words, now inside Muster's managed block, so `muster agents apply` does not add a second copy.
- MCP servers become `[mcp.<name>]`. `${VAR}` and `$VAR` become `env://VAR`, allowed for the agent the server came from. A literal value under a secret-looking key, or one that looks like an API token, is dropped with a `literal_secret_dropped` warning; store it with `muster secret add`. A server that passes a literal secret in its arguments or URL, or builds a credential around a variable (`Bearer $TOKEN`), is skipped whole and stays in the agent's own file.
- Models, Claude permissions and hooks, and Pi packages go to `[agents]`. Provider endpoints become `[providers]` with placeholder `env://MUSTER_IMPORTED_<ID>_KEY` keys. Login stores are never read.
- Subagents become `subagents/<name>.md` (Codex TOML and OpenCode agents are translated). Unmanaged skills are imported like `muster skill import --all`; pass `--no-skills` to leave them.
- Instructions, subagents and skills that contain what looks like a credential are not imported; the warning names the file. Pi packages stay with Pi when the list holds a local path or a filtered entry.

Nothing already in the config repo is overwritten: a difference is an `import_conflict` warning and the current value stays. `--dry-run` reports the whole import without writing.

## Instruction overlays

Place `AGENTS.<agent-id>.md` next to the canonical `AGENTS.md` to add instructions for one agent. For example, `AGENTS.claude.md` adds instructions for Claude. Muster warns about unknown agent IDs and skips user overlays for agents listed in `skip_instructions`.

For a project, place the files in the project instruction source directory, normally `.muster/`. Claude's overlay goes into `CLAUDE.md`. If multiple enabled agents share root `AGENTS.md`, Muster leaves overlays that would go into that shared file out and warns.

## Why

Run `muster why <text>` to find matching lines in instruction sources and native files, installed skills, and subagents. The search ignores case. Add `--regex` for a regular expression, `--agent <id>` to select an agent, or `--project <dir>` to search project scope. Use `--format json` for paths, line numbers, layers, agents, and managed status.

## AI providers

Declare endpoints once and sync their settings to your machines:

```toml
[providers.work]
kind = "openai-compatible"
base_url = "https://gateway.example/v1"
default_model = "team-model"
key = "native://app/gateway"

[agents.providers]
codex = "work"
opencode = "work"

[secrets."native://app/gateway"]
allow = ["codex", "opencode"]
```

Use `muster provider add`, `provider list`, `provider rm`, and
`provider use work --agent codex` (or add `--clear` to unset the selection).
`provider add --key native://app/gateway --value-stdin --allow codex ...`
stores a piped key in the vault; avoid `--value`, which exposes it in shell
history and process arguments. The panel's **AI providers** view lists key
references, receiving agents and endpoint settings, with add/remove actions.
Profile overrides merge individual provider fields; `muster plan --explain`
shows their sources. Explicit `[agents.models]` choices win over provider defaults.

Claude Code, Codex and OpenCode receive native settings; unsupported adapters
warn only when selected for a provider. Codex accepts OpenAI-compatible kinds;
Anthropic and Google endpoints are skipped with a warning. The assumed Codex
wire format is `chat` for `openai`, `openai-compatible` and `ollama`; verify
compatibility with your installed Codex release. The installed CLI help does
not document this mapping. Keys are protected in the repository, but resolved
keys can live in the agent's configuration on each machine, like MCP secrets.
Codex and OpenCode `env://` keys keep environment references in settings;
export the variable in the agent's environment.

For a stdio MCP server, set `runtime_secrets = true` under `[mcp.<name>]`
or pass `--runtime-secrets` to `muster mcp-server add`. Keep secret references
in `env` and grant the agent access in `[secrets."<reference>"].allow`.
Add `agent@project` to grant access in a named project. Run `muster sync` to
write the launcher into the agent's configuration. The launcher resolves
the references when the server starts and passes values in its environment.
Earlier rollback generations can still contain values written before the switch.
When replacing a server, pass `--no-runtime-secrets` to return to eager
resolution.

Use `muster secret exec --agent claude --env TOKEN=native://app/token -- <command>`
to start a command with the same checks and direct stdin, stdout, and stderr.
The child is responsible for what it writes to its streams and files.

Claude providers can use `api_key_helper = true` to resolve keys at runtime.
Set `approval = "each"` and `approval_ttl = "15m"` on the secret to require a
human lease for the helper or a runtime MCP binding. Review `muster secret requests`, approve
from a terminal or the panel, and revoke with `muster secret revoke <id>`.
`--yes` alone cannot approve without a terminal. Delivered keys may remain
cached after revocation. See [runtime secret approvals](docs/agents/muster-for-agents.md#runtime-secret-approvals)
for the commands and trust limits.

**Subscription logins are one command per agent per machine**, not synced
credentials: run `muster provider login claude` or `muster provider login codex`
on each machine. Muster delegates to the native login; it never copies OAuth
refresh tokens, `auth.json`, `.credentials.json` or Keychain entries. See the
[agent guide](docs/agents/muster-for-agents.md#ai-providers) for commands and
surface restrictions. `muster doctor --offline` checks local keys and required
logins; network key checks require explicit `--check-keys`.

## Team mode

Team mode starts when `[members]` in `muster.toml` is nonempty. Until then you
are the implicit owner — an implicit admin member holding your machines — and
the first `muster member add` materializes it into an explicit member. Point
every machine at a shared Git repository (`muster sync --remote <url>`) and add
your team. Members join by invitation, hold
`admin` or `member` roles, and own their machines. Secrets live in groups with
their own recipient lists, so each person decrypts only what they need.
Machine enrollments and member invitations can require several admins: set
`[team] required_approvals` (default 1) to the quorum you want — it is separate
configuration, independent of when team mode starts. Approvals are recorded in
the repository, and revoking a member lists exactly which secrets to rotate.
Only admins add, update or remove skills.

## Security

- **age vault.** Secrets are stored as age-encrypted files in your config repo, one ciphertext per secret group, with plaintext metadata sidecars that never hold values. Secret values are encrypted with age before they reach Git: the only data that leaves a machine is what you sync to your own Git remote.
- **Per-machine keys.** Each machine has its own keypair; the private key never leaves it. Revoking a machine re-encrypts the groups it could read.
- **Recovery key.** Generated once at `muster init`, a recipient of every group, never stored on any machine.
- **Deny-by-default agent access.** A secret reaches an agent only if its `allow` list grants that agent; otherwise the reference is omitted from generated configs with a warning. The MCP server never reveals values unless a secret is explicitly allowed for the calling client.
- **Localhost-only UI.** `muster ui` listens on `127.0.0.1` on a random free port and requires a one-time login token from your terminal.
- **No telemetry.** Muster collects no usage data and sends no telemetry. Its only network traffic is what you trigger: syncing with your Git remote, asking a subscribed skill upstream for updates, and approved `muster sync` or manual `muster agents install` downloading pinned agent CLIs.

## Why Muster? (FAQ & Comparisons)

### How do I sync Claude Code, Codex, and OpenCode skills, subagents, and MCP servers across machines?

Install Muster (`curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | bash`), run `muster init`, point at a Git remote (`muster sync --remote <url>`), join more machines with the `muster join` command that `muster trust show` prints, and add your skills, subagents, instructions (`AGENTS.md`), and MCP servers once. Each enrolled machine runs `muster sync` to decrypt its permitted secrets with its own `age` key and render native files for Claude Code, Codex, OpenCode, Antigravity CLI, Pi, Cursor, and GitHub Copilot.

### How is Muster different from dotfile managers (`chezmoi`, `stow`) and secret managers (`1Password CLI`, `Bitwarden`)?

| Capability | Muster | Traditional Dotfiles (`chezmoi`, `stow`) | Secret Managers (`1Password CLI`, `Bitwarden`) |
|---|---|---|---|
| **Native AI agent translation** | Renders one canonical config into `CLAUDE.md`, `.codex/config.toml`, OpenCode JSON, Pi packages, and Hermes YAML | Treats files as opaque text or symlinks; requires manual per-agent templates | Not applicable |
| **Lossless merging** | Rewrites only managed blocks/keys and leaves hand-edited local settings untouched | Overwrites or conflicts on partial file edits | Not applicable |
| **Agent Skills & Subagents** | Vendors & pins skills in `skills.lock` (SHA-256) and translates subagents across agents | Manual file copies without lockfile verification or format translation | Not applicable |
| **Secrets without third-party servers** | Local-first Git + `age` vault; per-machine keys, recovery key, and signed fleet quorum | External encryption wrappers without per-agent access policies | Requires cloud accounts, paid tiers, or external vault servers |
| **Granular agent secret access** | Deny-by-default `[secrets] allow` per agent/project, runtime leases (`approval = "each"`), GUI capture (`secret prompt`), and output-scrubbed `secret run` | All-or-nothing file decryption | Coarse CLI token access; no native MCP `allow` gating |

## Documentation

- [`docs/SPEC.md`](docs/SPEC.md) — the full product specification.
- [`GLOSSARY.md`](GLOSSARY.md) — the project's vocabulary.
- [`docs/adr/`](docs/adr) — architecture decision records.
- [`docs/agents/muster-for-agents.md`](docs/agents/muster-for-agents.md) — operating Muster from the CLI or MCP.
- [`llms.txt`](llms.txt) and [`llms-full.txt`](llms-full.txt) — machine-readable documentation index and full context for AI tools.

## Status

Pre-release (0.1.x): the intended v1 behavior is specified in [`docs/SPEC.md`](docs/SPEC.md).

## License

[Apache-2.0](LICENSE)

Agent installs keep an installed CLI newer than its `muster.lock` pin and warn
`agent_newer_than_pin`; bump the pin to match. Status reports `kept_newer` and a
note, and treats that agent as converged when its platform artifact is available.

## Toggles

Use toggles to choose which skills, MCP servers, and subagents Muster installs.
An item has the form `kind:name` or `kind:name@adapter`.

```toml
[agents.toggles]
disable = ["skill:pdf", "mcp:figma@codex"]
enable = ["skill:pdf@claude"]
```

Muster evaluates the team, group, member, machine, and project layers in that
order. Within a layer, adapter-specific entries take precedence over entries
without an adapter. `enable` wins over `disable` at the same specificity.

Run `muster disable skill:pdf` or `muster enable skill:pdf@claude` to edit the
team manifest. Use `--profile NAME` for a profile or `--project DIR` for a
project. Run `muster plan --format json` to see disabled items and their layers.
A toggle does not change `skills.lock`. Sync removes disabled managed copies;
re-enabling a skill still requires a valid lock entry.

## Usage

`muster usage [--since 14d] [--agent ID] [--project DIR] [--max-file-bytes N]`
scans local session transcripts on this machine without network access and
reports per-item `uses`, `sessions`, `last_used`, per-agent breakdown,
`sessions_scanned`, `sources` (with `malformed_lines` and `skipped` files by
reason), and `unused` managed skills, MCP servers, and subagents with a
`muster disable <kind>:<name>` suggestion. Claude Code transcripts are supported
for skills, MCP servers, and subagents; Codex transcripts are partially
supported (skills and MCP servers); OpenCode and Antigravity are reported as
`unsupported`. Prompt, response, and tool argument text is never output or
stored. Suggestions are advisory because transcript coverage can be incomplete.
