# Skills are vendored into the config repo and pinned in `skills.lock`; nothing is deleted automatically

Skills come from two places: own skills authored in the config repository, and
skills subscribed from external Git repositories (`[[agents.skills.remote]]`).
Machines must receive skills through a plain `git pull` + apply — even
offline, without network access or credentials on every machine — and the
apply engine and agent adapters should not need to know that Git sources,
upstream refs or deprecations exist.

## Decision

Subscribed skills are vendored: their files are copied into the config
repository's skills folder at subscribe and update time, and
`skills.lock` (versioned TOML next to `muster.toml`) records each skill's
`origin`, upstream `commit`, `content_hash`, `version` and `updated_at`.
Upstream changes are applied only by an explicit `muster skill update`; a
skill removed upstream stays installed until someone runs `muster skill rm`
(delete) or `skill rm --detach` (keep it as an own skill); a locally modified
skill refuses update without `--force`. In team mode, vendoring commits carry
the `Muster-Actor` trailer, so skills change only through admin commits.

## Consequences

- The config repo grows by the size of subscribed skills (plus their history
  once committed), but machines never fetch from upstreams themselves.
- The engine and adapters have a single code path: own and vendored skills are
  indistinguishable at apply time.
- Content hashes surface hand edits as `modified` instead of silently
  overwriting them, and make updates auditable before they happen.
- Deletion is always a human decision: an upstream removal appears as
  `upstream_removed` (needs attention), never as a skill vanishing from a
  machine after a routine sync or scheduled update.
- Skills are reviewed like every other config change: through the config
  repository's Git history and, in teams, admin-gated commits.

## Amendment — 2026-10-22 (#37)

Apply now verifies own and vendored skill files locally against their
`content_hash` in `skills.lock` before rendering them. A missing pin or a hash
mismatch skips that skill with a named warning and keeps its previously managed
copy (or leaves it uninstalled if there was none). Other configuration, secrets
and verified skills still apply. Empty skill directories are ignored.

This amends the original statement that the engine need not know about the
lockfile: adapters still receive the same verified files, and sync still never
contacts skill upstreams. Editing an own skill now requires an explicit
`muster skill pin <name>` before it can spread; commit the reviewed files and
`skills.lock` together. `skill add` records the initial pin and `skill update`
continues to record subscribed skill changes. Deletion remains explicit.

## Amendment — local edits pin themselves (ADR 0010)

`muster sync` pins an own skill whose files differ from the last-known remote
state, before it publishes them: the edit was made on this machine, so the
machine that would run `muster skill pin` is the one syncing. An edit that
reached the remote without its pin still fails verification on every machine
until someone reviews it and runs `muster skill pin`.

## Amendment — source hygiene

Vendoring, pinning and apply use the same UTF-8 file set: dot-names, names
ending in `~`, `.bak`, `.orig`, `.rej`, `.swp`, `.swo`, or `.tmp`, names
containing `.bak-`, and directories `node_modules` and `__pycache__` are
ignored at every depth. Binary files are unsupported. An unreadable skill is
skipped with a warning and its previously installed copy is preserved.

## Amendment — renamed subscriptions and frontmatter overrides

A subscribed skill can be vendored under a local name other than its upstream
folder (`rename = { <upstream> = "<local>" }` on its `[[agents.skills.remote]]`
entry, `muster skill add --rename`). The local name is the skill's identity
everywhere: its folder, its `skills.lock` entry, the status cache, toggles,
customizations and every command. The lock entry records the upstream folder
in `upstream`, so `check` and `update` keep reading the right upstream skill
even if `rename` is later edited; `include` keeps upstream names because it
selects from the upstream repository.

The vendored files remain byte for byte upstream's, so `content_hash`,
`modified` and the update rules are unchanged. The frontmatter `name` is
rewritten to the local name only at render time, after verification, like
other overlays. For the same reason `[agents.skills.customize.<name>]`
gained `frontmatter`, a table of top-level frontmatter keys set at render
time: changing a description or `disable-model-invocation` must not turn an
upstream skill into a modified one that stops receiving updates. `name` is
excluded from `frontmatter` so a skill has one way to change its name.

Older Muster versions reject the new `rename`, `frontmatter` and lock
`upstream` keys (`deny_unknown_fields`): every machine must run a version that
knows them before the config uses them.

## Amendment — user-only skills in Codex

`disable-model-invocation: true` keeps a skill out of Claude Code's model
skill list; Codex ignores it and reads `policy.allow_implicit_invocation`
from the skill's `agents/openai.yaml`. The adapter layer (`skill_files` in
`src/adapters/mod.rs`) translates one into the other for the copy installed
in `.agents/skills`, after verification and customizations, like the
frontmatter overrides above: the vendored files, `content_hash` and
`modified` are unchanged, a customization that sets or clears the key takes
effect on the next apply, and an explicit value in the skill's own
`agents/openai.yaml` wins. Antigravity shares `.agents/skills` with Codex
in a project and one rendered file serves both of its scopes, so its copies
carry the same file (it does not read it); every other agent keeps
receiving the skill's files exactly.
