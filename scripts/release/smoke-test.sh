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
# those builds must be static, and when such a build runs on musl's slow
# allocator or, on arm64, does not support 64K pages.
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

# check_allocator: a static build uses jemalloc, which describes itself on
# stderr when asked. The build machine has 4K pages, so an arm64 binary that
# aborts on 16K and 64K kernels would pass every other check here.
check_allocator() {
    local page
    _RJEM_MALLOC_CONF=stats_print:true "$bin" --version >/dev/null 2>"$work/err" ||
        die "allocator: exit $? (stderr: $(cat "$work/err"))"
    page="$(sed -n 's/^Page size: \([0-9]*\)$/\1/p' "$work/err")"
    [ -n "$page" ] || die "allocator: the static build does not use jemalloc"
    case "$(uname -m)" in
        aarch64 | arm64)
            [ "$page" -eq 65536 ] ||
                die "allocator: built for $page-byte pages, so it cannot start on arm64 kernels with 64K pages"
            ;;
    esac
    printf 'ok   - allocator: jemalloc, pages up to %s bytes\n' "$page"

    # A server that keeps freed memory would hold 200 MB per agent session.
    HOME="$work" _RJEM_MALLOC_CONF=stats_print:true "$bin" mcp </dev/null >/dev/null 2>"$work/err" ||
        die "mcp: exit $? (stderr: $(cat "$work/err"))"
    grep -q 'arenas.dirty_decay_ms: 0)' "$work/err" ||
        die "allocator: muster mcp does not give freed memory back at once"
    printf 'ok   - allocator: muster mcp gives freed memory back\n'
}

check_version "native --version" "$bin" --version

if [ "$#" -gt 0 ]; then
    check_allocator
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
