# Connect remote agents to a self-hosted Muster

Agents that do not run on your machine, such as Claude web, Hermes or
OpenClaw, can use your Muster secrets through `muster mcp --http`. The agent
never sees a secret's value. It calls the `secret_fetch` tool with a secret
reference and an HTTP request; Muster checks the policy, attaches the
credential, makes the call and returns the response with the value removed.

This guide covers self-host: you run `muster` on your own server behind your
own domain. Muster Cloud offers the same tool with its own sign-in.

## What you need

- A server with an initialized Muster fleet (`muster init` or `muster join`)
  that holds the secrets you want to share.
- A public HTTPS name for it, such as `muster.example.com`, served by a TLS
  proxy (Caddy below). Muster itself listens on plain HTTP on localhost.

## 1. Create an identity for each agent

Every remote agent gets its own identity and token, so you can see and revoke
each one separately.

```sh
muster remote-agent add claude-web --label "Claude web (personal)"
muster remote-agent add hermes --label "Hermes on the VPS"
muster remote-agent add openclaw-ventas --label "OpenClaw, sales"
```

Each command adds the id to `remote_agents` in `muster.toml` and prints a token
that starts with `mstr_`. The token is shown only once; Muster keeps only its
hash. Copy it into the agent's configuration straight away. If you lose it, run
`muster remote-agent add <id> --rotate` for a new one; the old token stops
working.

You can also create, rotate and revoke identities from the web panel
(`muster ui`, Secrets page, "Remote agents").

```sh
muster remote-agent list
muster remote-agent revoke openclaw-ventas
```

A revoked identity is refused on its next request.

## 2. Say where each secret may go

An agent may use a secret only when three things are true: its id is in the
secret's `allow` list, any required approval is granted, and the secret has a
usage rule that covers the request.

For a known service, name it. Muster already knows its hosts, paths and how the
credential is sent:

```toml
[secrets."native://app/github"]
allow = ["claude-web", "hermes"]
service = "github"
```

`muster secret services` lists the catalog: anthropic, cloudflare, github,
gitlab, google, linear, notion, openai, resend, sentry, slack, stripe, vercel
and workos.

For any other API, write the rule by hand:

```toml
[secrets."native://app/acme"]
allow = ["openclaw-ventas"]
approval = "each"
approval_ttl = "8h"

[secrets."native://app/acme".fetch]
hosts = ["api.acme.example"]
methods = ["GET", "POST"]
paths = ["/v2/**"]
header = "X-Api-Key"      # default Authorization
format = "{value}"        # default "Bearer {value}"
```

Instead of a header you can use `query = "api_key"` (sent as a query
parameter) or `basic_user = "me"` (HTTP Basic, with the secret as password).
Hosts take `*.example.com` for subdomains and `host:port` for a non-default
port. Paths take `*` for one segment and `**` for any number. HTTPS is
required. Private and loopback addresses are refused unless the rule sets
`private_network = true`; cloud metadata and link-local addresses are always
refused.

Commit these edits the way you change any secret policy, for example with
`muster secret allow` or by editing `muster.toml` and running
`muster trust resign`.

With `approval = "each"`, the first call returns a pending request id. Approve
it on the server:

```sh
muster secret requests
muster secret approve <request-id>
```

The approval lasts for `approval_ttl` (default 15 minutes, at most 24 hours).
After it expires, the next call asks again.

## 3. Run the server

```sh
muster mcp --http 127.0.0.1:8765
```

The MCP endpoint is `http://127.0.0.1:8765/mcp` and `GET /healthz` answers
`{"ok":true}`. Useful flags:

- `--allow-origin <origin>`: browser origins allowed to call the server
  (repeatable). Requests with any other `Origin` header get 403. Agents that are
  not browsers send no `Origin` and are not affected.
- `--fetch-timeout <seconds>`: time limit for each `secret_fetch` (default 30,
  at most 300).
- `--max-response-bytes <n>`: largest upstream response accepted (default
  1 MiB, at most 16 MiB).

To keep it running, a systemd user unit is enough:

```ini
# ~/.config/systemd/user/muster-mcp.service
[Unit]
Description=Muster MCP over HTTP

[Service]
ExecStart=%h/.local/bin/muster mcp --http 127.0.0.1:8765
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now muster-mcp
loginctl enable-linger "$USER"   # keep it running after you log out
```

## 4. Put HTTPS in front

Muster does not terminate TLS. Caddy gets and renews a certificate on its own:

```caddyfile
muster.example.com {
	reverse_proxy /mcp 127.0.0.1:8765
	reverse_proxy /healthz 127.0.0.1:8765
}
```

Expose only `/mcp` and `/healthz`. Do not proxy the web panel (`muster ui`); it
is meant for localhost only.

Check it from another machine (`401` means it is reachable and asking for a
token):

```sh
curl -si https://muster.example.com/mcp -X POST | head -1
```

## 5. Connect each agent

Every agent needs the same two things: the URL `https://muster.example.com/mcp`
and the header `Authorization: Bearer <token>` with that agent's token.

### Claude web

In claude.ai, open Settings, Connectors, then "Add custom connector". Enter a
name and the URL. Under request headers, add `Authorization` with the value
`Bearer mstr_...` (type the word `Bearer` yourself). The authentication
settings cannot be edited after saving, so check them before you save. The
server must be reachable from the public internet.

### Hermes

Add the server to `mcp_servers` in `~/.hermes/config.yaml`:

```yaml
mcp_servers:
  muster:
    url: https://muster.example.com/mcp
    headers:
      Authorization: "Bearer mstr_..."
```

### OpenClaw

Add it under `mcp.servers` in the OpenClaw config, with the Streamable HTTP
transport:

```json
{
  "mcp": {
    "servers": {
      "muster": {
        "url": "https://muster.example.com/mcp",
        "transport": "streamable-http",
        "headers": {
          "Authorization": "Bearer mstr_..."
        }
      }
    }
  }
}
```

or `openclaw mcp set muster '{"url":"https://muster.example.com/mcp","transport":"streamable-http","headers":{"Authorization":"Bearer mstr_..."}}'`.
Run `openclaw mcp doctor muster --probe` to check the connection.

### Your own agent

Any MCP client that speaks Streamable HTTP works, on either the current
stateless protocol (2026-07-28) or the earlier session-based revisions
(2025-03-26 to 2025-11-25).

## What the agent sees

`tools/list` returns the same tools as the local `muster mcp` plus
`secret_fetch`. A call looks like:

```json
{
  "name": "secret_fetch",
  "arguments": {
    "reference": "native://app/github",
    "url": "https://api.github.com/user",
    "method": "GET",
    "header": ["Accept: application/vnd.github+json"]
  }
}
```

The result holds the status, the final URL, the response headers that are safe
to pass on (never `Set-Cookie`), and the body. If the upstream echoes the
credential back, raw, base64 or URL-encoded, it is replaced with
`<redacted:native://app/github>`.

A refused call is a tool error with a stable code and a hint, for example
`fetch_host_not_allowed` (with the allowed hosts), `secret_not_allowed_for_agent`,
`secret_approval_required` (with the request id), `fetch_rule_missing`,
`fetch_redirect_refused` or `fetch_destination_private`. Redirects are followed
only within the same origin, up to five.

Every call, allowed or refused, is recorded in the audit log as
`secret.fetch` with the agent, secret reference, method, host, path, status
and outcome. No value is ever written there (`muster history`).

## Security notes

- The agent never receives the value: not in the result, not in error
  messages, not in headers. An agent tricked into sending the request elsewhere
  is refused before anything leaves the server.
- An agent cannot set the credential header itself, nor `Cookie`, nor
  hop-by-hop headers.
- `muster mcp` over stdio is unchanged and has no `secret_fetch`; local agents
  keep using `secret run`.
- Treat a token like a password. Revoke it as soon as an agent no longer needs
  access.
