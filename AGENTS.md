# AGENTS.md

## Agent skills

### Issue tracker

Issues and specs live in GitHub Issues (`oliveralerubio/muster`), managed with the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.

## Muster Cloud

- The Muster Cloud service lives in the private repo `oliveralerubio/muster-cloud`, not here. This repo keeps the CLI side only.
- Protocol changes go into `src/cloud_protocol.rs` here first and land on main; then the private repo bumps its pinned `rev`.
- Do not narrow the pub API covered by `tests/test_cloud_api_surface.rs` (`signing`, `fleet_state`, `manifest`, `fleet`, `cloud_protocol`) without coordinating with the private repo.

## Tests and builds

- Always run them on GitHub, never on Oliver's machines: the repo is public, so GitHub's runners are free. That covers fmt, clippy, the test suites, `formal/check` and release builds.
- Push the branch and let its pull request's CI test it (about 8 minutes). Pull requests stacked on another one are tested too. Without a pull request: `gh workflow run ci.yml --ref <branch>`.
- For a change that goes straight to `main`, run CI on a temporary branch first when it touches code.
- If CI fails, read its log (`gh run view <id> --log-failed`), fix and push again. Reproduce locally only the single test that failed, and only when the log is not enough.
- The one thing that stays local is a benchmark compared on the same machine, one at a time.
- Everything pushed here is public: no private data, real host names or account details in code, fixtures, logs or pull requests.
