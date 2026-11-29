# Usage

`muster usage [--since 14d] [--agent ID] [--project DIR] [--max-file-bytes N]` scans local session transcripts on this machine without network access and reports per-item `uses`, `sessions`, `last_used`, per-agent breakdown, `sessions_scanned`, `sources` (with `malformed_lines` and `skipped` files by reason), and `unused` managed skills, MCP servers, and subagents with a `muster disable <kind>:<name>` suggestion. Claude Code transcripts are supported for skills, MCP servers, and subagents; Codex transcripts are partially supported (skills and MCP servers); OpenCode and Antigravity are reported as `unsupported`. Prompt, response, and tool argument text is never output or stored. Suggestions are advisory because transcript coverage can be incomplete.

See [Session usage privacy](../security/session-usage.md) for what the report reads and emits.
