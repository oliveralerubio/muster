# Importing what your agents already use

`muster import agents` reads the user-scope files of Claude Code, Codex, OpenCode, Antigravity CLI and Pi (or only those named with `--agent`) and adds what it finds to the config repo, then commits:

- Instructions become `AGENTS.md`, from the first agent that has any (Claude, Codex, OpenCode, Antigravity, Pi). An agent whose text differs gets it in `AGENTS.<agent>.md`. Muster's own managed block markers and Claude's `@AGENTS.md` line are removed first. The native files keep their words, now inside Muster's managed block, so `muster agents apply` does not add a second copy.
- MCP servers become `[mcp.<name>]`. `${VAR}` and `$VAR` become `env://VAR`, allowed for the agent the server came from. A literal `env` or header value under a secret-looking key, or one that looks like an API token, is stored encrypted in the vault as `native://imported/<server>-<key>` (`literal_secret_imported`), allowed only for the agents whose own file held it, and the server references it. A server that passes a literal secret in its arguments or URL, or builds a credential around a variable (`Bearer $TOKEN`), is skipped whole and stays in the agent's own file.
- The MCP servers and hooks imported unchanged already run on this machine, so they are pre-approved here: the next `muster sync` applies them without asking. `muster machine add` copies these approvals to the machine it adds; a definition changed in the repo afterwards still needs approval.
- Models, Claude permissions and hooks, and Pi packages go to `[agents]`. Provider endpoints become `[providers]` with placeholder `env://MUSTER_IMPORTED_<ID>_KEY` keys. Login stores are never read.
- Subagents become `subagents/<name>.md` (Codex TOML and OpenCode agents are translated). Unmanaged skills are imported like `muster skill import --all`; pass `--no-skills` to leave them.
- Instructions, subagents and skills that contain what looks like a credential are not imported; the warning names the file. Pi packages stay with Pi when the list holds a local path or a filtered entry.

Nothing already in the config repo is overwritten: a difference is an `import_conflict` warning and the current value stays. `--dry-run` reports the whole import without writing.

