# Releasing Muster

Nobody needs to do anything to release Muster. A merge to `main` that changes
what ships produces a new release on its own, and the installer serves it only
after the release has been installed and run on Linux and macOS.

## How a release happens

`.github/workflows/release.yml` runs these jobs in order:

1. **plan.** CI finished on a push to `main`, so the release workflow starts.
   It takes the current tip of `main` and goes on only if CI passed there.
   `scripts/release/next-version.sh` picks the version. It skips the release
   when nothing under `src/`, `assets/` (embedded in the binary),
   `Cargo.toml`, `Cargo.lock`, `.cargo/`, `crates/muster-alloc/`, `build.rs` or `install.sh` changed since the latest release, so a docs-only merge
   publishes nothing. "Latest release" means the one GitHub marks as latest,
   which is the one the installer serves (see
   [the prerelease gate](#the-prerelease-gate)).
2. **build.** Each target is built with that version. Before building,
   `scripts/release/set-version.sh` writes the version into `Cargo.toml` and
   `Cargo.lock` in the runner's copy only. Nothing is committed.
3. **smoke.** Each tarball is unpacked and `muster --version` must print
   exactly `muster <version>` with an empty stderr. The static Linux builds
   also run in `debian:11-slim` and `alpine:3.20` containers.
4. **publish.** A GitHub prerelease is created with the tarballs,
   `SHA256SUMS`, `DEPENDENCY-INVENTORY.txt`, a build provenance attestation and
   generated release notes. Publishing creates the tag `v<version>` at the
   tested commit.
5. **verify.** `install.sh` from that commit installs the exact new tag on
   Linux (x86_64 and aarch64, plus Alpine) and macOS (Apple silicon and
   Intel), then checks `muster --version`.
6. **promote.** The prerelease becomes the latest release. From then on
   `install.sh` without `MUSTER_VERSION` installs it.

Two releases never run at the same time, and a running release is never
cancelled. Every run releases the current tip of `main`, and only once CI has
passed on that commit. When several merges land close together, or CI is
rerun on an older commit, whichever run starts releases the tip, so old code
is never published and the newest commit is never dropped. If CI fails on the
tip, nothing is released until a later merge passes CI.

### Version numbers

`Cargo.toml` holds the base version `MAJOR.MINOR.0`. Each release takes the
highest existing tag `vMAJOR.MINOR.N` and adds one to the patch number, or uses
`MAJOR.MINOR.0` when no tag for that minor version exists yet. The patch number
lives only in the tags, so releases never need a commit to `main`.

### Targets

| Target | Built on | Notes |
| --- | --- | --- |
| `x86_64-unknown-linux-musl` | `ubuntu-latest` | Static. `install.sh` installs it on Linux. |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` | Static. |
| `x86_64-apple-darwin` | `macos-15-intel` | |
| `aarch64-apple-darwin` | `macos-latest` | |
| `x86_64-unknown-linux-gnu` | `ubuntu-latest` | Needs glibc. Kept for installers older than v0.2.0. |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` | Needs glibc. Kept for installers older than v0.2.0. |

The musl builds compile natively on each architecture with the `musl-tools`
package (`musl-gcc` compiles the C code in `ring` and jemalloc). No
cross-compiler or container is involved.

Only the musl builds use jemalloc (`crates/muster-alloc`): musl's own allocator
is slow, above all with several threads. Every block is wiped when it is freed,
so jemalloc keeps no old copies of secrets, and `muster mcp` and `muster ui`
give freed memory back at once. The glibc and macOS builds keep the system
allocator. On arm64 jemalloc is built for 64K pages (`.cargo/config.toml`),
which also runs on 4K and 16K kernels; without that setting the binary aborts
on kernels with larger pages than the build machine.
`scripts/release/smoke-test.sh` checks all of this except the wiping, which the
build job checks with the tests of `crates/muster-alloc`.

## Bump the minor or major version

Edit `version` under `[package]` in `Cargo.toml`, for example `0.2.0` to
`0.3.0`, and update the `muster` entry in `Cargo.lock` in the same pull request
(`scripts/release/set-version.sh 0.3.0` does both). After the merge, the next
release is `v0.3.0` and the following ones are `v0.3.1`, `v0.3.2` and so on.
This is optional; without it, releases keep increasing the patch number.

The version in `Cargo.toml` can never be lower than an existing tag:
`next-version.sh` fails instead of publishing a version that would replace a
newer one as the latest.

## Release by hand

- **Run now:** Actions, Release, "Run workflow" on `main`. It follows the same
  rules, including the skip when nothing shipped changed. On another branch it
  only builds and smoke-tests.
- **Choose the version:** push a tag `vMAJOR.MINOR.PATCH` (for example
  `git tag v0.2.9 && git push origin v0.2.9`). The release uses the tag's
  version and commit. Pick a version higher than every existing tag.

## The prerelease gate

A release stays a prerelease until the verify job installs it. GitHub's
`releases/latest`, and so `install.sh` without `MUSTER_VERSION`, ignores
prereleases. If verify fails, users keep getting the previous good release.
The failed version keeps its tag and stays a prerelease. The next merge to
`main` tries again with the next patch number: the skip rule compares against
the latest release, not the failed one, so a fix that only touches the
workflow still produces a release. Anyone can still install a prerelease on purpose
with `MUSTER_VERSION=v<version>`.

## Where failures show up

When any job fails, outside of a pull request dry run, the workflow opens an
issue titled **Release pipeline failed** with the run link and the failed
jobs. Later failures add a comment to the same issue instead of opening new
ones. The next successful release comments on the issue and closes it.

Pull requests from branches of this repository that touch release files (`release.yml`, `install.sh`,
`scripts/release/`, their tests, `Cargo.toml`, `Cargo.lock`, `.cargo/`, `crates/muster-alloc/`) run plan, build
and smoke as a dry run. A dry run never publishes and never opens an issue;
its result shows up only in the pull request checks. Pull requests from forks
get no dry run, the same as CI.

## Check the latest release

```sh
gh release view --repo oliveralerubio/muster --json tagName,isPrerelease
```

Without a tag, `gh release view` shows the release the installer serves, which
always has `isPrerelease: false`. To check one version, add its tag, for
example `gh release view v0.2.0 --repo oliveralerubio/muster --json
tagName,isPrerelease`. `true` there means it failed verify.
`gh release list --repo oliveralerubio/muster` shows all releases, newest
first.
