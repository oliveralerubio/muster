#!/bin/sh
# Muster installer: downloads a verified release tarball from GitHub.
#
# On Linux it installs the static (musl) build when the release has one and
# falls back to the glibc (gnu) build for older releases such as v0.1.0.
# The binary is replaced atomically, so reinstalling works while muster runs.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | sh
#
#   ... | sh -s -- join '<invitation>'
#       also joins a team from an invitation (`muster invite`): installs git
#       when it is missing, puts Muster on your PATH, then runs `muster join`.
#
# Environment:
#   MUSTER_VERSION      release tag to install, with or without the leading "v"
#                       (default: latest published release)
#   MUSTER_INSTALL_DIR  where to place the binary (default: ~/.local/bin)
#   MUSTER_REPO         GitHub repository to download from
#                       (default: oliveralerubio/muster)
#   MUSTER_RELEASE_URL  base URL that serves SHA256SUMS and the tarballs of
#                       the release (default: the GitHub release of the tag)
#
# POSIX sh. Requires curl or wget, tar, and sha256sum or shasum.
set -eu

MUSTER_REPO="${MUSTER_REPO:-oliveralerubio/muster}"
MUSTER_VERSION="${MUSTER_VERSION:-}"
MUSTER_INSTALL_DIR="${MUSTER_INSTALL_DIR:-$HOME/.local/bin}"

log() {
    printf '%s\n' "$*"
}

err() {
    printf 'install.sh: error: %s\n' "$*" >&2
}

die() {
    err "$*"
    exit 1
}

have() {
    command -v "$1" >/dev/null 2>&1
}

# Echo the operating system ("linux" or "darwin"); reject anything else.
detect_os() {
    _os="$(uname -s 2>/dev/null)" || die "cannot detect the operating system"
    case "$_os" in
        Linux* | linux*) printf 'linux' ;;
        Darwin* | darwin*) printf 'darwin' ;;
        MINGW* | MSYS* | CYGWIN* | msys* | cygwin*)
            die "Windows is not supported natively. Install Muster inside WSL instead: https://learn.microsoft.com/windows/wsl/install"
            ;;
        *)
            die "unsupported operating system: $_os (Muster supports Linux and macOS)"
            ;;
    esac
}

# Echo the CPU architecture ("x86_64" or "aarch64"); reject anything else.
detect_arch() {
    _arch="$(uname -m 2>/dev/null)" || die "cannot detect the CPU architecture"
    case "$_arch" in
        x86_64 | amd64 | x64) printf 'x86_64' ;;
        aarch64 | arm64) printf 'aarch64' ;;
        *)
            die "unsupported CPU architecture: $_arch (Muster supports x86_64/amd64 and aarch64/arm64)"
            ;;
    esac
}

# Echo the Rust target triple for this machine. On Linux this is the glibc
# (gnu) triple; pick_target swaps it for the static musl build when the
# release lists one.
resolve_target() {
    _t_arch="$(detect_arch)"
    _t_os="$(detect_os)"
    case "$_t_os" in
        linux)
            case "$_t_arch" in
                x86_64) printf 'x86_64-unknown-linux-gnu' ;;
                aarch64) printf 'aarch64-unknown-linux-gnu' ;;
            esac
            ;;
        darwin)
            case "$_t_arch" in
                x86_64) printf 'x86_64-apple-darwin' ;;
                aarch64) printf 'aarch64-apple-darwin' ;;
            esac
            ;;
    esac
}

# Succeed when the SHA256SUMS file $1 lists the file name $2.
sums_lists() {
    awk -v f="$2" '$2 == f || $2 == "*" f { found = 1 } END { exit found ? 0 : 1 }' "$1"
}

# Echo the target to install for release $1, given its SHA256SUMS file $2 and
# the default target $3: the "-musl" build on Linux when listed, else $3.
pick_target() {
    _p_tag="$1"
    _p_sums="$2"
    _p_target="$3"
    case "$_p_target" in
        *-unknown-linux-gnu)
            _p_musl="${_p_target%-gnu}-musl"
            if sums_lists "$_p_sums" "muster-$_p_tag-$_p_musl.tar.gz"; then
                printf '%s' "$_p_musl"
                return
            fi
            ;;
    esac
    printf '%s' "$_p_target"
}

# Download $1 to file $2.
http_download() {
    if have curl; then
        curl -fsSL -o "$2" "$1" || die "download failed: $1"
    elif have wget; then
        wget -q -O "$2" "$1" || die "download failed: $1"
    else
        die "curl or wget is required to download Muster"
    fi
}

# Echo the tag of the latest published release, e.g. "v0.1.0".
resolve_latest_tag() {
    _latest_url="https://github.com/$MUSTER_REPO/releases/latest"
    if have curl; then
        _final_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "$_latest_url")" ||
            die "could not resolve the latest Muster release; check your network or set MUSTER_VERSION"
    elif have wget; then
        _final_url="$(wget -q -O /dev/null -S --max-redirect=10 "$_latest_url" 2>&1 |
            sed -n 's/^[[:space:]]*[Ll]ocation:[[:space:]]*//p' | tail -n 1)"
    else
        die "curl or wget is required to download Muster"
    fi
    [ -n "${_final_url:-}" ] || die "could not resolve the latest Muster release; set MUSTER_VERSION explicitly"
    printf '%s\n' "${_final_url##*/}"
}

# Echo the lowercase hex SHA-256 of file $1.
sha256_of() {
    if have sha256sum; then
        sha256sum "$1" | cut -d' ' -f1
    elif have shasum; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        die "sha256sum or shasum is required to verify the download"
    fi
}

# Verify that file $1 matches the "SHA256SUMS" entry listed as $3.
verify_checksum() {
    _file="$1"
    _sums="$2"
    _name="$3"
    _expected="$(awk -v f="$_name" '$2 == f || $2 == "*" f { print $1; found = 1 } END { if (!found) exit 1 }' "$_sums")" ||
        die "SHA256SUMS has no entry for $_name"
    _actual="$(sha256_of "$_file")"
    [ "$_actual" = "$_expected" ] ||
        die "checksum mismatch for $_name: expected $_expected, got $_actual. The download is corrupted or was tampered with; nothing was installed."
}

# Warn when the install directory is not on $PATH.
warn_if_not_in_path() {
    case ":$PATH:" in
        *":$MUSTER_INSTALL_DIR:"*) ;;
        *)
            log ""
            log "NOTE: $MUSTER_INSTALL_DIR is not in your PATH. Add this to your shell profile:"
            log "  export PATH=\"$MUSTER_INSTALL_DIR:\$PATH\""
            ;;
    esac
}

# Run "$@" as root: directly when already root, else through sudo.
as_root() {
    if [ "$(id -u)" = "0" ]; then
        "$@"
    elif have sudo; then
        sudo "$@"
    else
        return 1
    fi
}

# Install git with the system package manager when it is missing: Muster
# keeps the team's configuration in a Git repository.
ensure_git() {
    have git && return 0
    log "Muster needs git; installing it..."
    if have apt-get; then
        as_root sh -c 'DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null 2>&1 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq git >/dev/null 2>&1'
    elif have dnf; then
        as_root dnf install -y -q git
    elif have yum; then
        as_root yum install -y -q git
    elif have apk; then
        as_root apk add -q git
    elif have pacman; then
        as_root pacman -S --noconfirm --needed git >/dev/null
    elif have zypper; then
        as_root zypper -q install -y git
    elif have brew; then
        brew install git
    else
        false
    fi || die "could not install git automatically; install git and run the same command again"
    have git || die "git is still missing; install git and run the same command again"
}

# Put $MUSTER_INSTALL_DIR on PATH for new shells (agents start `muster` by
# name), once, in the profile of the user's shell.
ensure_path() {
    case ":$PATH:" in
        *":$MUSTER_INSTALL_DIR:"*) return 0 ;;
    esac
    case "${SHELL:-}" in
        */zsh) _rc="$HOME/.zshrc" ;;
        */bash) _rc="$HOME/.bashrc" ;;
        *) _rc="$HOME/.profile" ;;
    esac
    _line="export PATH=\"$MUSTER_INSTALL_DIR:\$PATH\""
    if ! grep -qsF "$_line" "$_rc"; then
        printf '\n# Added by the Muster installer\n%s\n' "$_line" >>"$_rc" &&
            log "Added $MUSTER_INSTALL_DIR to PATH in $_rc (new terminals pick it up)."
    fi
}

main() {
    join_token=""
    case "${1:-}" in
        "") ;;
        join)
            [ -n "${2:-}" ] || die "usage: install.sh join '<invitation>'"
            join_token="$2"
            ;;
        *) die "unknown argument: $1 (usage: install.sh [join '<invitation>'])" ;;
    esac
    log "Installing Muster ($MUSTER_REPO)..."

    target="$(resolve_target)"
    if [ -n "$MUSTER_VERSION" ]; then
        version="$MUSTER_VERSION"
    else
        version="$(resolve_latest_tag)"
    fi
    case "$version" in
        v*) tag="$version" ;;
        *) tag="v$version" ;;
    esac

    base_url="${MUSTER_RELEASE_URL:-https://github.com/$MUSTER_REPO/releases/download/$tag}"

    tmpdir="$(mktemp -d 2>/dev/null)" || die "cannot create a temporary directory"
    staged=""
    trap 'rm -rf "$tmpdir"; [ -z "$staged" ] || rm -f "$staged"' EXIT
    trap 'exit 1' INT TERM

    # SHA256SUMS first: it lists which builds the release has.
    http_download "$base_url/SHA256SUMS" "$tmpdir/SHA256SUMS"
    target="$(pick_target "$tag" "$tmpdir/SHA256SUMS" "$target")"
    tarball_name="muster-$tag-$target.tar.gz"

    log "Downloading $tarball_name ..."
    http_download "$base_url/$tarball_name" "$tmpdir/$tarball_name"
    verify_checksum "$tmpdir/$tarball_name" "$tmpdir/SHA256SUMS" "$tarball_name"
    log "Checksum verified."

    mkdir -p "$tmpdir/extract"
    tar -xzf "$tmpdir/$tarball_name" -C "$tmpdir/extract"
    [ -f "$tmpdir/extract/muster" ] || die "the archive does not contain a muster binary"

    # Write the new binary next to the destination, then rename it over the
    # old one. A rename works even while the old binary is running, where
    # copying over it fails with "Text file busy".
    mkdir -p "$MUSTER_INSTALL_DIR"
    staged="$(mktemp "$MUSTER_INSTALL_DIR/.muster.install.XXXXXX" 2>/dev/null)" ||
        die "cannot write to $MUSTER_INSTALL_DIR"
    cp "$tmpdir/extract/muster" "$staged" || die "cannot write to $MUSTER_INSTALL_DIR"
    chmod 755 "$staged"
    mv -f "$staged" "$MUSTER_INSTALL_DIR/muster" || die "cannot replace $MUSTER_INSTALL_DIR/muster"
    staged=""

    log "Installed $MUSTER_INSTALL_DIR/muster ($tag, $target)."
    if [ -n "$join_token" ]; then
        ensure_git
        ensure_path
        log ""
        # `curl ... | sh` feeds this script on stdin: give `muster join` the
        # terminal instead, so it can ask before installing the team's code
        # (MCP servers, hooks) on this machine.
        if [ -t 1 ] && { : </dev/tty; } 2>/dev/null; then
            exec "$MUSTER_INSTALL_DIR/muster" join "$join_token" </dev/tty
        fi
        exec "$MUSTER_INSTALL_DIR/muster" join "$join_token"
    fi
    warn_if_not_in_path
    log ""
    log "Next steps:"
    log "  muster init --only-detected --import   initialize and import local agent config"
    log "  muster ui                             open the local admin panel"
}

# When sourced (tests, or shell integration), only define functions.
if [ "${MUSTER_INSTALL_SKIP_MAIN:-0}" = "1" ]; then
    :
else
    main "$@"
fi
