# Isolate a server

Treat a lost server as a copy of everything it could read, including old Git
revisions and application caches. A local approval timer cannot protect a
machine from its own administrator. Keep the only administrative signing
machine and the offline recovery key separate from the servers. Store the
recovery key on independent offline media when initializing a fleet. Muster
can check its public recipient but cannot verify custody of the private key.

## Migrate a single-owner fleet

Upgrade all clients and any Cloud verifier first. From the trusted workstation,
review the roles and the groups each service actually needs. Split unrelated
credentials into separate groups before granting access. The unit of encryption
is a whole group. Each machine needs distinct encryption and signing identities.

```sh
muster trust show
muster machine isolate --allow worker=deploy --allow worker=metrics --allow tablet=- --dry-run
muster machine isolate --allow worker=deploy --allow worker=metrics --allow tablet=- --yes
muster member list
muster group list
```

The migration requires an assignment for every peer. It creates one active
member per machine, leaves the local machine as the only administrative machine,
declares the existing groups and encrypts them for the selected readers in a
single recoverable change. It refuses to expand access. The recovery key remains
a reader. Explicit Cloud grants still apply. If publication fails, run
`muster sync --push` before relying on the change elsewhere.

The signed top-level field `explicit_readers = true` restricts undeclared
groups to active administrators, recovery and explicit Cloud grants. Without
this field every enrolled machine is a default reader. Older clients refuse
the new field, including when checking history. With mixed versions use
`--current-groups-only` for the initial migration and explicitly declare
each group **before** adding secrets until all clients are upgraded.

For an existing team, assign a dedicated non-admin member to each server.
After upgrading, set the field at the top of `muster.toml` and run
`muster trust resign`. Review `muster group rekey GROUP --dry-run` and
apply the rekey for each existing group whose recipients differ. Changing a
policy alone leaves previously encrypted data readable. Review every
`reader_drift` warning. Use `muster group grant` for later grants.

## Time-limited use

For interactive work, `muster connection add SERVICE --temporary` accepts an
OAuth access token only if the provider declares a lifetime of 1–3600 seconds.
Muster omits the offline_access scope and discards any refresh token before
storing the encrypted connection locally. After expiry a new authorization is
required. The option applies to that authorization only. An earlier grant
remains subject to the provider's revocation rules. Keep long-running workloads
on provider-managed workload identities when available. Agent leases control
Muster operations and cannot shorten a provider credential's lifetime.

## Notice access changes

On an independent trusted Linux desktop, place the following in
`$XDG_STATE_HOME/muster/security-alerts.toml` (default state directory
`~/.local/state/muster`, file mode 0600).

```toml
destination = "desktop"
```

Run a sync to establish the baseline and schedule regular syncs on that machine.
Desktop delivery uses /usr/bin/notify-send and the user's notification session.
Alternatively use `destination = "webhook"` for JSON or `"ntfy"` for text,
plus `url = "https://notify.example.org/muster"` and optionally
`bearer_token_env = "MUSTER_ALERT_AUTH"`. Provide that environment variable
through the local service manager. Keep credentials out of URLs and Git.

The observer compares accepted pins during locked fleet commands. It reports
the final epoch and net governance changes, without secret values, member
names or vault references. Offline intervals can hide intermediate changes.
Delivery retries on later commands after a minute. A stolen host can silence
its own alerts, so use a separate observer. This cannot detect a theft by itself.

## Revoke a lost server

On a trusted admin machine, preview `muster revoke worker --dry-run --yes`
and confirm with `muster revoke worker --yes`. Check the accepted state and
publication. Revoke the server's external sessions and repository access too.
Replace every exposed value at its issuer, including values removed from the
current vault that the server could previously read. Update the vault and
redeploy affected consumers. A new ciphertext cannot invalidate an old API key.

### Optional managed rotation

Configure this **before** revocation on the admin machine that will run it.
Use a private state directory (0700) outside Git and a local `rotation.toml`
(0600). Use a trusted AWS CLI v2, profile and credential source outside the
fleet's managed files, with CLI history disabled. Grant only DescribeSecret,
RotateSecret and GetSecretValue for the listed Secrets Manager resources,
plus kms:Decrypt if required. The example uses synthetic identifiers.

```toml
config_dir = "/home/operator/.config/muster"

[aws]
executable = "/usr/local/bin/aws"
profile = "incident-response"

[secrets]
"native://deploy/service" = "arn:aws:secretsmanager:us-east-1:000000000000:secret:service-AbCd12"
```

Each full ARN maps to one native reference. AWS must already manage rotation.
A machine revocation queues only mapped, exposed values. The admin machine
checks the accepted signed chain, publication when a remote exists, current
readers and its authority before contacting AWS. A normal sync or push retries
pending jobs. Pull-only sync and dry runs never start a rotation. The request
identifier survives retries. Muster copies the entire SecretString, including
JSON, only for the requested version marked AWSCURRENT. A superseded version,
binary secret, changed mapping or unavailable provider requires investigation.
Monitor rotation_pending, rotation_unavailable and rotation_not_queued.
Unmapped credentials and other providers still require issuer-side replacement.
