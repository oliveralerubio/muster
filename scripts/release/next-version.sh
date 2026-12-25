#!/usr/bin/env bash
# Print the version the next automatic release should carry.
#
# Usage: scripts/release/next-version.sh
#
# Run it inside a clone of the repository. It reads tags from the local clone
# only (no network), so fetch tags first (`actions/checkout` with
# `fetch-depth: 0` does).
#
# The base version is the `[package]` version in Cargo.toml, written as
# MAJOR.MINOR.0. The next version is the highest existing tag vMAJOR.MINOR.N
# plus one patch, or MAJOR.MINOR.0 when no tag for that MAJOR.MINOR exists.
#
# Output contract:
#   - A release is due: prints the version (no "v" prefix, e.g. 0.2.3) on
#     stdout and exits 0.
#   - Skip signal: prints NOTHING on stdout, prints a line starting with
#     "skip:" on stderr and exits 0. This happens when no file that ends up in
#     the binary or the installer (src/, assets/ which the binary embeds,
#     Cargo.toml, Cargo.lock, .cargo/, crates/muster-alloc/, build.rs, install.sh)
#     changed since the last release.
#   - Any error (no Cargo.toml version, a tag newer than the computed version)
#     exits non-zero with a message on stderr.
#
# "The last release" is the tag in NEXT_VERSION_SINCE when set (the workflow
# passes the latest promoted release, so a release that failed its checks and
# stayed a prerelease does not block the next one). NEXT_VERSION_SINCE set to
# an empty string means no release was ever promoted, so nothing is skipped.
# When NEXT_VERSION_SINCE is unset, it is the newest tag reachable from HEAD.
set -euo pipefail

die() {
    printf 'next-version: error: %s\n' "$*" >&2
    exit 1
}

root="$(git rev-parse --show-toplevel 2>/dev/null)" || die "not inside a git repository"
cd "$root"

# Read the version from the [package] table only.
base="$(awk '
    /^\[/ { in_pkg = ($0 == "[package]") ; next }
    in_pkg && /^version[[:space:]]*=/ {
        sub(/^version[[:space:]]*=[[:space:]]*"/, ""); sub(/".*$/, ""); print; exit
    }
' Cargo.toml)"
[[ "$base" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] ||
    die "Cargo.toml [package] version '$base' is not MAJOR.MINOR.PATCH"
major="${BASH_REMATCH[1]}"
minor="${BASH_REMATCH[2]}"

# Skip when nothing that ships changed since the last release.
shipped=(src assets Cargo.toml Cargo.lock .cargo crates/muster-alloc build.rs install.sh)
if [ -n "${NEXT_VERSION_SINCE+set}" ]; then
    last_tag="$NEXT_VERSION_SINCE"
    if [ -n "$last_tag" ] && ! git rev-parse -q --verify "refs/tags/$last_tag" >/dev/null; then
        die "NEXT_VERSION_SINCE=$last_tag is not a tag in this clone"
    fi
else
    last_tag="$(git describe --tags --abbrev=0 --match 'v[0-9]*' HEAD 2>/dev/null || true)"
fi
if [ -n "$last_tag" ] && [ -z "$(git diff --name-only "$last_tag" HEAD -- "${shipped[@]}")" ]; then
    printf 'skip: nothing under src/, assets/, Cargo.toml, Cargo.lock, .cargo/, crates/muster-alloc/, build.rs or install.sh changed since %s\n' "$last_tag" >&2
    exit 0
fi

# Highest patch among tags vMAJOR.MINOR.N (exact numeric form only).
patch=-1
while IFS= read -r tag; do
    if [[ "$tag" =~ ^v${major}\.${minor}\.([0-9]+)$ ]]; then
        n=$((10#${BASH_REMATCH[1]}))
        [ "$n" -gt "$patch" ] && patch="$n"
    fi
done < <(git tag --list "v${major}.${minor}.*")
next="${major}.${minor}.$((patch + 1))"

# Refuse to go backwards: a release lower than an existing tag would be
# promoted to "latest" and downgrade every installer.
highest="$(git tag --list 'v[0-9]*' | sed -n 's/^v\([0-9]*\.[0-9]*\.[0-9]*\)$/\1/p' | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)"
if [ -n "$highest" ] && [ "$highest" != "$next" ] &&
    [ "$(printf '%s\n%s\n' "$highest" "$next" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)" = "$highest" ]; then
    die "tag v$highest is newer than the computed version $next; raise the version in Cargo.toml"
fi

printf '%s\n' "$next"
