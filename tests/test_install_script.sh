#!/usr/bin/env bash
# Test suite for install.sh.
#
# Runs without network access: curl/wget/uname are mocked in a fake PATH that
# serves fixture release assets from a local directory.
#
# Usage: bash tests/test_install_script.sh
set -euo pipefail

# Hermetic even with ambient MUSTER_* in the environment.
unset MUSTER_VERSION MUSTER_INSTALL_DIR MUSTER_REPO MUSTER_INSTALL_SKIP_MAIN MUSTER_CONFIG \
    MUSTER_RELEASE_URL MUSTER_INVITE MUSTER_NO_SETUP MUSTER_NO_MODIFY_PATH XDG_CONFIG_HOME ZDOTDIR

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_SH="$REPO_ROOT/install.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAKE_BIN="$WORK/bin"
FIXTURE="$WORK/fixture"
mkdir -p "$FAKE_BIN" "$FIXTURE"

PASS=0
FAIL=0

ok() {
    PASS=$((PASS + 1))
    printf 'ok   - %s\n' "$1"
}

ko() {
    FAIL=$((FAIL + 1))
    printf 'FAIL - %s\n' "$1" >&2
}

assert_eq() { # description actual expected
    if [ "$2" = "$3" ]; then
        ok "$1"
    else
        ko "$1 (expected: $3, got: $2)"
    fi
}

assert_contains() { # description haystack needle
    case "$2" in
        *"$3"*) ok "$1" ;;
        *) ko "$1 (output does not contain: $3)" ;;
    esac
}

hash_of() { # sha-256 of $1, portable
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

# ---------------------------------------------------------------- fixtures --

# Release fixtures, one directory per tag, like GitHub's download URLs:
#   v0.1.0: gnu and darwin builds only (the real v0.1.0 has no musl build)
#   v0.2.0: gnu, musl and darwin builds
make_release() { # tag target...
    local tag="$1" target staging
    shift
    mkdir -p "$FIXTURE/$tag"
    for target in "$@"; do
        staging="$WORK/staging-$tag-$target"
        mkdir -p "$staging"
        # Fake but executable "binary" that identifies its release when run.
        # It knows `invite` unless MOCK_OLD_MUSTER=1, and reports any invite
        # it got through the environment.
        printf '#!/bin/sh\ncase "$*" in *--help*) [ "${MOCK_OLD_MUSTER:-0}" != 1 ]; exit ;; esac\necho muster-fixture-%s-%s "$@" ${MUSTER_INVITE:+invite=$MUSTER_INVITE}\n' "$tag" "$target" >"$staging/muster"
        chmod +x "$staging/muster"
        cp "$REPO_ROOT/LICENSE" "$REPO_ROOT/README.md" "$staging/"
        tar -czf "$FIXTURE/$tag/muster-$tag-$target.tar.gz" -C "$staging" muster LICENSE README.md
    done
    # SHA256SUMS with the hashes of the *good* tarballs.
    (
        cd "$FIXTURE/$tag"
        for f in ./*.tar.gz; do
            echo "$(hash_of "$f")  $(basename "$f")"
        done
    ) >"$FIXTURE/$tag/SHA256SUMS"
}

make_release v0.1.0 \
    x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu \
    x86_64-apple-darwin aarch64-apple-darwin
make_release v0.2.0 \
    x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu \
    x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
    x86_64-apple-darwin aarch64-apple-darwin

# ------------------------------------------------------------------- mocks --

cat >"$FAKE_BIN/curl" <<'MOCK'
#!/usr/bin/env bash
# mock curl backed by $MOCK_FIXTURE; logs every URL to $MOCK_LOG
set -u
url=""
out="/dev/null"
mode=""
args=("$@")
for i in "${!args[@]}"; do
    case "${args[$i]}" in
        http*) url="${args[$i]}" ;;
        -o) out="${args[$((i + 1))]}" ;;
        -w) mode="effective-url" ;;
    esac
done
: "${MOCK_FIXTURE:?}"; : "${MOCK_LOG:?}"
echo "$url" >>"$MOCK_LOG"
case "$url" in
    */releases/latest)
        if [ "$mode" = "effective-url" ]; then
            printf '%s' "https://github.com/oliveralerubio/muster/releases/tag/${MOCK_LATEST:-v0.1.0}"
        fi
        ;;
    */releases/download/*)
        file="$MOCK_FIXTURE/${url#*/releases/download/}"
        [ -f "$file" ] || { printf 'curl: (22) 404 Not Found: %s\n' "$url" >&2; exit 22; }
        if [ "${MOCK_CORRUPT:-0}" = "1" ] && [[ "$file" == *.tar.gz ]]; then
            { cat "$file"; printf 'CORRUPTION'; } >"$out"
        else
            cp "$file" "$out"
        fi
        ;;
    *)
        printf 'mock curl: unexpected url: %s\n' "$url" >&2
        exit 22
        ;;
esac
exit 0
MOCK
chmod +x "$FAKE_BIN/curl"

cat >"$FAKE_BIN/wget" <<'MOCK'
#!/usr/bin/env bash
# mock wget backed by $MOCK_FIXTURE; logs every URL to $MOCK_LOG
set -u
url=""
out="/dev/null"
args=("$@")
for i in "${!args[@]}"; do
    case "${args[$i]}" in
        http*) url="${args[$i]}" ;;
        -O) out="${args[$((i + 1))]}" ;;
    esac
done
: "${MOCK_FIXTURE:?}"; : "${MOCK_LOG:?}"
echo "$url" >>"$MOCK_LOG"
case "$url" in
    */releases/latest)
        printf '  HTTP/1.1 302 Found\n' >&2
        printf '  Location: https://github.com/oliveralerubio/muster/releases/tag/%s\n' "${MOCK_LATEST:-v0.1.0}" >&2
        ;;
    */releases/download/*)
        file="$MOCK_FIXTURE/${url#*/releases/download/}"
        [ -f "$file" ] || { printf 'wget: server returned error: HTTP/1.1 404 Not Found\n' >&2; exit 8; }
        if [ "${MOCK_CORRUPT:-0}" = "1" ] && [[ "$file" == *.tar.gz ]]; then
            { cat "$file"; printf 'CORRUPTION'; } >"$out"
        else
            cp "$file" "$out"
        fi
        ;;
    *)
        printf 'mock wget: unexpected url: %s\n' "$url" >&2
        exit 8
        ;;
esac
exit 0
MOCK
chmod +x "$FAKE_BIN/wget"

cat >"$FAKE_BIN/uname" <<'MOCK'
#!/usr/bin/env bash
set -u
case "${1:-}" in
    -m) printf '%s\n' "${MOCK_UNAME_M:?}" ;;
    *) printf '%s\n' "${MOCK_UNAME_S:?}" ;;
esac
MOCK
chmod +x "$FAKE_BIN/uname"

# ------------------------------------------------------------------ runner --

# run_install <shell> [extra env as NAME=VALUE...] ; sets $status, $output, $requests.
# Set RUN_INSTALL_PATH to replace the whole PATH given to install.sh, and
# RUN_INSTALL_ARGS to pass arguments. Setup and profile edits are off unless a
# test turns them on (MUSTER_NO_SETUP=0, MUSTER_NO_MODIFY_PATH=0).
run_install() {
    local shell_bin="$1"
    shift
    local path_spec="${RUN_INSTALL_PATH:-$FAKE_BIN:$PATH}"
    local log_file="$WORK/requests.log"
    : >"$log_file"
    set +e
    output="$(
        env PATH="$path_spec" \
            MOCK_FIXTURE="$FIXTURE" MOCK_LOG="$log_file" \
            MOCK_UNAME_S="${MOCK_UNAME_S:-Linux}" MOCK_UNAME_M="${MOCK_UNAME_M:-x86_64}" \
            MUSTER_NO_SETUP=1 MUSTER_NO_MODIFY_PATH=1 \
            "$@" \
            "$shell_bin" "$INSTALL_SH" ${RUN_INSTALL_ARGS:-} 2>&1
    )"
    status=$?
    set -e
    requests="$log_file"
}

# ------------------------------------------------------------------- tests --

echo "# detection logic (source install.sh and call the functions)"

detect_with() { # MOCK_UNAME_S MOCK_UNAME_M -> echoes "os|arch|target"
    (
        export PATH="$FAKE_BIN:$PATH" MOCK_UNAME_S="$1" MOCK_UNAME_M="$2"
        MUSTER_INSTALL_SKIP_MAIN=1 . "$INSTALL_SH"
        printf '%s|%s|%s\n' "$(detect_os)" "$(detect_arch)" "$(resolve_target)"
    )
}

while IFS='|' read -r u m os arch target; do
    actual="$(detect_with "$u" "$m")"
    assert_eq "detect $u/$m -> $target" "$actual" "$os|$arch|$target"
done <<'CASES'
Linux|x86_64|linux|x86_64|x86_64-unknown-linux-gnu
Linux|amd64|linux|x86_64|x86_64-unknown-linux-gnu
Linux|aarch64|linux|aarch64|aarch64-unknown-linux-gnu
Darwin|x86_64|darwin|x86_64|x86_64-apple-darwin
Darwin|arm64|darwin|aarch64|aarch64-apple-darwin
CASES

# Unsupported platforms must fail (run as subprocess so exit() stays contained).
for bad_os in CYGWIN_NT-10.0 MINGW64_NT-10.0 MSYS_NT-10.0 FreeBSD; do
    run_install sh MOCK_UNAME_S="$bad_os" MUSTER_VERSION=0.1.0
    if [ "$status" -ne 0 ]; then
        ok "rejects unsupported OS $bad_os with non-zero exit"
    else
        ko "unsupported OS $bad_os was accepted"
    fi
done
run_install sh MOCK_UNAME_S=CYGWIN_NT-10.0 MUSTER_VERSION=0.1.0
assert_contains "Windows rejection message mentions WSL" "$output" "WSL"

run_install sh MOCK_UNAME_M=mips MUSTER_VERSION=0.1.0
if [ "$status" -ne 0 ]; then
    ok "rejects unsupported architecture with non-zero exit"
else
    ko "unsupported architecture mips was accepted"
fi
assert_contains "architecture rejection message is clear" "$output" "architecture"

echo "# happy path"

dest="$WORK/dest"
run_install sh MOCK_UNAME_S=Darwin MOCK_UNAME_M=arm64 \
    MUSTER_VERSION=0.1.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "install exits 0" "$status" "0"
assert_contains "install output confirms success" "$output" "Installed $dest/muster"
assert_contains "install output gives the first setup command" "$output" "muster start"
assert_contains "install normalizes version without v prefix" "$(cat "$requests")" \
    "https://github.com/oliveralerubio/muster/releases/download/v0.1.0/muster-v0.1.0-aarch64-apple-darwin.tar.gz"
assert_contains "install downloads SHA256SUMS" "$(cat "$requests")" "SHA256SUMS"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "installed binary is the fixture binary and is executable" \
    "$installed_marker" "muster-fixture-v0.1.0-aarch64-apple-darwin"

dest="$WORK/dest2"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "install (Linux, explicit v-tag) exits 0" "$status" "0"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "installed Linux binary works" "$installed_marker" "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu"

echo "# latest version resolution"

dest="$WORK/dest3"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 MUSTER_INSTALL_DIR="$dest"
assert_eq "install without MUSTER_VERSION resolves latest and exits 0" "$status" "0"
assert_contains "latest resolution downloads the v0.1.0 asset" "$(cat "$requests")" \
    "releases/download/v0.1.0/muster-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"

echo "# checksum failure"

dest="$WORK/dest4"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 MOCK_CORRUPT=1 \
    MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
if [ "$status" -ne 0 ]; then
    ok "corrupted tarball aborts with non-zero exit"
else
    ko "corrupted tarball was accepted"
fi
assert_contains "checksum mismatch is reported" "$output" "checksum mismatch"
if [ -e "$dest/muster" ]; then
    ko "binary was installed despite checksum mismatch"
else
    ok "nothing is installed when the checksum fails"
fi

echo "# wget fallback"

# PATH that contains no curl at all: the fake bin dir plus symlinks to the
# system tools install.sh needs, forcing the wget code path.
wget_only="$WORK/bin-wget-only"
mkdir -p "$wget_only"
cp "$FAKE_BIN/wget" "$FAKE_BIN/uname" "$wget_only/"
for tool in sh bash mktemp tar gzip gunzip mkdir cp mv chmod rm sed awk cut tail sha256sum shasum basename cat; do
    src="$(command -v "$tool" 2>/dev/null || true)"
    if [ -n "$src" ]; then
        ln -s "$src" "$wget_only/$tool"
    fi
done

dest="$WORK/dest5"
RUN_INSTALL_PATH="$wget_only" run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "install via wget exits 0" "$status" "0"
assert_contains "wget resolves the latest tag via Location header" "$(cat "$requests")" \
    "releases/download/v0.1.0/muster-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "wget-installed binary works" "$installed_marker" "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu"

echo "# wget latest version resolution"

# Same wget-only PATH, but with MUSTER_VERSION unset: install.sh must resolve
# the latest release through the /releases/latest redirect.
dest="$WORK/dest5b"
RUN_INSTALL_PATH="$wget_only" run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_INSTALL_DIR="$dest"
assert_eq "install via wget without MUSTER_VERSION exits 0" "$status" "0"
assert_contains "wget without MUSTER_VERSION requests /releases/latest" "$(cat "$requests")" \
    "releases/latest"
assert_contains "wget latest resolution downloads the v0.1.0 asset" "$(cat "$requests")" \
    "releases/download/v0.1.0/muster-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
installed_marker="$([[ -e "$dest/muster" ]] && "$dest/muster" 2>/dev/null || true)"
assert_eq "wget latest-installed binary works" "$installed_marker" "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu"

echo "# musl preferred when listed"

dest="$WORK/dest-musl"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "install of a release with musl builds exits 0" "$status" "0"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "musl preferred when listed (x86_64)" "$installed_marker" "muster-fixture-v0.2.0-x86_64-unknown-linux-musl"
assert_contains "output names the musl target" "$output" "x86_64-unknown-linux-musl"
if grep -q 'linux-gnu' "$requests"; then
    ko "the gnu tarball was downloaded although a musl one is listed"
else
    ok "the gnu tarball is not downloaded when a musl one is listed"
fi
assert_eq "SHA256SUMS is downloaded before the tarball" \
    "$(grep -n 'releases/download' "$requests" | head -n 1 | sed 's/.*\///')" "SHA256SUMS"

dest="$WORK/dest-musl-arm"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=aarch64 \
    MUSTER_VERSION=0.2.0 MUSTER_INSTALL_DIR="$dest"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "musl preferred when listed (aarch64)" "$installed_marker" "muster-fixture-v0.2.0-aarch64-unknown-linux-musl"

dest="$WORK/dest-musl-wget"
RUN_INSTALL_PATH="$wget_only" run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "musl preferred when listed (wget)" "$installed_marker" "muster-fixture-v0.2.0-x86_64-unknown-linux-musl"

dest="$WORK/dest-darwin-v2"
run_install sh MOCK_UNAME_S=Darwin MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "macOS ignores Linux builds" "$installed_marker" "muster-fixture-v0.2.0-x86_64-apple-darwin"

echo "# gnu fallback when musl is not listed"

dest="$WORK/dest-gnu"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=aarch64 \
    MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "install of a release without musl builds exits 0" "$status" "0"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "gnu fallback when musl is not listed" "$installed_marker" "muster-fixture-v0.1.0-aarch64-unknown-linux-gnu"
if grep -q 'linux-musl' "$requests"; then
    ko "a musl tarball was requested although SHA256SUMS does not list it"
else
    ok "no musl tarball is requested when SHA256SUMS does not list it"
fi

echo "# reinstall over an existing binary"

dest="$WORK/dest-reinstall"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "reinstall over an existing binary exits 0" "$status" "0"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "reinstall replaces the existing binary" "$installed_marker" "muster-fixture-v0.2.0-x86_64-unknown-linux-musl"
assert_eq "reinstall leaves no temporary file behind" "$(ls -A "$dest")" "muster"

# A real executable that keeps running, published as a release. Copying over
# a running binary fails on Linux with "Text file busy"; install.sh must rename
# the new binary into place instead. A copy of `sleep` does not work
# everywhere: Ubuntu 26.04 ships uutils, whose `sleep` is a multicall binary
# that exits at once when started under another name, so build a sleeper
# when a C compiler is available.
sleep_bin="$(command -v sleep)"
busy_staging="$WORK/staging-busy"
mkdir -p "$busy_staging" "$FIXTURE/v0.1.9"
if command -v cc >/dev/null 2>&1; then
    printf '#include <unistd.h>\nint main(void) { sleep(30); return 0; }\n' >"$WORK/sleeper.c"
    cc -o "$busy_staging/muster" "$WORK/sleeper.c"
else
    cp "$sleep_bin" "$busy_staging/muster"
fi
chmod +x "$busy_staging/muster"
for target in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl; do
    tar -czf "$FIXTURE/v0.1.9/muster-v0.1.9-$target.tar.gz" -C "$busy_staging" muster
done
(
    cd "$FIXTURE/v0.1.9"
    for f in ./*.tar.gz; do
        echo "$(hash_of "$f")  $(basename "$f")"
    done
) >"$FIXTURE/v0.1.9/SHA256SUMS"

dest="$WORK/dest-busy"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.1.9 MUSTER_INSTALL_DIR="$dest"
assert_eq "install of the long-running binary exits 0" "$status" "0"
"$dest/muster" 30 &
busy_pid=$!
# Wait until the kernel runs the binary, so it is really busy.
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ "$(readlink "/proc/$busy_pid/exe" 2>/dev/null || true)" = "$dest/muster" ] && break
    sleep 0.2
done
if [ "$(uname -s)" = Linux ]; then
    if cp "$sleep_bin" "$dest/muster" 2>/dev/null; then
        ko "precondition: copying over the running binary should fail on Linux"
    else
        ok "precondition: copying over the running binary fails (Text file busy)"
    fi
fi
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "reinstall while the old binary runs exits 0" "$status" "0"
installed_marker="$("$dest/muster" 2>/dev/null || true)"
assert_eq "reinstall while running installs the new binary" "$installed_marker" "muster-fixture-v0.2.0-x86_64-unknown-linux-musl"
if kill -0 "$busy_pid" 2>/dev/null; then
    ok "the running old binary keeps running"
else
    ko "the running old binary died during reinstall"
fi
kill "$busy_pid" 2>/dev/null || true
wait "$busy_pid" 2>/dev/null || true

echo "# PATH advice"

dest="$WORK/dest6"
run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
assert_contains "advice to extend PATH is shown when needed" "$output" \
    'export PATH="'"$dest"':$PATH"'

echo "# join from an invitation"

dest="$WORK/dest-join"
home="$WORK/home-join"
mkdir -p "$home"
RUN_INSTALL_ARGS="join mi1.TESTTOKEN" run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" SHELL=/bin/bash \
    MUSTER_NO_SETUP=0 MUSTER_NO_MODIFY_PATH=0
assert_eq "join mode exits with muster join's status" "$status" "0"
assert_contains "join mode runs muster join with the invitation" "$output" \
    "muster-fixture-v0.2.0-x86_64-unknown-linux-musl join invite=mi1.TESTTOKEN"
assert_contains "join mode puts Muster on PATH for new shells" "$(cat "$home/.bashrc")" \
    'export PATH="'"$dest"':$PATH"'
RUN_INSTALL_ARGS="join mi1.TESTTOKEN" run_install sh MOCK_UNAME_S=Linux MOCK_UNAME_M=x86_64 \
    MUSTER_VERSION=v0.2.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" SHELL=/bin/bash \
    MUSTER_NO_SETUP=0 MUSTER_NO_MODIFY_PATH=0
assert_eq "the PATH line is added only once" "$(grep -c "$dest" "$home/.bashrc")" "1"

RUN_INSTALL_ARGS="join" run_install sh MUSTER_VERSION=v0.2.0
assert_eq "join without an invitation fails" "$status" "1"
RUN_INSTALL_ARGS="--bogus" run_install sh MUSTER_VERSION=v0.2.0
assert_eq "an unknown argument fails" "$status" "1"

echo "# setup after install"

home="$WORK/home-fresh"
mkdir -p "$home"
dest="$WORK/dest-setup"
run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    MUSTER_NO_SETUP=0
assert_eq "setup install exits 0" "$status" "0"
assert_contains "a fresh machine runs muster start" "$output" \
    "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu start"

run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    MUSTER_NO_SETUP=0 MOCK_OLD_MUSTER=1
assert_eq "an older release still installs" "$status" "0"
assert_contains "an older release gets the manual first step" "$output" "muster init --only-detected"
case "$output" in
    *"fixture-v0.1.0-x86_64-unknown-linux-gnu start"*) ko "an older release must not run muster start" ;;
    *) ok "an older release does not run muster start" ;;
esac

mkdir -p "$home/.config/muster"
: >"$home/.config/muster/muster.toml"
run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    MUSTER_NO_SETUP=0
assert_contains "an existing fleet is not set up again" "$output" "already set up here"
case "$output" in
    *"linux-gnu start"*) ko "an existing fleet must not run muster start" ;;
    *) ok "an existing fleet does not run muster start" ;;
esac

RUN_INSTALL_ARGS="join mj1abcdef" run_install sh MUSTER_VERSION=v0.1.0 \
    MUSTER_INSTALL_DIR="$dest" HOME="$home" MUSTER_NO_SETUP=0
assert_eq "join install exits 0" "$status" "0"
assert_contains "join passes the invite to muster join in the environment" "$output" \
    "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu join invite=mj1abcdef"

run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    MUSTER_NO_SETUP=0 MUSTER_INVITE=mj1fromenv
assert_eq "an invite in the environment installs" "$status" "0"
assert_contains "an invite in the environment joins" "$output" \
    "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu join invite=mj1fromenv"

RUN_INSTALL_ARGS="join mj1abcdef" run_install sh MUSTER_VERSION=v0.1.0 \
    MUSTER_INSTALL_DIR="$dest" HOME="$home" MUSTER_NO_SETUP=0 MOCK_OLD_MUSTER=1
assert_eq "an older release refuses an invite" "$status" "1"
assert_contains "an older release explains the invite refusal" "$output" "cannot use invites yet"

RUN_INSTALL_ARGS="join mi1.TESTTOKEN" run_install sh MUSTER_VERSION=v0.1.0 \
    MUSTER_INSTALL_DIR="$dest" HOME="$home" MUSTER_NO_SETUP=0 MOCK_OLD_MUSTER=1
assert_eq "an older release still joins an invitation link" "$status" "0"
assert_contains "an older release gets the invitation link as an argument" "$output" \
    "muster-fixture-v0.1.0-x86_64-unknown-linux-gnu join mi1.TESTTOKEN"

RUN_INSTALL_ARGS="bogus" run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest"
assert_eq "unknown arguments are refused" "$status" "1"
assert_contains "unknown arguments print the usage" "$output" "usage: install.sh [join <invite>]"

echo "# PATH in shell profiles"

home="$WORK/home-path"
mkdir -p "$home"
dest="$WORK/dest-path"
run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    SHELL=/bin/bash MUSTER_NO_MODIFY_PATH=0
assert_contains "bash profile gets the install dir" "$(cat "$home/.bashrc")" \
    'export PATH="'"$dest"':$PATH" # added by the Muster installer'
assert_contains "login profile gets the install dir" "$(cat "$home/.profile")" "$dest"
run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    SHELL=/bin/bash MUSTER_NO_MODIFY_PATH=0
assert_eq "a second install does not add the line again" \
    "$(grep -c 'added by the Muster installer' "$home/.bashrc")" "1"

home="$WORK/home with spaces"
mkdir -p "$home"
run_install sh MUSTER_VERSION=v0.1.0 MUSTER_INSTALL_DIR="$dest" HOME="$home" \
    SHELL=/bin/zsh MUSTER_NO_MODIFY_PATH=0
assert_contains "a home with spaces gets its profile line" "$(cat "$home/.zshrc")" \
    "added by the Muster installer"

echo "# POSIX compliance"
if command -v dash >/dev/null 2>&1; then
    if dash -n "$INSTALL_SH" 2>/dev/null; then
        ok "install.sh parses under dash"
    else
        ko "install.sh is not valid POSIX sh for dash"
    fi
else
    if sh -n "$INSTALL_SH"; then
        ok "install.sh parses under sh"
    else
        ko "install.sh does not parse under sh"
    fi
fi

# ----------------------------------------------------------------- summary --

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
