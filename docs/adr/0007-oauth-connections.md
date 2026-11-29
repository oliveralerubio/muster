# OAuth connections keep their tokens in a local token store, never in the vault

Agents need to act on a person's accounts (GitHub, Google, Slack, Linear,
Notion) without anyone creating and pasting an API key, and without the
agent seeing the credential. Composio, Arcade, Nango and Auth0 Token Vault
solve this with "connect with ...": an OAuth authorization in the browser
whose tokens a server keeps and uses for the agent.

## Decision

A connection is a secret reference `oauth://<id>`. It is declared in
`muster.toml` like any secret, with `service = "<provider id>"`, and its
`allow` and `approval` work exactly as for any other secret. The OAuth app's
client id and client secret are ordinary vault secrets in the `oauth` group
(`native://oauth/<service>-client-id`, `native://oauth/<service>-client-secret`),
so they sync to the fleet.

The tokens do not go to the vault. The vault is covered by the signed fleet
state (ADR 0005), and an hourly refresh would re-sign and re-sync it, with
races between machines whenever a provider rotates the refresh token.
Instead, the machine that connected the account keeps the tokens in its
local state, in `<state>/connections/tokens/<id>.age`, encrypted with age to
that machine's identity. That machine serves the agents (`secret_fetch`).
This is the model of Nango and Composio: one token store next to the server
that uses it. A refresh writes only that file.

The logic in `src/connections/` depends on traits, not on `Context` or local
paths: `TokenStore` (tokens and the per-connection refresh lock),
`AppCredentials` (client id and secret) and `ConnectionEvents` (audit).
Self-hosted Muster uses `FileTokenStore`, `VaultApps` and `LocalAudit`;
Muster Cloud plugs in PostgreSQL and its managed apps. `credential_for` is
the one entry point: it returns a valid access token for a connection
reference, refreshing it first when needed, and `None` for other references.

Choices made here:

- **Command names.** `muster connection providers|app|add|list|rm`. `app`
  reads the client id and secret from stdin (two lines) or graphical
  dialogs, never from arguments. `add` opens the browser and waits.
- **Protocol.** Authorization code with S256 PKCE and a 256-bit `state`,
  sent to every provider, and a loopback redirect on
  `http://127.0.0.1:<port>/callback` (RFC 8252). The state is compared in
  constant time; a wrong state, a missing code or a provider error ends the
  attempt and stores nothing. Providers that need an exact redirect get a
  fixed port in the catalog (53682 for Linear and Notion). For providers
  that refuse `http://` redirects (Slack) the person passes
  `--redirect-uri` to an HTTPS forwarder and `--port`.
- **HTTP.** Implemented by hand on `ureq`, which the repo already uses, with
  no OAuth library: the flows are small, and every provider quirk stays
  visible as catalog data.
- **Catalog.** Data in `src/connections/providers.rs` (TOML), keyed by the
  same ids as the broker's service catalog. A machine can add providers in
  `<state>/connections/providers.toml`. A custom provider cannot reuse a
  built-in id, and its endpoints must be HTTPS unless they are on a
  loopback host.
- **Renewal.** Refresh when the token expires within 5 minutes, capped at
  half its lifetime. One refresh at a time per connection: the store's lock
  is taken, the record is reloaded, and a token another caller just
  obtained is reused. A rotated refresh token replaces the old one.
  `invalid_grant` (or the provider's equivalent) marks the connection
  `needs_reconnect` with a message naming the command a person must run;
  Muster never calls the provider for it again until the person reconnects.
  Other failures are not retried for 30 seconds, and a still-valid access
  token keeps working meanwhile.
- **Disconnect.** `connection rm` revokes at the provider when it has an
  endpoint (RFC 7009, bearer, or GitHub's grant API), deletes the tokens
  even if revocation fails (with a warning), and removes the declaration.
- **Default scopes.** Least privilege that is still useful for an agent:
  GitHub `repo read:org read:user`; Google `openid email profile` (the person
  adds Gmail, Drive or Calendar scopes with `--scope`); Slack user scopes
  `channels:read channels:history chat:write users:read`; Linear
  `read,write`; Notion has no scopes (the person picks pages).
- **Panel.** The Connections view has a Connect button per provider whose
  app is configured. The panel opens the provider in a new tab, waits for
  the callback on a background thread and polls the attempt. If the browser
  blocks the tab, the panel shows a link.
- **No reveal.** An `oauth://` reference is never returned as plaintext:
  `secret get --reveal` and `secret run` refuse it after the usual `allow`
  and `approval` checks. Only `secret_fetch` uses the token, inside Muster.

## Consequences

- A connection works only on the machine that connected it. Other machines
  see it as `not_connected` in `connection list` and in the panel.
- Losing that machine's state loses the tokens: the person connects again.
  Nothing else breaks, since the declaration and the app live in the repo.
- Refreshing never creates a commit, never changes `fleet.state.json`, and
  never needs admin signatures. Declaring or removing a connection does,
  like any secret policy change.
