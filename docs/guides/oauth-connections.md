# Connect accounts with OAuth

`muster connection` lets an agent use your GitHub, Google, Slack, Linear or
Notion account without anyone creating or pasting an API key. You authorize
Muster once in the browser. Muster keeps the tokens encrypted on this
machine, renews them, and uses them for the agent through `secret_fetch`.
The agent never sees a token.

This guide covers self-hosted Muster: you register your own OAuth app with
each provider. It takes a few minutes per provider and you do it once.

## How it works

1. You register an OAuth app with the provider and give Muster its client id
   and client secret. They are stored in the vault like any secret.
2. `muster connection add <provider>` (or Connect in `muster ui`) opens the
   provider's consent page. After you accept, the provider redirects the
   browser to `http://127.0.0.1:<port>/callback`, where Muster waits.
3. Muster checks the `state`, exchanges the code with its PKCE verifier, and
   stores the tokens in `~/.local/state/muster/connections/tokens/`,
   encrypted to this machine's key. The config repository only gets the
   declaration `[secrets."oauth://<id>"]` with `service = "<provider>"`.
4. You allow agents like for any secret:
   `muster secret allow oauth://github --entry claude`. Add
   `approval = "each"` in `muster.toml`, or pass `--approval each` to
   `connection add`, to approve every use.
5. The agent calls `secret_fetch` with `oauth://<id>`. Muster renews the
   token if needed, attaches it to the request and removes it from the
   answer.

The tokens live only on the machine that connected the account. Connect on
the machine that runs the agents' MCP server.

## Register the OAuth app

Run `muster connection providers` to see the providers, whether an app is
configured, and the redirect URI each one needs.

### GitHub

1. Open <https://github.com/settings/developers> and choose **New OAuth
   App** (or a GitHub App with user authorization, whose tokens expire and
   are renewed).
2. Homepage URL: any page you own. Authorization callback URL:
   `http://127.0.0.1/callback`. GitHub accepts any port on a loopback
   callback.
3. Generate a client secret.

OAuth App tokens never expire, so `connection list` shows them as active
with no expiry. Default scopes: `repo read:org read:user`.

### Google

1. In <https://console.cloud.google.com/apis/credentials> create an OAuth
   client of type **Desktop app**. Configure the consent screen first if
   asked, and enable the APIs you plan to call.
2. Desktop clients accept any loopback port; there is no redirect URI to
   enter.

Default scopes: `openid email profile`. Add what the agent needs, for
example `--scope https://www.googleapis.com/auth/gmail.readonly`. While the
consent screen is in Testing, Google expires refresh tokens after 7 days;
publish the app to avoid weekly reconnects.

### Slack

1. In <https://api.slack.com/apps> create an app and add **User Token
   Scopes** under OAuth & Permissions.
2. Slack only accepts HTTPS redirect URLs. Run an HTTPS forwarder to a local
   port (for example a tunnel to `127.0.0.1:8977`), register
   `https://<forwarder>/callback`, and connect with
   `muster connection add slack --port 8977 --redirect-uri https://<forwarder>/callback`.

Muster requests a user token. Tokens expire only when token rotation is on
for the app; Muster renews rotated tokens.

### Linear

1. In <https://linear.app/settings/api/applications/new> create an OAuth
   application.
2. Callback URL: `http://127.0.0.1:53682/callback`. Linear matches it
   exactly, so Muster always listens on port 53682 for Linear.

Default scopes: `read,write`.

### Notion

1. In <https://www.notion.so/profile/integrations> create a **public**
   integration.
2. Redirect URI: `http://127.0.0.1:53682/callback`.

Notion has no scopes: during authorization you pick the pages the
integration may access.

## Give Muster the app

Pipe the client id and the client secret, one per line. They never go in
arguments or in your shell history:

```sh
printf '%s\n%s\n' "$CLIENT_ID" "$CLIENT_SECRET" | muster connection app github --value-stdin
# or, with dialogs:
muster connection app github --prompt
```

## Connect, check, disconnect

```sh
muster connection add github                 # opens the browser; --no-browser prints the URL
muster connection add google --id google-work --scope openid --scope email
muster connection list                       # active, expiring, needs_reconnect, not_connected
muster secret check oauth://github           # renews the token if needed; never prints it
muster connection rm github --yes            # revokes at the provider when possible, deletes the tokens
```

In `muster ui`, the Connections view has a **Connect** button per
configured provider, shows each connection's state, and offers Reconnect and
Disconnect.

## When a connection needs you

If the provider rejects the refresh token (you revoked the app, the grant
expired, the password changed), the connection becomes `needs_reconnect`.
Muster stops calling the provider for it, and every use answers with the
command to run, for example `muster connection add github`. Connecting again
replaces the tokens and keeps the declaration and its `allow` list.

## A provider that is not built in

Add it to `~/.local/state/muster/connections/providers.toml` on the machine
that connects, with the fields of the built-in catalog in
`src/connections/providers.rs`:

```toml
[gitlab-corp]
display_name = "GitLab (corp)"
authorization_url = "https://gitlab.corp.example/oauth/authorize"
token_url = "https://gitlab.corp.example/oauth/token"
revocation_url = "https://gitlab.corp.example/oauth/revoke"
revocation = "rfc7009"
default_scopes = ["read_api"]
pkce = true
refresh = true
```

Custom ids cannot reuse a built-in id, and endpoints must use HTTPS unless
they run on 127.0.0.1.

`secret_fetch` knows where to send the token of a built-in provider (the
`service` catalog, `muster secret services`). A custom provider needs a usage
rule next to its declaration in `muster.toml`:

```toml
[secrets."oauth://gitlab-corp".fetch]
hosts = ["gitlab.corp.example"]
paths = ["/api/v4/**"]
```
