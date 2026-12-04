# Muster

> Sync your machines, AI coding agents and secrets — local-first, team-ready.

Muster keeps the configuration of your AI coding agents identical across every
machine you own (and every member of your team): instructions, MCP servers,
models, permissions, hooks, Agent Skills, subagents and the secrets they need, all in one
Git repository you control. Each machine decrypts secrets with its own key; no
accounts, no third-party servers. Git is the only required dependency (`curl`
is needed only when you let Muster download an agent CLI for you).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | sh
```

The installer verifies the release tarball against `SHA256SUMS`, places `muster` in `~/.local/bin` (and on your `PATH`), installs `git` if it is missing, and on a new machine runs `muster start`: your fleet is created from what your agents already use, and you get one line to paste on your next machine. Nothing asks a question. See [add your next machine with one line](docs/guides/add-a-machine.md). See [installation and pinned agent CLIs](docs/reference/installation.md) for `MUSTER_VERSION`, `MUSTER_INSTALL_DIR`, and `MUSTER_REPO` overrides, building from source with Cargo, and pinning agent CLIs in `muster.lock`.

`muster self update` installs the latest release after checking its SHA-256 against the release's `SHA256SUMS`, and works while `muster` is running. `--check` only reports, and `--version <tag>` installs an exact (also older) release. `muster schedule enable --self-update` updates this machine before each scheduled sync. Muster never checks for updates on its own. See [Updating Muster](docs/guides/updating.md).

## Platforms

Linux, WSL2 and macOS, on x86_64 and aarch64. Native Windows is not supported.
The Linux release binary is statically linked against musl, so it has no glibc
requirement: it runs on any distribution, including Alpine and Debian 11.

## Quick start

On the first machine:

```sh
curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | sh
```

On the next machine, paste the line it printed:

```sh
curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | MUSTER_INVITE=mj1... sh
```

That is all two machines need: the first one serves the fleet to the machines it invites over an encrypted channel pinned in the invite, and approves them itself. `muster hub invite` prints a new line any time.

To set things up step by step instead:

```sh
muster init --only-detected --import  # config repo, identity, recovery key, vault; imports what your agents already use
muster agents apply                   # write the canonical config into each enabled agent's files
muster ui                             # web admin on 127.0.0.1 with a one-time login token
```

1. **`muster init`** creates your config repository (`$XDG_CONFIG_HOME/muster` by default), generates this machine's identity and an empty age vault, and shows your recovery key once — store it somewhere safe. `--only-detected` enables only the agents installed on this machine. `--import` runs [`muster import agents`](docs/reference/import.md) right away (an interactive `init` asks instead).
2. **`muster agents apply`** renders your configuration into the native files of every agent in `[agents].enabled` — by default every stable adapter in the table below, whether or not its binary is installed on this machine. List the agents you want in `muster.toml` to restrict the set; preview first with `muster plan` if you want the exact diff.
3. **`muster ui`** opens the web admin interface in your browser: machines, secrets, agents, skills and history in one panel.

### Invite someone

```sh
muster invite beto --group equipo   # prints a link and a QR code, then waits
```

Beto opens the link on their new computer and pastes the one command it shows. That command installs Muster (and git if missing), joins the fleet with the signer pinned by the link, and waits a few seconds while your machine approves it automatically. Beto ends with every agent configured and the `equipo` secrets, without reading anything else. The link works once and expires (24 h by default); the new machine generates its own keys, and its private key never leaves it. See [invitations](docs/guides/team-mode.md#invitar-con-un-enlace-o-un-qr).

Everything the UI does has a CLI equivalent, and every ordinary command answers `--format json` with a stable envelope for scripts and AI agents. Two commands are their own protocol: `muster mcp` speaks JSON-RPC over stdio, and `muster ui` prints one startup JSON object (`url`, `port`, `token`) before serving.

## Supported agents

One canonical configuration is rendered into each agent's native files.
Capabilities are as implemented in v1; unsupported features are skipped with a
warning, never silently lost.

| Agent | ID | Binary | Capabilities | Skills (user scope) | Skills (project scope) |
|---|---|---|---|---|---|
| Claude Code | `claude` | `claude` | instructions, MCP (stdio + remote), models, permissions, hooks, skills, subagents | `~/.claude/skills/<skill>/` | `.claude/skills/<skill>/` |
| Codex | `codex` | `codex` | instructions, MCP (stdio + remote), models, hooks, skills, subagents | `~/.agents/skills/<skill>/` | `.agents/skills/<skill>/` |
| OpenCode | `opencode` | `opencode` | instructions, MCP (stdio + remote), models, skills, subagents | `$XDG_CONFIG_HOME/opencode/skills/<skill>/` | `.opencode/skills/<skill>/` |
| Antigravity CLI | `antigravity` | `agy` | instructions, MCP (stdio + remote), skills, subagents | `~/.gemini/antigravity-cli/skills/<skill>/` | `.agents/skills/<skill>/` |
| Pi | `pi` | `pi` | instructions, MCP (stdio + remote), models, skills, subagents, packages | `~/.pi/agent/skills/<skill>/` | `.pi/skills/<skill>/` |
| Cursor | `cursor` | `cursor` | instructions, MCP (stdio + remote), skills, subagents | `~/.cursor/skills/<skill>/` | `.cursor/skills/<skill>/` |
| GitHub Copilot | `copilot` | `copilot` | instructions, MCP (stdio + remote), skills, subagents | `~/.copilot/skills/<skill>/` | `.github/skills/<skill>/` |

- Instructions are written once in `AGENTS.md`; each agent gets its native copy (Claude Code's `CLAUDE.md` imports it through a managed block).
- MCP servers, models, permissions and hooks are merged into the agent's own config files, rewriting only the keys Muster manages.
- Codex runs a hook only after its definition is trusted. After applying hooks you approved, Muster asks `codex app-server` for their hash and records the trust, as `/hooks` does. If that fails, sync warns with `codex_hooks_untrusted`.
- Project scope comes from `<project>/.muster/muster.toml`. Codex and Antigravity share `.agents/skills` in a project; the file is written once.
- Skills removed from the source are deleted on the next apply; skills you add by hand are left alone (bring them under Muster with `muster skill import`).

Cursor uses `AGENTS.md` and `.cursor/mcp.json` at the project root. For user scope, Muster writes `~/.cursor/rules/muster.mdc` and `~/.cursor/mcp.json`. Copilot CLI uses `.github/copilot-instructions.md` and `.mcp.json` in projects, and `copilot-instructions.md` and `mcp-config.json` under `~/.copilot/` for user scope.

With both Claude Code and Copilot enabled for a project, disabling a managed MCP server for either agent removes it from their shared `.mcp.json`. Muster writes a secret to that file only when both agents have a grant.

## What you get

- [Importing what your agents already use](docs/reference/import.md). `muster import agents` brings existing instructions, MCP servers, models, subagents and skills into the config repo without overwriting anything.
- [Agent Skills](docs/reference/skills.md). Vendor own or subscribed skills, pin them in `skills.lock`, import unmanaged skills, and enable opt-in auto-update.
- [Subagents and Pi packages](docs/reference/subagents.md). Write canonical subagents once, translate them per adapter, and declare Pi extension packages.
- [AI providers](docs/reference/providers.md). Sync named model endpoints, use Claude's `api_key_helper` with runtime leases, and run local subscription logins.
- [Secrets and security](docs/reference/overview.md#security). Store secrets in a local `age` vault with per-machine keys, an offline recovery key, deny-by-default agent `allow` policies, and no telemetry. See [network use and API key checks](docs/security/network.md).
- [Team mode](docs/guides/team-mode.md). Share one Git repository with `admin` and `member` roles, secret groups, and multi-admin approval quorums. See the [English summary](docs/reference/overview.md#team-mode).
- [Toggles](docs/reference/toggles.md). Enable or disable skills, MCP servers, and subagents per layer or adapter without modifying `skills.lock`.
- [Usage](docs/reference/usage.md). Scan local session transcripts offline to inspect counts and find unused items. See [session usage privacy](docs/security/session-usage.md).
- [Effective configuration](docs/reference/effective.md). Inspect active layers, instruction overlays (`AGENTS.<agent-id>.md`), `skip_instructions`, and `muster why`.
- [Muster Cloud](docs/guides/cloud.md). Muster Cloud is an optional hosted transport; the free CLI, team mode and your own Git remote continue to work without a Cloud account. CLI commands live under `muster cloud`.

## Why Muster? (FAQ & Comparisons)

### How do I sync Claude Code, Codex, and OpenCode skills, subagents, and MCP servers across machines?

Run `curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | sh` on the first machine and paste the line it prints on the second; that is the whole setup (see [add your next machine with one line](docs/guides/add-a-machine.md)). To sync through your own Git remote instead, run `muster init`, point at a Git remote (`muster sync --remote <url>`), join more machines with the `muster join` command that `muster trust show` prints, and add your skills, subagents, instructions (`AGENTS.md`), and MCP servers once. Each enrolled machine runs `muster sync` to decrypt its permitted secrets with its own `age` key and render native files for Claude Code, Codex, OpenCode, Antigravity CLI, Pi, Cursor, and GitHub Copilot.

### How is Muster different from dotfile managers (`chezmoi`, `stow`) and secret managers (`1Password CLI`, `Bitwarden`)?

| Capability | Muster | Traditional Dotfiles (`chezmoi`, `stow`) | Secret Managers (`1Password CLI`, `Bitwarden`) |
|---|---|---|---|
| **Native AI agent translation** | Renders one canonical config into `CLAUDE.md`, `.codex/config.toml`, OpenCode JSON, Pi packages, and Hermes YAML | Treats files as opaque text or symlinks; requires manual per-agent templates | Not applicable |
| **Lossless merging** | Rewrites only managed blocks/keys and leaves hand-edited local settings untouched | Overwrites or conflicts on partial file edits | Not applicable |
| **Agent Skills & Subagents** | Vendors & pins skills in `skills.lock` (SHA-256) and translates subagents across agents | Manual file copies without lockfile verification or format translation | Not applicable |
| **Secrets without third-party servers** | Local-first Git + `age` vault; per-machine keys, recovery key, and signed fleet quorum | External encryption wrappers without per-agent access policies | Requires cloud accounts, paid tiers, or external vault servers |
| **Granular agent secret access** | Deny-by-default `[secrets] allow` per agent/project, runtime leases (`approval = "each"`), GUI capture (`secret prompt`), and output-scrubbed `secret run` | All-or-nothing file decryption | Coarse CLI token access; no native MCP `allow` gating |

## Documentation

- [`docs/README.md`](docs/README.md). Full documentation index.
- [`docs/reference/cli.md`](docs/reference/cli.md). Generated CLI reference for every registered command.
- [`docs/SPEC.md`](docs/SPEC.md). Full product specification.
- [`GLOSSARY.md`](GLOSSARY.md). Project vocabulary.
- [`docs/adr/`](docs/adr). Architecture decision records.
- [`docs/agents/muster-for-agents.md`](docs/agents/muster-for-agents.md). Operating Muster from the CLI or MCP.
- [`llms.txt`](llms.txt) and [`llms-full.txt`](llms-full.txt). Machine-readable documentation index and full context for AI tools.

## Status

Pre-release (0.1.x): the intended v1 behavior is specified in [`docs/SPEC.md`](docs/SPEC.md).

## License

[Apache-2.0](LICENSE)
