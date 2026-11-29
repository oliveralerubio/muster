# OAuth connections: what Nango and Composio do

Research before building `muster connection` (2026-11-29). The goal was to
copy behavior that works in production, not code. Sources:

- Nango, open source: `packages/providers/providers.yaml` and
  `packages/shared/lib/services/connections/credentials/refresh.ts`, plus the
  guide `docs/guides/auth/token-refreshing.mdx` (master branch).
- Composio, no source: the published npm package `@composio/core` 0.32.0,
  read through its shipped type definitions (`dist/*.d.mts`). The REA server
  was not reachable in this session, so the package was unpacked with
  `npm pack` and only its public types were read.

## Provider catalog (Nango `providers.yaml`)

Each provider is a YAML entry: `authorization_url`, `token_url`,
`authorization_params`, `scope_separator`, and flags for provider quirks.
Nango keeps quirks as data, which is the model Muster follows in
`src/connections/providers.rs`. The quirks that matter for the five
providers Muster ships:

| Provider | What Nango records | What Muster does |
|---|---|---|
| GitHub | plain OAuth2 entry, no refresh flags | `invalid_grant_errors = ["bad_refresh_token", ...]`, revocation through `DELETE /applications/{client_id}/grant`. OAuth App tokens never expire; GitHub App user tokens expire after 8 hours. |
| Google | `access_type=offline`, `prompt=consent` | same parameters, so Google returns a refresh token. RFC 7009 revocation at `oauth2.googleapis.com/revoke`. |
| Slack | `scope_separator: ','`, `alternate_access_token_response_path: authed_user`, `disable_pkce: true` | comma separator, `user_scope`, user token read from `authed_user`. PKCE is still sent (see below). Slack only accepts HTTPS redirect URLs. |
| Linear | `scope_separator: ','`, `prompt: consent`, `disable_pkce: true` | comma separator, PKCE sent, fixed loopback port 53682 because the callback must match exactly. |
| Notion | `authorization_method: header`, `body_format: json`, `owner: user` | `client_auth = "basic"`, `body_format = "json"`, `owner=user`. |

Nango turns PKCE off for Slack and Linear. Muster sends S256 PKCE to every
provider: RFC 7636 servers that do not implement it ignore the parameters,
and a flow without PKCE is a stated anti-goal. The `pkce` flag in Muster's
catalog only records whether the provider verifies it.

## Refresh logic (Nango `refresh.ts`)

- A refresh happens when the token expires within a margin
  (`REFRESH_MARGIN_MS = 15 minutes`, overridable per provider).
- One refresh at a time per connection: a lock keyed by
  environment, integration and connection, with a 10 s TTL. After taking the
  lock, Nango reloads the connection and returns the stored credentials if
  another caller already refreshed them. If taking the lock times out, it
  checks again before failing.
- After a failed refresh, calls within `REFRESH_FAILURE_COOLDOWN_MS =
  30 seconds` fail fast without calling the provider.
- A connection that keeps failing is marked `refresh_exhausted` and stops
  refreshing; the API then answers `424 invalid_credentials` and the app must
  ask the user to reconnect. Providers report a dead grant as
  `invalid_grant` with provider-specific descriptions.

Muster keeps the lock, the reload after the lock, and the 30-second cooldown.
It differs in two places. Its margin is 5 minutes, capped at half the
token's lifetime, so short-lived tokens are not refreshed on every use. It
treats `invalid_grant` (and the provider's equivalents) as final at once:
retrying a dead refresh token cannot succeed, so the connection becomes
`needs_reconnect` after one request.

## Connected account states (Composio SDK types)

`ConnectedAccountStatuses` in `@composio/core` has `INITIATED`,
`INITIALIZING`, `ACTIVE`, `FAILED`, `EXPIRED`, `INACTIVE` and `REVOKED`.
The SDK emits an event "when a connected account expires due to
authentication refresh failure", and `waitForConnection()` polls a pending
connection until it is active. `refresh()` on a connected account is
deprecated in favor of server-side refresh.

Muster needs fewer states because a connection only exists after a
successful exchange (no `INITIATED`), and Muster is the refresher:

| Muster state | Meaning | Closest Composio state |
|---|---|---|
| `active` | usable now, or renewable | `ACTIVE` |
| `expiring` | expires within a day and has no refresh token | none |
| `needs_reconnect` | grant rejected, or expired without a refresh token | `EXPIRED` |
| `not_connected` | declared in `muster.toml`, no tokens on this machine | none |

The panel's Connect button follows `waitForConnection()`: it starts the flow
and polls the attempt until it ends.
