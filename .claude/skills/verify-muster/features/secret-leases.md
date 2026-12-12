# Runtime secret leases and human approvals

When an agent (identified via MCP or CLI `--agent`) asks to reveal a secret whose policy is
`approval = "each"` in `[secrets."<reference>"]`, muster refuses, records a pending request in
`secret-leases.json` (state dir) and tells the human the request id. A human approves (`muster
secret approve <id> [--ttl 15m]`, TTL max 24h) from a real terminal or a confirmed web session —
`--yes` alone is NOT enough without a TTY. Approval grants a time-boxed lease; a later reveal within
the lease succeeds and is audited. `muster secret deny <id>` removes the request; `muster secret
revoke <id>|--all` kills leases early.

## Sub-features

- Request creation: first agent reveal attempt fails with diagnostic `secret_approval_required`
  (suggestion: `muster secret approve <id>`), writes a `secret.request` history line and the pending
  request (repeated attempts reuse the same id).
- Listing: `muster secret requests`, `muster secret leases`; API `GET /api/secret/requests`,
  `GET /api/secret/leases`.
- Approve / deny: `POST /api/secret/approve` `{id, ttl?, confirm:true}` (the web session with
  `confirm` counts as a human), `POST /api/secret/deny`.
- Revoke: `POST /api/secret/revoke` `{id, confirm:true}` or `{"all":true,"confirm":true}`; after a revoke, further reveals are
  blocked again (the lock covers policy check and audited reveal).
- Panel: the "Secrets & approvals" tab lists pending requests (Approve/Deny buttons) and active
  leases (Revoke button).

## How to get to it (user POV)

Set these fields in the existing policy table in muster.toml. For MCP also list the reference in `mcp_server.reveal`.

```toml
[secrets."native://verify/api"]
allow = ["claude"]
approval = "each"
approval_ttl = "15m"
```

The agent's reveal fails; the human opens the panel (Secrets tab) or runs `muster secret requests`,
approves, and the agent retries within the TTL. The Secrets tab shows both queues on one screen.

## Driving it with muster-harness

```bash
timeout -k 30s 600s "$(dirname "$H")/verify-access"
```

The helper starts a fresh owner and adds `verify/api` on stdin. It updates the existing
policy and MCP section, runs `trust resign`, then checks the signature and pin. MCP
`secret_reveal` must return `secret_approval_required` and create exactly one request.
After a confirmed approval the lease must exist and the returned value must match
the synthetic input. The helper compares it without printing it.

Revoking the lease must empty the lease list. The next reveal must create a new request,
which the helper denies. Inspect the saved history for the ordered audit events.
The helper checks config, state and evidence files for the marker before cleanup.

## Gotchas

- Use only synthetic data. Do not append duplicate TOML tables to the generated manifest.
- The harness sends the recognized client name `claude-code`. MCP client names are advisory.
- A lease is scoped to reference, agent and project. This fixture uses no project.
- Approval requires a human terminal or a confirmed web session. TTL is 1 second to 24 hours.
- This journey checks revocation immediately. It does not wait for expiry.
