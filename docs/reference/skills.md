# Agent Skills

Declare a skills folder in `muster.toml` (`[agents.skills] source = "skills"`), one subfolder per skill with a `SKILL.md` (YAML frontmatter with `name` and `description`) plus any extra files. Muster verifies each skill against `skills.lock`, then installs its reviewed files byte for byte into each agent's skill folder (see the supported agents table in [README](../../README.md#supported-agents)). Missing or mismatching pins produce a warning and keep the previously installed copy; other configuration and verified skills still sync. Empty directories are ignored. A skill without `SKILL.md` or without `name`/`description` is skipped with a `skill_invalid` warning.

Skill files must be UTF-8; unreadable skills are skipped with a warning and their installed copies kept. Muster ignores dot-names, names ending in `~`, `.bak`, `.orig`, `.rej`, `.swp`, `.swo`, or `.tmp`, names containing `.bak-`, and the directories `node_modules` and `__pycache__`.

## Skill lifecycle (own and subscribed skills)

Write your own skills in the config repo, or subscribe to an external Git repository of skills. Subscribed skills are copied (vendored) into the skills folder under `skills/<name>/`, so every machine gets them through the normal sync, even offline.

```toml
[agents.skills]
source = "skills"

[[agents.skills.remote]]
name = "anthropic"                         # source id
url = "https://github.com/org/skills"      # any git URL
ref = "main"                               # optional branch or tag
path = "skills"                            # optional folder inside the repo
include = ["pdf"]                          # optional: only these skills
```

`skills.lock` (next to `muster.toml`, committed to Git) records for each skill its `origin` (`local` or the source id), upstream `commit`, `content_hash` (`sha256:` over its files), `version` (from `SKILL.md` frontmatter) and `updated_at`.

| Command | What it does |
|---|---|
| `muster skill list` | List every skill with origin, version, last update and status. Offline. |
| `muster skill add <name> [--description <text>]` | Scaffold an own skill at `skills/<name>/SKILL.md`. |
| `muster skill add <owner>/<repo>[@<skill>] [--list] [--ref <ref>] [--path <dir>] [--include <skill>]` | Subscribe to a GitHub repository of skills (or preview available skills with `--list`). Auto-discovers root subdirs, `skills/`, `.agents/skills/`, `.claude/skills/`, and single-skill root `SKILL.md` when `--path` is omitted, and defaults source IDs to `<owner>-<repo>`. |
| `muster skill add --url <git-url> [--list] [--ref <ref>] [--path <dir>] [--include <skill>]` | Subscribe to any Git repository URL (HTTPS, SSH, or `file://`) or preview it with `--list`. |
| `muster skill import <name> [--adapter <id>]` / `--all` | Bring skills installed directly in an agent's skills folder (not managed by Muster) under Muster. When `~/.agents/.skill-lock.json` (written by `npx skills`) says which repository a skill came from, it is subscribed to that repository so it keeps receiving updates (the result reports `replaced_local_copy` when your copy differed from upstream); otherwise it is copied in as an own skill. `--all` imports every importable one in a single commit. The original folder is left untouched; `skill list` shows these under `unmanaged`, with their `source`. |
| `muster skill auto-update on\|off` | Let `muster sync` (including a scheduled one) apply upstream updates of subscribed skills unattended. See below. |
| `muster skill pin <name>` | Record the reviewed files of an own skill in `skills.lock` after editing. |
| `muster skill check [name]` | Query upstream repositories for updates, deprecations and removals. |
| `muster skill update [name] [--all] [--force]` | Apply upstream changes, showing files added, changed or removed (`--force` overwrites local edits). |
| `muster skill rm <name> [--detach]` | Delete a skill, or with `--detach` keep a subscribed skill as your own. |

Editing an own skill through Muster (`skill file set`, or the panel) re-pins it in `skills.lock` in the same commit, so the edit spreads on the next sync. Edits made on this machine outside Muster (by hand, by an agent, committed with plain git) are pinned by the next `muster sync` before it publishes them. An edit that reaches a machine from the remote without its pin is skipped with `skill_verification_failed` until someone reviews it and runs `muster skill pin <name>`. Subscribed skills use `skill update` and are never re-pinned.

**Auto-update.** With `[agents.skills] auto_update = true` (`muster skill auto-update on`), `muster sync` checks the subscribed sources after pulling and before pushing, updates the skills, pushes the commit and applies the new files in the same run, and lists them as `skills_updated`. It needs no `--yes`, so a scheduled sync (`muster schedule enable`) keeps skills current; `--yes` is not used because it would also approve new hooks and MCP servers. Locally modified skills are skipped with a warning, never overwritten; an unreachable source is a warning, not a failure; in a team only admins update skills. It is off by default; see [ADR 0004](../adr/0004-skill-auto-update.md).

Every command accepts `--format json`, `--dry-run` and `--yes`.

Statuses: `local`, `up_to_date`, `update_available`, `deprecated` (upstream `SKILL.md` has `deprecated: true` or `deprecated: "<reason>"`), `upstream_removed`, `unknown` (not checked yet, or the source could not be reached). Nothing is applied or deleted on its own: updates need `muster skill update`, and a skill removed upstream stays until you run `muster skill rm` (with or without `--detach`). A skill edited by hand shows `modified` and `update` refuses to overwrite it without `--force`. In a team, only admins add, update or remove skills; members can list and check.

The web admin panel (`muster ui`) includes a **Skills** tab showing installed skills, upstream status, and an attention indicator when updates are available, with buttons to check sources, update skills and toggle auto-update. A section "On disk, not managed by Muster" lists skills found in the agents' skills folders with their source (or "own"), and subscribes to the source or imports them as own skills, one at a time or all at once.
