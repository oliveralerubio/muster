# Effective configuration, instruction overlays, and why

## Effective configuration

Run `muster effective` to see the active layers, instructions, skills, MCP servers, and subagents, their origins, and their state on disk for each adapter. Use `--project DIR` to inspect a project, `--agent ID` to select an adapter, and `--format json` for machine-readable output. The web panel also has an **Effective** tab. Unmanaged entries found on disk are listed separately. Token counts are approximate.

States describe each adapter's files:

- `in_sync`: the managed configuration matches the expected content.
- `drifted`: the files differ from the expected content.
- `missing`: the expected files or configuration are absent.
- `skipped`: Muster does not apply that configuration for the adapter.
- `installed`: the item is present on disk.

## Skipping user-scope instructions

To keep an agent's user-scope instructions personal, set `skip_instructions = ["hermes"]` under `[agents]`. For only one machine, set it under `[profiles.personal.agents]` and assign that profile to the machine. This leaves Hermes `~/.hermes/SOUL.md` untouched except for removing any previously managed block; MCP, models, and skills still sync. Project-scope instructions are unaffected. Higher-precedence lists replace lower ones; use `skip_instructions = []` to clear the setting.

## Instruction overlays

Place `AGENTS.<agent-id>.md` next to the canonical `AGENTS.md` to add instructions for one agent. For example, `AGENTS.claude.md` adds instructions for Claude. Muster warns about unknown agent IDs and skips user overlays for agents listed in `skip_instructions`.

For a project, place the files in the project instruction source directory, normally `.muster/`. Claude's overlay goes into `CLAUDE.md`. If multiple enabled agents share root `AGENTS.md`, Muster leaves overlays that would go into that shared file out and warns.

## Why

Run `muster why <text>` to find matching lines in instruction sources and native files, installed skills, and subagents. The search ignores case. Add `--regex` for a regular expression, `--agent <id>` to select an agent, or `--project <dir>` to search project scope. Use `--format json` for paths, line numbers, layers, agents, and managed status.
