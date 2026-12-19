# Muster updates itself only on request or by a machine-local opt-in

Muster keeps configuration, secrets and skills current on every machine
(`muster schedule`, [ADR 0004](0004-skill-auto-update.md)), but its own binary
went stale: the only way to update it was to run `install.sh` again by hand on
each machine, and that failed with "Text file busy" while `muster mcp` was
running.

## Decision

`muster self update` installs the latest release, or the one named with
`--version`. `--check` only reports. `muster schedule enable --self-update`
makes each scheduled run update first and then start the sync with the new
binary.

- **No startup check.** Muster promises no background update checks and network
  traffic only when the user triggers it ([network](../security/network.md)).
  So no command looks for updates when it starts, and nothing updates by
  default.
- **Machine-local opt-in.** The unattended path is a flag in this machine's
  scheduler files, set by the person on that machine. It is not a `muster.toml`
  or fleet-state field, so an admin cannot turn it on for other people's
  machines. The same rule applies to agent binaries, which Muster never changes
  unattended without consent. The MCP server and the web panel cannot run or
  enable it.
- **Never stops the sync.** A failed update is recorded in
  `self-update-status.json` and shown by `muster status` and
  `muster schedule status`; the sync runs anyway.
- **No silent downgrade.** Without `--version`, Muster never installs a version
  lower than the running one.
- **A binary that does not start is never installed.** The new file is written
  next to the running one, must print `muster <version>` for `--version`, and
  then replaces it with a rename. The rename works while other `muster`
  processes run.

## Trust

The same as `install.sh`: HTTPS to the release origin and the `SHA256SUMS` file
of that release. The checksum detects a corrupted or swapped tarball, not a
compromised release, and there is no signature or attestation check. Adding one
needs its own decision.

## Consequences

- Machines with `--self-update` follow the latest release without a person in
  the loop, which places the release process in the trust path of those
  machines. People who want to review each release leave the flag off and run
  `muster self update` when they choose.
- Binaries installed by Homebrew or Nix, or in directories the user cannot
  write, are refused with instructions; their owner updates them.

## Amendment — remote machines are updated before an SSH sync

A config written with a newer Muster can use fields an older one rejects
(`deny_unknown_fields`), and a machine that is only ever synced from another
one over SSH (`muster sync` fleet propagation, `muster machine sync`,
`muster machine add`) has no scheduler of its own to run `self update`. So
before syncing a remote machine, Muster reads its `muster --version`; when it
is older than the local binary, it runs `muster self update` there first. When
the version cannot be compared and the remote sync fails with
`invalid_config`, it updates once and retries the sync. A failed update (no
network, a package-manager install, a read-only directory) is a warning and
the sync still runs. The update uses the same release origin and checksum
check as a local `self update`, and never downgrades.

This does not break the machine-local rule above: no `muster.toml` or fleet
state field turns it on. It only happens over SSH access the operator already
has to that host, the same access that runs `muster sync` there.

