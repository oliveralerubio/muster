# MCP server (agent tools over stdio)

`muster mcp` runs a JSON-RPC 2.0 server over stdio (one message per line) that exposes
tools to coding agents: `status`, `doctor` (`--fix` hidden), `plan`, `effective` and `why` and
`usage` (`--project` hidden), `provider_list`, `secret_list_meta`, `skill_list`, `mcp_server_list`, `proposal_list`, `propose_change` (records a
proposal and returns its plan, never applies it) and `secret_reveal` (audited as the calling agent). Responses are the same JSON envelopes as
`muster --format json <command>`.

## Sub-features

- `initialize`: negotiates protocol version (supports `2025-06-18`, `2025-03-26`, `2024-11-05`),
  advertises `capabilities.tools`, and reads `clientInfo.name` to identify the calling agent —
  reveals are audited under that agent id.
- `tools/list`: the tool table with input schemas derived from the command registry.
- `tools/call`: runs the registry command; boolean hidden params are never offered, forced params
  are always set.
- Changes: only via `propose_change` → a human runs `muster proposal accept <id>` then
  `muster sync`.
- `ping` and notifications (no `id`) get an empty reply / no reply; unknown methods return
  `method not found`.

## How to get to it (user POV)

An agent host (Claude Code, Codex, ...) adds `muster mcp` as a stdio MCP server. The agent calls
`tools/list` and `tools/call` like any MCP server; muster answers with its usual envelopes. Humans
never interact with it directly except to accept proposals the agent made.

## Driving it with muster-harness

```bash
$H launch $RUN && $H doctor $RUN
$H mcp $RUN initialize                        # protocolVersion, serverInfo muster, instructions
$H mcp $RUN tools-list                        # 13 default tools incl. effective, why, usage, secret_reveal
$H mcp $RUN tools-call status
$H mcp $RUN tools-call effective '{}'
$H mcp $RUN tools-call why '{"text":"instructions"}'
$H mcp $RUN tools-call nope '{}'              # expect error, exit 1 (unknown tool)
$H mcp $RUN tools-call propose_change '{"path":"docs/note.md","contents":"hi","message":"note"}'
$H cli $RUN -- --format json proposal list    # the proposal exists; nothing applied
```

Observable end state that proves it: `initialize` returns `serverInfo.name == "muster"`;
`tools/list` contains the 13 default tools listed above in this fresh fixture; `tools/call status` returns the same
`result` as `$H cli $RUN -- --format json status`; `propose_change` creates a proposal (visible in
`proposal list`, and the target file is untouched until a human accepts and syncs); each call leaves
an evidence file with the request and response. Reveal evidence keeps only failure diagnostics.

## Gotchas

- The harness `mcp` subcommand sends `initialize` (identifying as a claude-code client, so reveals
  are audited to agent `claude`) followed by your one request, in a single `muster mcp` process;
  tool calls work without the explicit `initialize` action.
- The fixture uses stdio without HTTP tools. Use `muster mcp --agent <id>` to pin an agent in a real integration. Client names alone are advisory.
- MCP reveal gate: `secret_reveal` first requires the reference in `[mcp_server] reveal` in
  muster.toml, then an identified client, then the `[secrets...] allow` grant — each gate has its
  own `security` error message.
- No TTY: `secret_reveal` for a reference with `approval = "each"` fails with
  `secret_approval_required` — that is the human-approval gate, see `secret-leases.md`.
- Responses are line-delimited JSON; the harness parses the reply whose `id` matches and reports
  exit 1 on a JSON-RPC error, so a non-zero exit is a failed call, not a crash.
- `--project` is never offered to agents (arbitrary directory access); `doctor --fix` is hidden
  (write).
- The MCP server runs inside the sandbox when driven by the harness, so it sees the sandbox HOME and
  empty transcripts — same scoping as `$H cli`.
