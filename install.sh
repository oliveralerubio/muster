#!/bin/sh
# Muster installer: downloads a verified release tarball from GitHub.
#
# On Linux it installs the static (musl) build when the release has one and
# falls back to the glibc (gnu) build for older releases such as v0.1.0.
# The binary is replaced atomically, so reinstalling works while muster runs.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh | sh
#       installs Muster, then on a machine with no Muster config yet creates
#       your fleet (`muster start`) and prints the one line for your next machine
#   curl -fsSL .../install.sh | MUSTER_INVITE=<invite> sh
#       installs Muster and joins the fleet that printed the invite (the
#       invite stays out of process arguments; `sh -s -- join <invite>` also works)
#
# Without git it installs git first with the system package manager (as root,
# or through sudo when that needs no password). It adds the install directory
# to your shell profile when it is not on PATH yet.
#
#   ... | sh -s -- join '<invitation>'
#       also joins a team from an invitation (`muster invite`): installs git
#       when it is missing, puts Muster on your PATH, then runs `muster join`.
#
# Environment:
#   MUSTER_VERSION        release tag to install, with or without the leading "v"
#                         (default: latest published release)
#   MUSTER_INSTALL_DIR    where to place the binary (default: ~/.local/bin)
#   MUSTER_REPO           GitHub repository to download from
#                         (default: oliveralerubio/muster)
#   MUSTER_RELEASE_URL    base URL that serves SHA256SUMS and the tarballs of
#                         the release (default: the GitHub release of the tag)
#   MUSTER_INVITE         invite from `muster hub invite` on a machine of your fleet
#   MUSTER_NO_SETUP=1     only install the binary (no git, no fleet, no join)
#   MUSTER_NO_MODIFY_PATH=1  never edit shell profiles
#
# POSIX sh. Requires curl or wget, tar, and sha256sum or shasum.
set -eu

MUSTER_REPO="${MUSTER_REPO:-oliveralerubio/muster}"
MUSTER_VERSION="${MUSTER_VERSION:-}"
MUSTER_INSTALL_DIR="${MUSTER_INSTALL_DIR:-$HOME/.local/bin}"
MUSTER_RELEASE_URL="${MUSTER_RELEASE_URL:-}"
MUSTER_NO_SETUP="${MUSTER_NO_SETUP:-0}"
MUSTER_NO_MODIFY_PATH="${MUSTER_NO_MODIFY_PATH:-0}"
MUSTER_INVITE="${MUSTER_INVITE:-}"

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

# Run "$@" as root: directly, or through sudo when it needs no password.
as_root() {
    if [ "$(id -u 2>/dev/null || echo 1)" = 0 ]; then
        "$@"
    elif have sudo && sudo -n true 2>/dev/null; then
        sudo -n "$@"
    else
        return 1
    fi
}

# Install git with the system package manager when it is missing.
ensure_git() {
    have git && return 0
    log "Installing git (Muster keeps your fleet's history with it)..."
    if have apk; then
        as_root apk add --no-cache -q git >/dev/null
    elif have apt-get; then
        # Package lists already on disk usually suffice; refresh them only if not.
        as_root sh -c 'export DEBIAN_FRONTEND=noninteractive
            apt-get install -y -qq --no-install-recommends git >/dev/null 2>&1 ||
            { apt-get update -qq >/dev/null &&
              apt-get install -y -qq --no-install-recommends git >/dev/null; }'
    elif have dnf; then
        as_root dnf install -y -q git >/dev/null
    elif have yum; then
        as_root yum install -y -q git >/dev/null
    elif have pacman; then
        as_root pacman -Sy --noconfirm --needed git >/dev/null
    elif have zypper; then
        as_root zypper -n -q install git >/dev/null
    elif have brew; then
        brew install -q git >/dev/null
    else
        false
    fi || true
    have git || die "Muster needs git and it could not be installed automatically; install git, then run this command again"
}

# Echo the shell profile files to update for the user's login shell.
profile_files() {
    case "${SHELL:-}" in
        */zsh) printf '%s\n' "${ZDOTDIR:-$HOME}/.zshrc" ;;
        */bash) printf '%s\n%s\n' "$HOME/.bashrc" "$HOME/.profile" ;;
        */fish) printf '%s\n' "${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/muster.fish" ;;
        *) printf '%s\n' "$HOME/.profile" ;;
    esac
}

# Put the install directory on PATH for new shells, when it is not there yet.
ensure_in_path() {
    case ":$PATH:" in
        *":$MUSTER_INSTALL_DIR:"*) return 0 ;;
    esac
    if [ "$MUSTER_NO_MODIFY_PATH" = 1 ]; then
        log ""
        log "NOTE: $MUSTER_INSTALL_DIR is not in your PATH. Add this to your shell profile:"
        log "  export PATH=\"$MUSTER_INSTALL_DIR:\$PATH\""
        return 0
    fi
    profile_files | while IFS= read -r _profile; do
        if [ -f "$_profile" ] && grep -q "# added by the Muster installer" "$_profile" 2>/dev/null; then
            continue
        fi
        mkdir -p "$(dirname "$_profile")" 2>/dev/null || continue
        case "$_profile" in
            *.fish) _line="fish_add_path \"$MUSTER_INSTALL_DIR\"" ;;
            *) _line="export PATH=\"$MUSTER_INSTALL_DIR:\$PATH\"" ;;
        esac
        printf '\n%s # added by the Muster installer\n' "$_line" >>"$_profile" 2>/dev/null || continue
    done
    log "Added $MUSTER_INSTALL_DIR to PATH for new terminals (this one: export PATH=\"$MUSTER_INSTALL_DIR:\$PATH\")."
}

# Echo the config directory muster uses.
muster_config_dir() {
    printf '%s' "${MUSTER_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/muster}"
}

usage() {
    die "usage: install.sh [join <invite>]"
}

main() {
    join_arg="$MUSTER_INVITE"
    case "${1:-}" in
        "") ;;
        join)
            [ $# -eq 2 ] && [ -n "$2" ] || usage
            join_arg="$2"
            ;;
        *) usage ;;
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
    ensure_in_path
    bin="$MUSTER_INSTALL_DIR/muster"
    if [ "$MUSTER_NO_SETUP" = 1 ]; then
        log ""
        log "Next steps:"
        log "  muster start   set up this machine and print the command for your next one"
        return 0
    fi
    log ""
    # A release older than this script has no hub: it cannot start a fleet
    # or use a machine invite (mj1...), and reads an invitation link only
    # from its arguments.
    new_release=1
    "$bin" hub invite --help >/dev/null 2>&1 || new_release=0
    if [ -n "$join_arg" ]; then
        case "$join_arg" in
            mj1*) [ "$new_release" = 1 ] ||
                die "the latest Muster release cannot use invites yet; run this command again in a few minutes" ;;
        esac
        ensure_git
        if [ "$new_release" = 1 ]; then set -- join; else set -- join "$join_arg"; fi
        # `curl ... | sh` feeds this script on stdin: give `muster join` the
        # terminal when there is one, so it can ask before installing code
        # (MCP servers, hooks) nobody vouched for. The invite goes in the
        # environment, never in the process arguments.
        if [ -t 1 ] && { : </dev/tty; } 2>/dev/null; then
            MUSTER_INVITE="$join_arg" exec "$bin" "$@" </dev/tty
        fi
        MUSTER_INVITE="$join_arg" exec "$bin" "$@" </dev/null
    elif [ "$new_release" = 0 ]; then
        log "Next steps:"
        log "  muster init --only-detected --import   initialize and import local agent config"
    elif [ -f "$(muster_config_dir)/muster.toml" ]; then
        log "Muster is already set up here. Add another machine: muster hub invite"
    else
        ensure_git
        "$bin" start </dev/null
    fi
}

# When sourced (tests, or shell integration), only define functions.
if [ "${MUSTER_INSTALL_SKIP_MAIN:-0}" = "1" ]; then
    :
else
    main "$@"
fi
