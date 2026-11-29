# Agent credential brokers: prior art

Read on 2026-11-29 for ADR 0007. Sources: Infisical Agent Vault (Git commit
16ec8d5), `@composio/core` 0.32.0 and `@arcadeai/arcadejs` 2.4.1 from npm. Only
behavior was studied; no code was copied or run.

## Infisical Agent Vault

A Go proxy. The agent sends ordinary HTTP through it; there is no tool call.

- **Rules** ("services") have a host (exact or `*.x.y`), an optional path glob
  and port, and an auth type: bearer, basic, API key header with optional
  prefix, header templates, or passthrough. The most specific rule wins. There
  is no method restriction.
- **Substitution.** A placeholder in the agent's request can be replaced with
  the secret, only on the parts the rule lists (path and query by default).
- **SSRF.** The dialer checks every address right before connecting, after
  resolution, and unmaps IPv4-mapped IPv6 first. Cloud metadata is always
  blocked; loopback, private, link-local, CGNAT and ULA ranges are blocked
  unless the operator allows them.
- **Redirects** are not followed; a 3xx goes back to the caller.
- **Responses** have hop-by-hop headers and `Set-Cookie` removed. The body is
  not scanned for the secret. The response size is unlimited by default.
- **Errors** are marked as coming from the proxy and carry `{error, message,
  help}`. No matching rule returns a hint the agent can turn into a proposal,
  which a human approves in the browser (pending, applied, rejected, expired).
- On a 401 with an OAuth credential it refreshes once and retries, for GET and
  HEAD only.

## Composio

- Connections move through initializing, initiated (with a URL the user must
  open), active, failed, expired, inactive and revoked.
- `waitForConnection` polls with backoff and fails with the status and reason.
- For agents, a meta tool returns a sign-in link instead of throwing.
- Its own SSRF guard pins DNS to the checked addresses and follows redirects by
  hand, at most five, re-checking each hop.

## Arcade

- An authorization has an id, a status (not started, pending, completed,
  failed) and a URL. `auth.status` can long-poll.
- A tool that lacks authorization returns `authorization_required` with the URL
  and a message telling the agent to send the user there.
- Tool errors carry a kind, `can_retry` and `retry_after_ms`.

## What Muster took

- Denials are ordinary tool errors with a stable code, a message and a hint
  that says what a human must do next (`muster secret approve <id>`).
- Rules have exact or wildcard hosts, path globs and, unlike Agent Vault, an
  explicit method list. Credentials go in a header, a query parameter or Basic
  auth. No rule means no call.
- Addresses are checked after resolution and the connection is pinned to them.
  IPv4-mapped (and NAT64) addresses are unmapped. Metadata is always blocked,
  private ranges only with an explicit opt-in.
- Redirects are followed by hand, at most five, same origin only, each hop
  re-checked. System proxies are ignored.
- `Set-Cookie` and hop-by-hop headers are dropped. Unlike Agent Vault, the body
  and headers are also scrubbed for the value in raw, base64 and URL-encoded
  forms.
- A total timeout and hard request and response caps. Over the cap is an error,
  not a truncated body.
- Agent headers cannot override the injected credential header.

## What Muster left out

- The transparent proxy model: hosted agents such as Claude web cannot be
  pointed at a proxy with a custom CA.
- Agent-written rule proposals. The user writes the rule (or names a catalog
  service); the agent only asks to use it.
- `can_retry` and `retry_after_ms`: the approval flow already returns the
  request id, and the codes are specific enough to decide.
