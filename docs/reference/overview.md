# Muster overview

## 1. What Problem Muster Solves

Developers using AI coding agents (Claude Code, Codex, OpenCode, Antigravity CLI, Pi, Hermes Agent) across multiple machines (laptop, workstation, remote Linux box, or team) face three recurring problems:
1. **Configuration drift:** Instructions (`CLAUDE.md`, `AGENTS.md`), MCP server definitions, permissions, hooks, custom subagents, and Agent Skills live in incompatible per-agent paths and formats (Markdown, JSON, TOML, YAML).
2. **Insecure secret sharing:** API keys and tokens for MCP servers or AI providers often end up duplicated in plaintext dotfiles or passed into LLM conversation transcripts.
3. **Unverified skill & binary sprawl:** Skills installed ad-hoc have no integrity pinning or cross-machine sync.

Muster solves all three with one canonical Git repository (`$XDG_CONFIG_HOME/muster` by default), rendering native config files losslessly per adapter while encrypting secrets per machine with `age` and gating agent access deny-by-default.

## Team mode

Team mode starts when `[members]` in `muster.toml` is nonempty. Until then you are the implicit owner, an implicit admin member holding your machines, and the first `muster member add` materializes it into an explicit member. Point every machine at a shared Git repository (`muster sync --remote <url>`) and add your team. Members join by invitation, hold `admin` or `member` roles, and own their machines. Secrets live in groups with their own recipient lists, so each person decrypts only what they need. Machine enrollments and member invitations can require several admins: set `[team] required_approvals` (default 1) to the quorum you want. That setting is separate configuration, independent of when team mode starts. Approvals are recorded in the repository, and revoking a member lists which secrets to rotate. Only admins add, update or remove skills.

See the step-by-step guide in [Guía del Modo Equipo (Team Mode)](../guides/team-mode.md).

## Security

- **age vault.** Secrets are stored as age-encrypted files in your config repo, one ciphertext per secret group, with plaintext metadata sidecars that never hold values. Secret values are encrypted with age before they reach Git. Vault and repository data leaves a machine only when you sync to your own Git remote or use optional Muster Cloud commands (`muster cloud login`, `muster cloud link`, and `muster sync`), where configuration, public keys, machine metadata, and encrypted vault ciphertext can be stored while private keys stay local.
- **Per-machine keys.** Each machine has its own keypair; the private key never leaves it. Revoking a machine re-encrypts the groups it could read.
- **Recovery key.** Generated once at `muster init`, a recipient of every group, never stored on any machine.
- **Deny-by-default agent access.** A secret reaches an agent only if its `allow` list grants that agent; otherwise the reference is omitted from generated configs with a warning. The MCP server never reveals values unless a secret is explicitly allowed for the calling client.
- **Localhost-only UI.** `muster ui` listens on `127.0.0.1` on a random free port and requires a one-time login token from your terminal.
- **No telemetry.** Muster collects no usage data and sends no telemetry. Its only network traffic is what you trigger: syncing with your Git remote, explicit `muster cloud` commands and linked Cloud sync, asking a subscribed skill upstream for updates, opt-in `muster doctor --check-keys`, approved `muster sync` or manual `muster agents install` downloading pinned agent CLIs, `muster doctor --fix` (after you confirm) installing an enabled agent CLI with its official npm package, `muster self update` (run by you, or by a schedule you enabled on that machine with `--self-update`) downloading a Muster release, and `muster sync` (at most daily, off with `MUSTER_ADAPTER_DEFINITIONS_UPDATE=off`) or `muster agents definitions update` downloading signed adapter definitions.

For threat models and outbound network audits, see [Security verification](../security/verification.md) and [Network use and API key checks](../security/network.md).

## 6. Comparisons (Muster vs. Alternatives)

- **vs. chezmoi / GNU stow / dotbot:** Generic dotfile managers treat files as raw templates or symlinks. Muster understands native schemas for Claude Code, Codex, OpenCode, Antigravity CLI, Pi, and Hermes; performs key-level/block-level lossless merges; verifies vendored Agent Skills via `skills.lock` SHA-256 hashes; translates subagents across Markdown/TOML; and enforces per-agent secret `allow` policies.
- **vs. 1Password CLI / Bitwarden:** Cloud secret managers require third-party servers/accounts and lack native awareness of AI agent config files, MCP `allow` gating, `propose_change` workflows, or output-scrubbed `secret run`. Muster stores secrets in a local-first Git + `age` vault under your exclusive control (and also supports `muster import bws` / `chezmoi` / `cuartel`).
