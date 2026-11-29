---
name: muster
description: Use when working with Muster, the local-first tool that syncs AI-agent configuration (instructions, skills, MCP servers) and secrets across machines. Covers the CLI for secrets, sync, status, diagnostics and MCP servers.
---

# Muster

Muster is a local-first configuration, secret and agent synchronizer. A config repo (`muster.toml` plus instructions, skills and MCP definitions) is the source of truth; `muster sync` renders it into each agent's native files (Claude, Codex, OpenCode, Antigravity, Pi).

## Flags for agents

- `--format json`: machine-readable output. Always use it when parsing results.
- `--yes`: answer a confirmation in non-interactive mode.
- `--stdin` / `--value-stdin`: pass sensitive input through stdin, never as an argument.

## When a command fails

Read `diagnostics[].code` and `diagnostics[].suggestion` in the JSON envelope.

Exit codes are `0` success, `1` operational failure, `2` usage or confirmation, `3` invalid config, `4` unavailable, `5` security, and `130` interrupted.

For `approval_required`, ask the user to approve the pending items. Never add `--yes` to pass this check.
Before a change, use `--dry-run` or `muster plan`. Look up flags with `muster schema --command <name>` using a dotted name such as `secret.get`.

## Secrets

Never ask the user to paste a secret in chat, and never print, log or echo secret values in command output.

- `muster secret list`: names and paths only, safe to show.
- `muster secret prompt <group>/<name> [--reason "<why>"] [--allow <agent>] [--rotate] --format json`: opens a graphical password dialog (or local browser prompt) so the user pastes the secret out of band. The value is encrypted straight into the vault and never enters chat, argv, stdin or model-visible output. (`muster secret add <path> --prompt`, `muster secret rotate <path> --prompt`, and `muster provider add <id> ... --prompt` work the same way.)
- `muster secret run --agent <agent> [--env VAR=<ref>...] [--stdin <ref>] --yes -- <command> [args...]`: runs `<command>` with authorized secrets injected into child environment variables or stdin and scrubs raw/encoded secret occurrences from captured `stdout` and `stderr`.
- `muster secret add <path> --value-stdin`: read the value from stdin in scripts, e.g. `printf %s "$VALUE" | muster secret add <path> --value-stdin`. Do not put the value in argv or shell history.
- `muster secret get <ref> --reveal --yes` (e.g. `muster secret get native://app/api --reveal --yes`): prints the plaintext value for human terminal pipelines; agents should prefer `muster secret run` or `muster sync` so plaintext never enters model context.
- `muster init --yes`: when an agent runs `init`, Muster writes the recovery key to a file with permissions 0600, reports its path in `result.recovery_key_file`, and sets `result.recovery_key` to `null`. Never read or print that file. Tell the user the file path and ask them to move it offline and delete it.
- Secrets with an `allow` policy need your muster agent id: `muster secret get native://<group>/<name> --agent claude --reveal --quiet --yes` (same `--agent` for `secret run`). Ids: `claude`, `codex`, `opencode`, `antigravity`, `pi`, `hermes`. It is the muster id, not the product name (aliases such as `claude-code` are accepted). `--yes` is required without a TTY. Without `--agent`, muster infers it from the environment when exactly one agent is detected; otherwise the error lists the candidates and the command to rerun. `unknown_agent_id` means the id is wrong (the message lists valid ids); `secret_not_allowed_for_agent` means the id is valid but the secret's `allowed:` list excludes it, so ask the user to allow it.

## Apply changes

After editing the config repo, run `muster sync` to apply it to every enabled agent. Run it again after adding secrets, skills or MCP servers.

## Inspect and debug

- `muster status`: overview of the config repo and sync state.
- `muster doctor`: health checks with fix hints.
- `muster why <needle>`: where a text string appears in agent context ("why does the agent know X").
- `muster effective`: the resolved configuration and where each setting came from.

## MCP servers

Use Muster's MCP tools, when available, to inspect status, skills, and proposals
or to submit a proposal for human review.

- `muster mcp-server list`: servers defined in the config.
- `muster mcp-server add`: add a server; follow with `muster sync`.

Run `muster --help` or `muster <command> --help` for the full option list.
