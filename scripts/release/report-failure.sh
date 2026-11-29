#!/usr/bin/env bash
# Report a failed release run in a single GitHub issue.
#
# Usage:
#   scripts/release/report-failure.sh <run-url> [failed-job ...]
#       Open the issue "Release pipeline failed" with the run URL and the
#       failed jobs, or add a comment to it when it is already open.
#   scripts/release/report-failure.sh --resolve <run-url>
#       After a successful release: comment on the open issue with the run
#       URL and close it. Does nothing when no such issue is open.
#
# Environment:
#   GH_REPO or GITHUB_REPOSITORY   owner/name of the repository (required)
#   RELEASE_VERSION                optional, added to the message
#   GH_TOKEN                       read by gh itself
#
# Requires the gh CLI on PATH. Needs `issues: write`.
set -euo pipefail

TITLE="Release pipeline failed"

die() {
    printf 'report-failure: error: %s\n' "$*" >&2
    exit 1
}

repo="${GH_REPO:-${GITHUB_REPOSITORY:-}}"
[ -n "$repo" ] || die "set GH_REPO or GITHUB_REPOSITORY to owner/name"
command -v gh >/dev/null 2>&1 || die "the gh CLI is required"

resolve=0
if [ "${1:-}" = "--resolve" ]; then
    resolve=1
    shift
fi
[ "$#" -ge 1 ] || die "usage: report-failure.sh [--resolve] <run-url> [failed-job ...]"
run_url="$1"
shift

# Number of the open issue with exactly this title, if any. A plain listing,
# not a search: search results lag behind for a few seconds after a create.
open_issue="$(gh issue list --repo "$repo" --state open --limit 500 \
    --json number,title --jq ".[] | select(.title == \"$TITLE\") | .number" | head -n 1)"

version_line=""
if [ -n "${RELEASE_VERSION:-}" ]; then
    version_line="Version: \`${RELEASE_VERSION}\`"
fi

if [ "$resolve" = 1 ]; then
    if [ -z "$open_issue" ]; then
        printf 'report-failure: no open "%s" issue, nothing to resolve\n' "$TITLE"
        exit 0
    fi
    body="$(printf 'The release pipeline succeeded again: %s\n%s\n\nClosing this issue automatically.' \
        "$run_url" "$version_line")"
    gh issue comment "$open_issue" --repo "$repo" --body "$body"
    gh issue close "$open_issue" --repo "$repo"
    printf 'report-failure: closed issue #%s\n' "$open_issue"
    exit 0
fi

if [ "$#" -gt 0 ]; then
    jobs_text=""
    for job in "$@"; do
        jobs_text="${jobs_text}- ${job}"$'\n'
    done
else
    jobs_text="- (the failed job could not be determined; open the run)"$'\n'
fi

body="$(printf 'Run: %s\n%s\n\nFailed jobs:\n%s\nThe previous good release stays the latest one. Fix the cause and merge to main; the next successful release closes this issue.' \
    "$run_url" "$version_line" "$jobs_text")"

if [ -n "$open_issue" ]; then
    gh issue comment "$open_issue" --repo "$repo" --body "$body"
    printf 'report-failure: commented on issue #%s\n' "$open_issue"
else
    gh issue create --repo "$repo" --title "$TITLE" --body "$body"
    printf 'report-failure: opened a new "%s" issue\n' "$TITLE"
fi
