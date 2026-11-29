#!/usr/bin/env bash
# Set the version of the muster package in the working copy.
#
# Usage: scripts/release/set-version.sh <MAJOR.MINOR.PATCH>
#
# Rewrites the `[package]` version in Cargo.toml and the version of the
# `muster` package entry in Cargo.lock, so `cargo build --locked` still passes
# and the binary reports the released version. It changes files only; it never
# commits. The release workflow runs it before building.
set -euo pipefail

die() {
    printf 'set-version: error: %s\n' "$*" >&2
    exit 1
}

[ "$#" -eq 1 ] || die "usage: set-version.sh <MAJOR.MINOR.PATCH>"
version="${1#v}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "'$1' is not MAJOR.MINOR.PATCH"

root="$(git rev-parse --show-toplevel 2>/dev/null)" || root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
[ -f Cargo.toml ] || die "Cargo.toml not found in $root"
[ -f Cargo.lock ] || die "Cargo.lock not found in $root"

rewrite() { # file awk-program
    local tmp
    tmp="$(mktemp "$1.XXXXXX")"
    if ! awk -v v="$version" "$2" "$1" >"$tmp"; then
        rm -f "$tmp"
        die "could not find the muster version in $1"
    fi
    # Copy the content back instead of moving the file, to keep its mode.
    cat "$tmp" >"$1"
    rm -f "$tmp"
}

# Cargo.toml: the first `version =` line inside [package].
rewrite Cargo.toml '
    /^\[/ { in_pkg = ($0 == "[package]") }
    in_pkg && !done && /^version[[:space:]]*=/ { print "version = \"" v "\""; done = 1; next }
    { print }
    END { if (!done) exit 1 }
'

# Cargo.lock: the version line right after `name = "muster"` in a [[package]].
rewrite Cargo.lock '
    /^\[\[package\]\]/ { in_muster = 0 }
    $0 == "name = \"muster\"" { in_muster = 1; print; next }
    in_muster && !done && /^version = / { print "version = \"" v "\""; done = 1; in_muster = 0; next }
    { print }
    END { if (!done) exit 1 }
'

printf 'set-version: muster is now %s in Cargo.toml and Cargo.lock\n' "$version" >&2
