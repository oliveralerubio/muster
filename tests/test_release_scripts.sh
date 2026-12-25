#!/usr/bin/env bash
# Test suite for scripts/release/*.sh.
#
# Offline: next-version.sh runs against throwaway git repositories, and
# report-failure.sh runs against a fake `gh` on PATH that keeps issues in a
# local file.
#
# Usage: bash tests/test_release_scripts.sh
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPTS="$REPO_ROOT/scripts/release"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Hermetic git: no user config, fixed identity.
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
unset GH_REPO GITHUB_REPOSITORY RELEASE_VERSION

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
        ko "$1 (expected: '$3', got: '$2')"
    fi
}

assert_contains() { # description haystack needle
    case "$2" in
        *"$3"*) ok "$1" ;;
        *) ko "$1 (output does not contain: $3)" ;;
    esac
}

# run <cmd...> ; sets $status, $out (stdout) and $errout (stderr).
run() {
    set +e
    "$@" >"$WORK/stdout" 2>"$WORK/stderr"
    status=$?
    set -e
    out="$(cat "$WORK/stdout")"
    errout="$(cat "$WORK/stderr")"
}

# ----------------------------------------------------------- next-version --

# new_repo <name> <base-version> ; creates a repo with one commit, echoes path.
new_repo() {
    local dir="$WORK/$1"
    mkdir -p "$dir/src" "$dir/docs"
    printf '[package]\nname = "muster"\nversion = "%s"\n\n[dependencies]\nfoo = { version = "9.9.9" }\n' "$2" >"$dir/Cargo.toml"
    printf 'fn main() {}\n' >"$dir/src/main.rs"
    printf '# docs\n' >"$dir/docs/guide.md"
    git -C "$dir" init -q -b main
    git -C "$dir" add -A
    git -C "$dir" commit -q -m initial
    printf '%s\n' "$dir"
}

commit_change() { # repo path
    mkdir -p "$(dirname "$1/$2")"
    printf 'change %s\n' "$RANDOM" >>"$1/$2"
    git -C "$1" add -A
    git -C "$1" commit -q -m "change $2"
}

next_version_in() { # repo
    (cd "$1" && run "$SCRIPTS/next-version.sh" && printf '%s\n%s\n%s\n' "$status" "$out" "$errout") >"$WORK/nv"
    status="$(sed -n 1p "$WORK/nv")"
    out="$(sed -n 2p "$WORK/nv")"
    errout="$(sed -n '3,$p' "$WORK/nv")"
}

echo "# next-version.sh"

repo="$(new_repo no-tags 0.2.0)"
next_version_in "$repo"
assert_eq "no tags at all gives MAJOR.MINOR.0 (exit)" "$status" "0"
assert_eq "no tags at all gives MAJOR.MINOR.0" "$out" "0.2.0"

repo="$(new_repo other-minor 0.2.0)"
git -C "$repo" tag v0.1.0
commit_change "$repo" src/main.rs
next_version_in "$repo"
assert_eq "no tag for this MAJOR.MINOR gives MAJOR.MINOR.0" "$out" "0.2.0"

repo="$(new_repo patches 0.2.0)"
git -C "$repo" tag v0.2.0
commit_change "$repo" src/main.rs
git -C "$repo" tag v0.2.1
commit_change "$repo" src/main.rs
next_version_in "$repo"
assert_eq "tags v0.2.0 and v0.2.1 give 0.2.2" "$out" "0.2.2"

repo="$(new_repo minor-bump 0.3.0)"
git -C "$repo" tag v0.2.0
git -C "$repo" tag v0.2.1 HEAD
commit_change "$repo" Cargo.toml
next_version_in "$repo"
assert_eq "base 0.3.0 with only v0.2.* tags gives 0.3.0" "$out" "0.3.0"

repo="$(new_repo numeric-order 0.2.0)"
git -C "$repo" tag v0.2.9
commit_change "$repo" src/main.rs
git -C "$repo" tag v0.2.10
git -C "$repo" tag v0.2.11-rc1
commit_change "$repo" src/main.rs
next_version_in "$repo"
assert_eq "patches compare as numbers and pre-release tags are ignored" "$out" "0.2.11"

repo="$(new_repo docs-only 0.2.0)"
git -C "$repo" tag v0.2.0
commit_change "$repo" docs/guide.md
next_version_in "$repo"
assert_eq "only docs changed: exit 0" "$status" "0"
assert_eq "only docs changed: stdout is empty (skip signal)" "$out" ""
assert_contains "only docs changed: stderr says skip" "$errout" "skip:"

# v0.2.1 failed verify and stayed a prerelease; v0.2.0 is the last good one.
repo="$(new_repo failed-release 0.2.0)"
git -C "$repo" tag v0.2.0
commit_change "$repo" src/main.rs
git -C "$repo" tag v0.2.1
commit_change "$repo" .github-release.yml
next_version_in "$repo"
assert_eq "without NEXT_VERSION_SINCE, no change since the newest tag skips" "$out" ""
(export NEXT_VERSION_SINCE=v0.2.0; next_version_in "$repo"; printf '%s\n' "$out") >"$WORK/since"
assert_eq "NEXT_VERSION_SINCE=last good release retries after a failed one" "$(cat "$WORK/since")" "0.2.2"
(export NEXT_VERSION_SINCE=v9.9.9; next_version_in "$repo"; printf '%s\n' "$status") >"$WORK/since"
if [ "$(cat "$WORK/since")" -ne 0 ]; then
    ok "an unknown NEXT_VERSION_SINCE tag is an error"
else
    ko "an unknown NEXT_VERSION_SINCE tag was accepted"
fi

# No release was ever promoted (v0.2.1 is a failed prerelease): never skip.
repo="$(new_repo never-promoted 0.2.0)"
git -C "$repo" tag v0.2.1
commit_change "$repo" .github-release.yml
(export NEXT_VERSION_SINCE=; next_version_in "$repo"; printf '%s\n' "$out") >"$WORK/since"
assert_eq "NEXT_VERSION_SINCE empty (nothing promoted yet) does not skip" "$(cat "$WORK/since")" "0.2.2"

repo="$(new_repo embedded-asset 0.2.0)"
git -C "$repo" tag v0.2.0
commit_change "$repo" assets/skills/muster/SKILL.md
next_version_in "$repo"
assert_eq "a change to assets/ (embedded in the binary) is releasable" "$out" "0.2.1"

for path in .cargo/config.toml crates/muster-alloc/src/lib.rs; do
    repo="$(new_repo "allocator-${path//\//-}" 0.2.0)"
    git -C "$repo" tag v0.2.0
    commit_change "$repo" "$path"
    next_version_in "$repo"
    assert_eq "a change to $path (allocator of the static build) is releasable" "$out" "0.2.1"
done

repo="$(new_repo installer-change 0.2.0)"
git -C "$repo" tag v0.2.0
commit_change "$repo" install.sh
next_version_in "$repo"
assert_eq "an install.sh change is releasable" "$out" "0.2.1"

repo="$(new_repo backwards 0.2.0)"
git -C "$repo" tag v0.3.0
commit_change "$repo" src/main.rs
next_version_in "$repo"
if [ "$status" -ne 0 ]; then
    ok "a tag newer than the computed version is an error"
else
    ko "a tag newer than the computed version was accepted (printed '$out')"
fi
assert_eq "no version is printed when going backwards" "$out" ""

# ------------------------------------------------------------ set-version --

echo "# set-version.sh"

repo="$WORK/set-version"
mkdir -p "$repo"
cp "$REPO_ROOT/Cargo.toml" "$REPO_ROOT/Cargo.lock" "$repo/"
git -C "$repo" init -q -b main
git -C "$repo" add -A
git -C "$repo" commit -q -m initial

(cd "$repo" && run "$SCRIPTS/set-version.sh" 0.2.7 && echo "$status") >"$WORK/sv"
assert_eq "set-version exits 0" "$(cat "$WORK/sv")" "0"
pkg_version="$(awk '/^\[/ { p = ($0 == "[package]") } p && /^version =/ { print; exit }' "$repo/Cargo.toml")"
assert_eq "Cargo.toml [package] version is rewritten" "$pkg_version" 'version = "0.2.7"'
lock_version="$(awk '$0 == "name = \"muster\"" { getline; print; exit }' "$repo/Cargo.lock")"
assert_eq "Cargo.lock muster entry is rewritten" "$lock_version" 'version = "0.2.7"'
changed="$(git -C "$repo" diff --numstat | awk '{ print $1 "+" $2 "-" $3 }' | sort | tr '\n' ' ')"
assert_eq "exactly one line changes in each file" "$changed" "1+1-Cargo.lock 1+1-Cargo.toml "

(cd "$repo" && run "$SCRIPTS/set-version.sh" 0.2 && echo "$status") >"$WORK/sv"
if [ "$(cat "$WORK/sv")" -ne 0 ]; then
    ok "set-version rejects a version that is not MAJOR.MINOR.PATCH"
else
    ko "set-version accepted '0.2'"
fi

# ---------------------------------------------------------- report-failure --

echo "# report-failure.sh"

FAKE_BIN="$WORK/fake-bin"
mkdir -p "$FAKE_BIN"
cat >"$FAKE_BIN/gh" <<'MOCK'
#!/usr/bin/env bash
# Fake gh: issues live in $FAKE_GH_STATE as "number<TAB>state<TAB>title"
# lines; every call is logged to $FAKE_GH_LOG.
set -euo pipefail
: "${FAKE_GH_STATE:?}" "${FAKE_GH_LOG:?}"
touch "$FAKE_GH_STATE"
printf '%s\n' "$*" >>"$FAKE_GH_LOG"
arg_after() { # flag args...
    local flag="$1"
    shift
    while [ "$#" -gt 0 ]; do
        if [ "$1" = "$flag" ]; then
            printf '%s' "$2"
            return
        fi
        shift
    done
}
case "$1 $2" in
    "issue list")
        # Emulates: --state open --json number,title --jq 'select(.title == T) | .number'
        [ "$(arg_after --state "$@")" = "open" ] || { echo "fake gh: expected --state open" >&2; exit 2; }
        jq_expr="$(arg_after --jq "$@")"
        awk -F'\t' '$2 == "open" { print $1 "\t" $3 }' "$FAKE_GH_STATE" | while IFS=$'\t' read -r num title; do
            case "$jq_expr" in *"\"$title\""*) printf '%s\n' "$num" ;; esac
        done
        ;;
    "issue create")
        title="$(arg_after --title "$@")"
        num=$(($(wc -l <"$FAKE_GH_STATE") + 1))
        printf '%s\topen\t%s\n' "$num" "$title" >>"$FAKE_GH_STATE"
        printf 'https://github.com/o/r/issues/%s\n' "$num"
        ;;
    "issue comment")
        printf 'https://github.com/o/r/issues/%s#issuecomment-1\n' "$3"
        ;;
    "issue close")
        awk -F'\t' -v OFS='\t' -v n="$3" '$1 == n { $2 = "closed" } { print }' "$FAKE_GH_STATE" >"$FAKE_GH_STATE.new"
        mv "$FAKE_GH_STATE.new" "$FAKE_GH_STATE"
        ;;
    *)
        echo "fake gh: unexpected call: $*" >&2
        exit 2
        ;;
esac
MOCK
chmod +x "$FAKE_BIN/gh"

export FAKE_GH_STATE="$WORK/gh-issues" FAKE_GH_LOG="$WORK/gh-calls"
: >"$FAKE_GH_STATE"
# An unrelated open issue must not be picked up.
printf '1\topen\tSome other bug\n' >"$FAKE_GH_STATE"

report() {
    : >"$FAKE_GH_LOG"
    run env PATH="$FAKE_BIN:$PATH" GH_REPO=o/r RELEASE_VERSION=0.2.3 "$SCRIPTS/report-failure.sh" "$@"
}

report https://github.com/o/r/actions/runs/1 "build (x86_64-unknown-linux-musl)"
assert_eq "first failure exits 0" "$status" "0"
assert_contains "first failure creates the issue" "$(cat "$FAKE_GH_LOG")" "issue create --repo o/r --title Release pipeline failed"
assert_contains "issue body has the run URL" "$(cat "$FAKE_GH_LOG")" "https://github.com/o/r/actions/runs/1"
assert_contains "issue body names the failed job" "$(cat "$FAKE_GH_LOG")" "build (x86_64-unknown-linux-musl)"
assert_eq "exactly one release issue exists after the first failure" \
    "$(grep -c $'\tRelease pipeline failed$' "$FAKE_GH_STATE")" "1"

report https://github.com/o/r/actions/runs/2 "verify (macos-latest)"
assert_eq "second failure exits 0" "$status" "0"
assert_contains "second failure comments on the open issue" "$(cat "$FAKE_GH_LOG")" "issue comment 2 --repo o/r"
assert_contains "comment has the new run URL" "$(cat "$FAKE_GH_LOG")" "https://github.com/o/r/actions/runs/2"
if grep -q 'issue create' "$FAKE_GH_LOG"; then
    ko "second failure created another issue"
else
    ok "second failure does not create another issue"
fi
assert_eq "still exactly one release issue" \
    "$(grep -c $'\tRelease pipeline failed$' "$FAKE_GH_STATE")" "1"

report --resolve https://github.com/o/r/actions/runs/3
assert_eq "resolve exits 0" "$status" "0"
assert_contains "resolve closes the open issue" "$(cat "$FAKE_GH_LOG")" "issue close 2 --repo o/r"
assert_eq "the release issue is closed" "$(awk -F'\t' '$1 == 2 { print $2 }' "$FAKE_GH_STATE")" "closed"
assert_eq "the unrelated issue stays open" "$(awk -F'\t' '$1 == 1 { print $2 }' "$FAKE_GH_STATE")" "open"

report --resolve https://github.com/o/r/actions/runs/4
assert_eq "resolve with no open issue exits 0" "$status" "0"
if grep -qE 'issue (comment|close|create)' "$FAKE_GH_LOG"; then
    ko "resolve with no open issue still changed issues"
else
    ok "resolve with no open issue changes nothing"
fi

report https://github.com/o/r/actions/runs/5 "promote"
assert_contains "a failure after the issue was closed opens a new one" "$(cat "$FAKE_GH_LOG")" "issue create"

run env PATH="$FAKE_BIN:$PATH" "$SCRIPTS/report-failure.sh" https://example.invalid/run
if [ "$status" -ne 0 ]; then
    ok "report-failure without a repository fails"
else
    ko "report-failure without a repository succeeded"
fi

# ----------------------------------------------------------------- summary --

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
