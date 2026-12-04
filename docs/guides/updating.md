# Updating Muster

Muster updates its own binary only when you ask it to: with `muster self update`,
or with a schedule you enable on that machine. It never checks for updates on its
own. [ADR 0006](../adr/0006-self-update.md) explains why.

## Commands

```sh
muster self update --check            # show the current and latest version; change nothing
muster self update                    # install the latest release for this machine
muster self update --version 0.3.0    # install exactly this release (v0.3.0 also works)
```

`muster self update` downloads the release's `SHA256SUMS` file, picks the tarball
for this machine, downloads it, checks its SHA-256 against `SHA256SUMS`, unpacks
only the `muster` file, runs `muster --version` on the new file, and then renames
it over the running executable. The rename works while other `muster` processes
run, such as `muster mcp` sessions held open by agents or `muster ui`. They keep
the old version until they restart.

On Linux it installs the static `-unknown-linux-musl` build when the release has
one, and the `-unknown-linux-gnu` build otherwise. On macOS it installs the
`-apple-darwin` build for your CPU.

Two updates of the same file run one after the other. Each compares the release
with the version installed on disk, so the second never undoes the first.

Plain `muster self update` never installs a version older than the one installed.
When you already have the latest release, it reports `updated: false` and exits 0.

`--dry-run` downloads and verifies the release but does not replace anything.
`--format json` returns `current`, `latest`, `target_version`,
`update_available`, `updated`, `asset`, `sha256`, `path`, `check` and `dry_run`.

## Going back to an older version

Name the release you want:

```sh
muster self update --version 0.2.0
```

`--version` installs that exact release even when it is older. Your config repo
and state do not change, but an older Muster may not understand settings or
commands that a newer one added.

## Where Muster refuses to update itself

- The binary is in a directory you cannot write, or that has no write
  permission set. Reinstall with `install.sh` into a directory you own
  (`MUSTER_INSTALL_DIR`, default `~/.local/bin`), or ask whoever installed it
  there to update it.
- The path belongs to a package manager (it contains `/Cellar/`, `/homebrew/` or
  `/nix/store/`). Update Muster with that package manager instead.

In both cases nothing is downloaded or changed.

## Unattended updates

```sh
muster schedule enable --self-update
```

This adds a self-update step to the scheduled sync on this machine (systemd user
timer on Linux, launchd agent on macOS). Each scheduled run first runs
`muster self update`, then starts `muster sync` as a new process, so the sync
runs with the new binary when an update happened. A failed update (offline,
missing release, checksum mismatch) never stops the sync.

The setting lives in this machine's scheduler files only. It is not in
`muster.toml`, so no admin can turn it on for someone else's machine, and the
web panel cannot turn it on either. `muster schedule enable` without
`--self-update` schedules the sync alone, as before. Run it again without the
flag to turn self-update off.

`muster schedule status` reports `self_update` (on or off) and
`last_self_update`. `muster status` reports `self_update`. Both read the same
record of the last real run: its time, the result (`updated`, `current` or
`error`), the version, and the error message when it failed. `--check` and
`--dry-run` are not recorded.

## What is verified, and what is not

Muster trusts the same things `install.sh` trusts: HTTPS to
`https://github.com/oliveralerubio/muster` and the `SHA256SUMS` file published
with that release. The checksum proves that the tarball is the one listed in
`SHA256SUMS`. It does not prove who published the release: someone who can
publish releases in that repository, or who controls the HTTPS connection, can
publish a matching tarball and `SHA256SUMS`. Muster does not check signatures or
build attestations.

Running `--version` on the new binary proves that it starts on this machine and
reports the expected version. It is not a security check.

## Tests

`MUSTER_RELEASE_BASE_URL` replaces the release origin for tests. It accepts a
`file://` directory laid out like GitHub's download URLs
(`releases/latest/download/` and `releases/download/<tag>/`) or an `http://` URL
whose host is a numeric loopback address such as `127.0.0.1`. Muster rejects
any other value before it starts a download.

## Agent format changes without updating Muster

When an agent moves or renames its configuration, the fix ships as signed
adapter definitions, not as a new binary ([ADR 0009](../adr/0009-signed-adapter-definitions.md)).
`muster sync` picks them up at most once a day; you can also ask for them:

```sh
muster agents definitions            # serial in use, tested versions, layout chosen per agent
muster agents definitions update     # download and verify the latest definitions now
```

Muster reads each agent's `--version` and writes the layout that version
expects. `muster doctor` warns `agent_version_untested` when an installed agent
is newer (or older) than the versions the definitions were tested with.
Downloaded definitions are used only with a valid signature from a key built
into Muster and a serial higher than the one in use.
`MUSTER_ADAPTER_DEFINITIONS_UPDATE=off` stops `muster sync` from checking.
