#!/usr/bin/env bash
# Check that a built muster binary runs and reports the expected version.
#
# Usage: scripts/release/smoke-test.sh <tarball-or-binary> <version> [image ...]
#
# Extracts the tarball (or takes the binary as is) and asserts that
# `muster --version` prints exactly "muster <version>", exits 0 and writes
# nothing to stderr. With container images (for example debian:11-slim
# alpine:3.20) it also runs the binary inside each image with Docker, both
# `--version` and `--format json schema`. On Linux it also fails when the
# binary needs a dynamic loader while a container image was given, because
# those builds must be static.
set -euo pipefail

die() {
    printf 'smoke-test: FAIL: %s\n' "$*" >&2
    exit 1
}

[ "$#" -ge 2 ] || die "usage: smoke-test.sh <tarball-or-binary> <version> [image ...]"
input="$1"
version="${2#v}"
shift 2

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

case "$input" in
    *.tar.gz)
        tar -xzf "$input" -C "$work"
        bin="$work/muster"
        [ -f "$bin" ] || die "$input does not contain a muster binary"
        ;;
    *)
        bin="$work/muster"
        cp "$input" "$bin"
        ;;
esac
chmod +x "$bin"

expected="muster $version"

# check <label> <command...>: exit 0, stdout == $expected, empty stderr.
check_version() {
    local label="$1" status out err
    shift
    set +e
    "$@" >"$work/out" 2>"$work/err"
    status=$?
    set -e
    out="$(cat "$work/out")"
    err="$(cat "$work/err")"
    [ "$status" -eq 0 ] || die "$label: exit $status (stderr: $err)"
    [ "$out" = "$expected" ] || die "$label: printed '$out', expected '$expected'"
    [ ! -s "$work/err" ] || die "$label: stderr is not empty: $err"
    printf 'ok   - %s: %s\n' "$label" "$out"
}

check_exit() {
    local label="$1" status
    shift
    set +e
    "$@" >"$work/out" 2>"$work/err"
    status=$?
    set -e
    [ "$status" -eq 0 ] || die "$label: exit $status (stderr: $(cat "$work/err"))"
    printf 'ok   - %s: exit 0\n' "$label"
}

check_version "native --version" "$bin" --version

if [ "$#" -gt 0 ]; then
    if command -v readelf >/dev/null 2>&1; then
        if readelf -l "$bin" | grep -q 'Requesting program interpreter'; then
            die "the binary is dynamically linked (it requests a program interpreter)"
        fi
        printf 'ok   - static: no program interpreter\n'
    fi
    for image in "$@"; do
        # Pull first, with retries: a pull writes progress to stderr, which
        # must not count as output of muster.
        for attempt in 1 2 3; do
            docker pull -q "$image" >/dev/null && break
            [ "$attempt" = 3 ] && die "cannot pull $image"
            sleep $((attempt * 5))
        done
        check_version "$image --version" \
            docker run --rm --pull=never -v "$bin:/muster:ro" "$image" /muster --version
        check_exit "$image --format json schema" \
            docker run --rm --pull=never -v "$bin:/muster:ro" "$image" /muster --format json schema
    done
fi
