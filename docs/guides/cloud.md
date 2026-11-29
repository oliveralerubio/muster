# Connect a machine to Muster Cloud

Muster Cloud is an optional hosted transport. The free CLI, team mode and your
own Git remote continue to work without a Cloud account. Muster Cloud is a
separate hosted service; its source is not in this repository. This guide covers
only what the CLI does.

## Sign in and select a workspace

Open the service in your browser, sign in and create a workspace. Then run:

```sh
muster cloud login --endpoint https://cloud.example.com
muster cloud workspaces
```

Replace the example URL with your service's HTTPS address. Review the device
code in the browser and explicitly approve the CLI login. Use `--no-browser`
when you want to open the displayed address yourself.

Login authorizes your account to use Cloud. It does not approve a machine in
the fleet or transfer signing keys.

## Link and publish the first machine

Use an existing initialized fleet. If this machine has no Muster configuration,
initialize one first with `muster init --machine laptop`.

```sh
muster cloud link --workspace <workspace-id>
muster sync --push
```

Choose the identifier from `muster cloud workspaces`. Repeating the link command
for the same workspace preserves the machine identifier. The first machine of
the workspace owner may bootstrap an empty workspace; its signed fleet must
authorize its own signing key.

Cloud stores Git history and encrypted vault files. Configuration and vault
metadata can be visible to the service. Machine private keys and local account
tokens stay outside the synchronized repository.

## Verify a fleet on another machine

Sign in and link the other machine to the same workspace. Compare the signing
fingerprint with `muster trust show` on a trusted machine, then pull:

```sh
muster sync --pull --expect-signer <trusted-fingerprint>
```

For an exact state confirmation, use the payload hash from the trusted
machine instead:

```sh
muster sync --pull --expect-state <trusted-payload-hash>
```

The CLI verifies incoming history before applying it. A machine that already
accepted a fleet requires the exact state hash to replace that fleet with an
unrelated history. A signer name alone cannot discard its existing trust.

Linking and downloading do not grant permission to publish or decrypt secrets.
The fleet's local signed enrollment rules, including team quorum, govern that
permission. The complete Cloud enrollment and conflict-resolution CLI workflows
are still being implemented.

Accepting an invitation requires the service's web console. A CLI login can read
workspaces and link machines, but it cannot join a workspace.

## Inspect or remove local access

```sh
muster --format json cloud status
muster --format json cloud unlink
```

Status reports the local endpoint, workspace and machine identifier without
contacting Cloud or revealing a token. A local link does not establish that the
service currently authorizes that machine.

Unlink removes the local link and its cached revision and publication state.
Repeating it succeeds, including when fleet verification fails. It preserves
the repository, fleet keys and account login; it does not cancel a subscription.

To remove the local account login, run:

```sh
muster --format json cloud logout
```

Logout attempts remote account-token revocation and reports `server_revoked`.
It removes the local login even if the service is unreachable. It does not
revoke fleet keys or cancel billing.

## Let agents connected to Cloud use a secret

By default Cloud cannot decrypt any secret. To let agents that connect to your
workspace's hosted MCP server use a secret, an admin marks it:

```sh
muster secret cloud-enable native://work/api
```

The command reads the workspace's Cloud public key (`GET
/v1/workspaces/{ws}/agent-key` with your login), adds it to `[cloud]` in
`muster.toml` and re-encrypts the secret's group for it. A vault group is one
ciphertext, so Cloud can then decrypt every secret in that group; the
confirmation lists them. For those secrets you give up the promise that Cloud
cannot read your secrets. Agents still only receive what `[secrets."<ref>"]
allow` grants them, and they never see the value.

```toml
[cloud]
workspace = "6f1c2a52-8d0e-4b8a-9a43-2f1e8d5c7b10"
recipient = "age1..."
groups = ["work"]
```

Your login and this machine's link must name the same Cloud; otherwise the
command refuses. Once `[cloud]` names a workspace key, the command never
replaces it with another one.

`[cloud]` is signed governance: under `[team] required_approvals = 2` the change
stays pending until a second admin co-signs. With a quorum, Cloud receives the
re-encrypted group together with the pending proposal but uses only the
accepted revision, and the admin running the command must already read the
group. `muster secret list` shows `cloud: true` for every secret whose group
Cloud can decrypt, and `cloud_pending: true` when `muster.toml` lists the group
but its ciphertext does not have the Cloud key yet (run `cloud-enable` to
re-encrypt it). Only `native://` secrets can be marked; keep secrets Cloud must
never read in a group that is not marked.

```sh
muster secret cloud-disable native://work/api
```

re-encrypts the group without the Cloud key. Cloud could read the earlier
values, so rotate them. `[cloud]` stays in `muster.toml` with `groups = []`
after the last group is unmarked, so the workspace and its key stay pinned.

## Export a verified copy and leave Cloud

`muster cloud export` downloads the workspace's complete Git bundle with your
account session, verifies it against the service's export manifest (the bundle
hash, the accepted revision and epoch, and the bundle tip must all agree), and
writes it atomically with private permissions:

```sh
muster --format json cloud export --output fleet.bundle
```

The result reports the written `path`, the `revision`, and the full `manifest`
(revision, epoch, signer, sha256). Use `--workspace <id>` to export another
workspace your account can read — that works on a login-only machine and
after `cloud unlink`; only the default (linked) workspace needs the link. A
workspace the account cannot read is refused with the service's own status
and no file is written. Account and device tokens never appear in argv, URLs
or output. Export stays available to members regardless of plan status.

The verified bundle is your exit from Cloud. After `muster cloud unlink`, a
fresh machine restores the fleet from the bundle alone — no Cloud involved:

```sh
muster sync --pull --remote /path/to/fleet.bundle --expect-state <trusted-payload-hash>
muster enroll --name laptop
```

The join needs no prior `muster init`: it creates the config repo on `main`
(the branch fleet bundles publish) and verifies the complete signed history
against the exact `--expect-state` (or `--expect-signer`) read from
`muster trust show` on a machine you already trust before anything is
applied. From there the fleet works like any open-source team: enrollment
requests and approvals travel over plain Git remotes, and `muster sync`
applies and commits locally. If no original machine survives, the offline
recovery key `init` returned (or showed once) approves the fresh machine:

```sh
muster enroll --name laptop
cat recovery.key | muster approve laptop --recovery-key-stdin
```

Keep the exported bundle private — it contains the full configuration and
vault ciphertext history.

## Rate limits

When the service answers `429 rate_limited`, the CLI retries once if the request
is safe to repeat, after the `Retry-After` interval (up to 60 seconds; 1 second
when none is sent). A longer `Retry-After`, or a second `429`, is reported at once
with when to try again; a timer-driven sync simply tries on its next run.
Background sync of a normal fleet makes only a few signed requests per run.
