# Installation and pinned agent CLIs

## Install script options

The POSIX shell installer ([`install.sh`](../../install.sh)) is tested in CI, and every release is installed with it on Linux and macOS before it becomes the latest one. It detects your OS and architecture (Linux and macOS, `x86_64` and `aarch64`), downloads `SHA256SUMS` and the release tarball, verifies the tarball's SHA-256 checksum, and installs the binary to `~/.local/bin`, adding that directory to your shell profile (`~/.bashrc` and `~/.profile`, `~/.zshrc`, fish `conf.d`, or `~/.profile`) when it is not on `PATH`. On Linux it installs the static build, which has no glibc requirement; for releases that have no static build (v0.1.0) it installs the glibc build. It renames the new binary over the old one, so running the same command again upgrades Muster even while `muster` is running.

See [releasing](../guides/releasing.md) for how releases are built and published.

Override defaults with optional environment variables:

- `MUSTER_VERSION`: release tag to install, e.g. `v0.1.0` or `0.1.0` (default: latest published release).
- `MUSTER_INSTALL_DIR`: directory where the executable will be placed (default: `~/.local/bin`).
- `MUSTER_REPO`: GitHub repository to download from (default: `oliveralerubio/muster`).
- `MUSTER_RELEASE_URL`: base URL serving `SHA256SUMS` and the tarballs of the release (default: the GitHub release of the tag).
- `MUSTER_INVITE`: invite from `muster hub invite`; the installer joins that fleet.
- `MUSTER_NO_SETUP=1`: only install the binary (no `git` install, no `muster start` or `join`).
- `MUSTER_NO_MODIFY_PATH=1`: never edit shell profiles; print the `export PATH=...` line instead.

After installing, the script sets the machine up unless `MUSTER_NO_SETUP=1`:

- `MUSTER_INVITE=<invite>` (or `sh -s -- join <invite>`): installs `git` if missing and runs `muster join` with the invite in its environment, so it never appears in a process list.
- No arguments, no Muster config yet: installs `git` if missing and runs `muster start` (see [add your next machine with one line](../guides/add-a-machine.md)).
- No arguments, a config already exists: nothing else; it suggests `muster hub invite`.

A release older than the script (one without `muster hub invite`) is installed as before: the script prints the manual first step, or refuses an invite until the new release is out.

`git` is installed with `apk`, `apt-get` (without refreshing package lists unless the install fails), `dnf`, `yum`, `pacman`, `zypper` or `brew`, as root or through `sudo -n`. When none of that works the installer stops and asks you to install `git`.

## Build from source with Cargo

```sh
git clone https://github.com/oliveralerubio/muster
cd muster
cargo install --path .
```

Requires a Rust toolchain and Git. You get a single executable, with no interpreter or runtime to install, dynamically linked against your system libraries (glibc on GNU/Linux), like any standard Rust build.

## Pinned agent CLIs

After enrollment is approved, `muster sync --yes` installs agent CLIs pinned in `muster.lock` into `~/.local/bin`, alongside configuration, secrets and verified skills. Make sure that directory is on `PATH`. Preview with `muster plan` or `muster sync --dry-run`; neither downloads artifacts. Pins are written by a person, not resolved automatically from release feeds:

```toml
[agents.claude]
version = "1.2.3"

[agents.claude.artifacts.linux-x86_64]
url = "https://example.com/claude-1.2.3-linux-x86_64"
sha256 = "<64 hexadecimal characters from the trusted release>"
```

Artifact keys follow the machine platform reported by Muster (for example, `linux-x86_64` or `macos-aarch64`). Legacy pins with `url` and `sha256` directly under `[agents.claude]` still work. No artifact for this platform means a warning, not an attempted install. You can also use `muster agents install [--agent claude]` without applying configuration.

Interactive sync asks before installing a new pinned version and shows the old and new versions, URL and checksum. Without a terminal and without `--yes`, sync never changes agent binaries, even previously approved ones: it applies the rest and records approval needed. New hooks or MCP servers still refuse unattended sync as before. A failed download or checksum keeps the previous binary, lets the rest of sync continue and returns a partial-failure exit code (1). Check `muster status` for versions, skipped skills and pending approvals. Rollback restores managed files only; it never downgrades agent binaries.

Agent installs keep an installed CLI newer than its `muster.lock` pin and warn `agent_newer_than_pin`; bump the pin to match. Status reports `kept_newer` and a note, and treats that agent as converged when its platform artifact is available.
