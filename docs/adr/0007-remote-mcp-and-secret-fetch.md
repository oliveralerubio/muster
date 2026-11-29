# ADR 0007: Remote MCP server and `secret_fetch`

## Context

Only agents running on the user's machine could use Muster secrets: they get
them through `secret run`, `secret get` or the stdio `muster mcp`. Agents that
run elsewhere, such as Claude web, Hermes on a VPS, OpenClaw or a customer's
own agent, had no way in. The goal is that any agent can use a credential
without ever seeing its value, and that the user configures as little as
possible. 1Password does not return values over MCP; Infisical Agent Vault and
Anthropic's secure deployment guidance attach credentials outside the agent.
Prior art is summarized in `docs/research/agent-credential-brokers.md`.

This ADR covers self-host: the user runs `muster` on their own server, behind
their own domain and TLS proxy. Muster Cloud serves the same tool from its own
repository, on top of the traits described below.

## Decision

### 1. Muster makes the call, the agent never holds the value

A new MCP tool, `secret_fetch`, takes a secret reference and an HTTP request
(method, URL, extra headers, body). Muster checks the policy, attaches the
credential, makes the request and returns status, final URL, filtered headers
and body. The same logic is the CLI command `muster secret fetch`, registered
in the command registry (ADR 0001), so the CLI, the MCP tool and the panel
share one implementation.

`secret_fetch` is offered only by the HTTP server. The stdio server keeps its
13 tools exactly as before; local agents keep using `secret run`, which already
keeps values out of the transcript.

### 2. Streamable HTTP, both protocol eras

`muster mcp --http <addr>` serves `/mcp` and `/healthz` with tiny_http, in
plain HTTP on the given address. TLS belongs to a proxy in front (Caddy in the
guide). It serves both eras of the MCP transport:

- Revision 2026-07-28, stateless: every request carries
  `_meta["io.modelcontextprotocol/protocolVersion"]`, client info and
  capabilities. The server implements `server/discover`, checks
  `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name` against the body
  (`-32020` on mismatch, `-32022` with the supported list on an unknown
  version) and keeps no session.
- Revisions 2025-03-26 to 2025-11-25: `initialize` creates a session
  (`Mcp-Session-Id`), bound to the identity that opened it, at most 1024, idle
  for at most 24 hours. `DELETE` ends it.

Clients in the wild still speak the session revisions, so serving only the
new one would leave Claude web and Hermes out today. Batches are refused,
`GET` gets 405 (no server-initiated stream is needed), bodies are capped at
4 MiB, and a disallowed `Origin` gets 403 (`--allow-origin` lists browser
origins).

### 3. Remote agent identities and bearer tokens

A remote agent is an identity with a kebab-case id (at most 63 characters, not
an adapter id or alias), a label, created and last-used times and an active or
revoked status. Ids are declared in `remote_agents = [...]` in `muster.toml`,
one namespace for self-host and Cloud, so `allow` accepts them with the same
typo detection as adapter ids. `muster remote-agent add|list|revoke` and the
web panel manage them; `add` declares the id through a signed manifest commit.

In self-host the credential is an opaque token (`mstr_` and 64 hex characters
from the OS random source), shown once. Only its SHA-256 is stored, in
`<state>/remote-agents.json`, compared in constant time. Requests carry
`Authorization: Bearer <token>`; a missing or wrong token gets 401 with
`WWW-Authenticate: Bearer realm="muster"` (and `error="invalid_token"` for a
wrong one), per RFC 6750. The identity of the token, not anything the client
says, is the agent the policy is checked for; `--agent` is refused with
`--http`.

There is no OAuth authorization server and no protected resource metadata in
self-host. Every target client accepts a static header, and running an OAuth
server on a personal VPS is more surface than it is worth. Cloud issues OAuth
2.1 access tokens bound to the same identities.

### 4. Usage rule: catalog first, hand-written rule otherwise

A secret is sent only where its usage rule allows. The rule lives with the
rest of its policy:

- `service = "<id>"` takes hosts, paths and credential placement from the
  catalog in `src/broker/services.rs`: anthropic, cloudflare, github, gitlab,
  google, linear, notion, openai, resend, sentry, slack, stripe, vercel and
  workos. The user writes no domains for these. The same id names the OAuth
  connection for that service.
- `[secrets."<ref>".fetch]` with `hosts`, `methods`, `paths`, and one of
  `header`/`format`, `query` or `basic_user`, for anything else.

An unknown service is a validation error with the closest id and a pointer to
the hand-written form. Both at once, an empty host list or a format without
exactly one `{value}` are refused when the manifest is parsed. No rule means
`fetch_rule_missing`: there is no default destination.

### 5. Check order

Every call goes through the same order and stops at the first failure:

1. the identity is active (`identity_revoked`, `identity_unknown`);
2. the agent is in `allow` (`secret_not_allowed_for_agent`);
3. approval, when the policy requires it (`secret_approval_required` with a
   request id; the user runs `muster secret approve <id>`; the lease lasts
   `approval_ttl`);
4. the usage rule: host, method, path (`fetch_host_not_allowed`,
   `fetch_method_not_allowed`, `fetch_path_not_allowed`), then the network
   checks below.

Approval comes before the destination check, as agreed with Cloud, so the
pending request a user approves is about the secret and agent, not one URL.
The lease lock is not held during the network call.

### 6. Network safety

- HTTPS only, except to private addresses when the rule says
  `private_network = true`.
- The host name is resolved once, every address is classified, and the
  connection is pinned to those addresses (a custom ureq resolver), so DNS
  rebinding cannot swap the target between check and connect. Cloud metadata
  (169.254.169.254, fd00:ec2::254, 100.100.100.200), link-local, multicast,
  documentation and reserved ranges are always refused. Loopback, RFC 1918,
  CGNAT and unique local IPv6 need `private_network`. IPv4-mapped and NAT64
  addresses are classified as the IPv4 they carry.
- System proxies are ignored. Redirects are followed by Muster, at most five,
  only within the same origin, each hop re-checked; any other redirect is
  `fetch_redirect_refused`.
- Limits: 30 s per call by default (at most 300 s), 1 MiB response by default
  (at most 16 MiB, read with a hard cap), 1 MiB request body.
- Agents cannot set the credential header, `Authorization`, `Cookie` or
  hop-by-hop headers. Responses keep an allowlist of headers and never
  `Set-Cookie`.

### 7. Scrubbing

Responses (headers and body) are scrubbed with `scrub_secrets`, the same
function as `secret run`, plus the URL-safe and unpadded base64 forms, base64
at every byte alignment and the exact injected material (for example the
Basic auth string). A body that is not UTF-8 is scrubbed as bytes and returned
as base64. Error messages never contain values.

### 8. Audit

Every call, allowed or refused, writes a `secret.fetch` event to the local
history: agent, reference, method, host, path, status, outcome and reason. No
value and no query string.

### 9. Pluggable stores

Cloud serves many workspaces from PostgreSQL, so the logic in `broker` does not
touch `Context` or files. It talks to public traits: `PolicyStore`,
`IdentityStore`, `ApprovalStore`, `AuditSink`, `CredentialResolver` (a chain;
the first that knows a reference wins, so OAuth connections plug in before the
vault) and `Transport`. `broker::local` implements them on local files for
self-host. `muster::broker` is part of the public API guarded by
`tests/test_cloud_api_surface.rs`.

### 10. Client names

`client_agent` also recognizes Pi (`pi-mcp-<server>`) and Hermes. These only
matter to the stdio server, where the client's name maps to an adapter; over
HTTP the token decides.

## Rejected approaches

- **One MCP tool per service** (`github_request`, `slack_post`, ...). It does
  not scale to arbitrary APIs and every new service would need a release. One
  generic tool with a catalog covers known services and hand-written rules
  cover the rest.
- **Returning the value to the agent.** Simple, but the key ends up in the
  model provider's logs and in the agent's reach for any later tool call. It
  is exactly what the stdio `secret_reveal` guards behind explicit opt-in.
- **A transparent `HTTPS_PROXY` like Infisical Agent Vault.** It needs control
  of the agent's network stack and a trusted CA, which Claude web and other
  hosted agents do not offer.
- **OAuth in the self-host server.** More code and more attack surface for a
  single-user server, when every target client accepts a static bearer header.
  Cloud does OAuth.
- **Following any redirect, or none.** Following cross-origin redirects would
  carry the credential to another host; following none breaks common APIs that
  redirect within the same origin. Same-origin only, re-checked, up to five.
- **Checking the destination before approval.** Approvals would then be tied to
  one URL and an agent could probe allowed hosts without a human in the loop
  being asked first.

## Consequences

- A remote agent with a valid token can call any URL its secrets' rules allow;
  the rule is the boundary, so catalog entries are kept narrow (paths for
  GitLab, Sentry, Slack).
- Responses larger than the limit fail instead of being truncated, so the
  agent never acts on a partial body.
- The server process holds decrypted values only for the duration of a call.
