# Muster documentation

Index of documentation, references, guides, security notes, and architectural decision records.

## Guides

- [Updating Muster](guides/updating.md). `muster self update`, the opt-in scheduled update, what is verified and how to go back to an older version.
- [Add your next machine with one line](guides/add-a-machine.md). `muster start`, `muster hub invite` and `muster join mj1...`: the hub, its pinned encrypted channel, one-use invites and limits.
- [Connect a machine to Muster Cloud](guides/cloud.md). Account login, linking, verified sync, export, and local cleanup on the CLI side.
- [Releasing Muster](guides/releasing.md). How a merge to `main` becomes a tested release, and the prerelease gate before the installer serves it.
- [Connect accounts with OAuth](guides/oauth-connections.md). Register an OAuth app per provider, connect accounts in the browser, and let agents use them without seeing tokens.
- [Connect remote agents to a self-hosted Muster](guides/remote-agents.md). `muster mcp --http`, remote agent tokens, usage rules and `secret_fetch`, with setup for Claude web, Hermes and OpenClaw.
- [Guía del Modo Equipo (Team Mode)](guides/team-mode.md). Guía paso a paso para configurar repositorios compartidos, flujos de invitación, enrolamiento de máquinas, quórum de administradores, revocación y rotación de secretos.

## Reference

- [CLI reference](reference/cli.md). Generated list of every registered command, its parameters, and whether it changes state.
- [Muster overview](reference/overview.md). Problems Muster solves, team mode summary, security summary, and alternative comparisons.
- [Doctor: errors and automatic repairs](reference/doctor-faults.md). What every diagnostic says (what, why, fix), what `muster doctor --fix` repairs, and the measured fault catalog.
- [Installation and pinned agent CLIs](reference/installation.md). Installer environment variables, Cargo source builds, and `muster.lock` binary pins.
- [Importing what your agents already use](reference/import.md). `muster import agents`: instructions, MCP servers, models, subagents and skills already on this machine.
- [Agent Skills](reference/skills.md). Own and subscribed skills, `skills.lock`, imports, and opt-in auto-update.
- [Subagents and Pi packages](reference/subagents.md). Canonical subagent translation and `[agents.packages]` for Pi.
- [AI providers](reference/providers.md). Endpoint declarations, `api_key_helper`, runtime secret approvals, and local subscription logins.
- [Effective configuration, instruction overlays, and why](reference/effective.md). Effective disk states, `skip_instructions`, `AGENTS.<agent-id>.md`, and `muster why`.
- [Toggles](reference/toggles.md). Per-layer and per-adapter enable and disable rules.
- [Usage](reference/usage.md). Offline local transcript usage reporting and pruning suggestions.

## Security

- [Security verification](security/verification.md). Property tests, fuzzing, Kani proofs, and the TLA+ team-revocation model.
- [Server isolation](security/server-isolation.md). Restrict a server, monitor access changes and respond to a lost machine.
- [Network use and API key checks](security/network.md). Outbound network inventory, zero-telemetry guarantees, and opt-in `doctor --check-keys`.
- [Session usage privacy](security/session-usage.md). Local transcript fields read and omitted by `muster usage`.

## Research

- [OAuth connections](research/oauth-connections.md). How Nango refreshes tokens and how Composio models connected account states.
- [Local session transcript investigation](research/session-transcripts.md). Observed local transcript schemas for Claude Code, Codex, OpenCode, and Antigravity.
- [Agent credential brokers](research/agent-credential-brokers.md). How Infisical Agent Vault, Composio and Arcade attach credentials for agents, and what Muster took.

## Specifications and concepts

- [Muster specification](SPEC.md). Product and design specification.
- [Glossary](../GLOSSARY.md). Domain vocabulary.

## Agent documentation

- [Muster for agents](agents/muster-for-agents.md). Operating Muster from CLI, automation scripts, or MCP tools.
- [Issue tracker guidelines](agents/issue-tracker.md). Conventions for filing and managing issues.
- [Triage labels](agents/triage-labels.md). Issue labeling scheme.
- [Domain terminology guide](agents/domain.md). Domain model guidelines for coding agents.

## Architecture decision records

- [ADR 0001: Single command registry](adr/0001-single-command-registry.md)
- [ADR 0002: Skills vendoring and lockfile](adr/0002-skills-vendoring-and-lockfile.md)
- [ADR 0003: Toggle evaluation by layer](adr/0003-toggles.md)
- [ADR 0004: Skill auto-update](adr/0004-skill-auto-update.md)
- [ADR 0005: Signed fleet state](adr/0005-signed-fleet-state.md)
- [ADR 0006: Self-update](adr/0006-self-update.md)
- [ADR 0007: Remote MCP server and `secret_fetch`](adr/0007-remote-mcp-and-secret-fetch.md)
- [ADR 0008: OAuth connections and their token store](adr/0008-oauth-connections.md)
- [ADR 0009: Signed adapter definitions, updated apart from the binary](adr/0009-signed-adapter-definitions.md)
- [ADR 0010: Signed changes are all or nothing, and no machine is left without a key](adr/0010-signed-changes-are-all-or-nothing.md)
