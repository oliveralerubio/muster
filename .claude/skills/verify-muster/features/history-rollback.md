# History, generations and rollback

A sync or apply that writes managed files creates a recorded generation. Users can inspect the history of
generations and audit events, and roll back configuration to any earlier generation.

## Sub-features

- List generations and events (`GET /api/history`, `muster history`, `muster rollback`).
- Roll back to a previous generation (`POST /api/rollback`, `muster rollback <generation>`).
- Audit log of sensitive actions (`history.jsonl`).

## How to get to it (user POV)

Open the panel, tab **History**: The "Generations" table shows past generations (`#`, `Created`, `Kind`,
`Files`) with a "Roll back" button per row. The "Events" table lists timestamped sensitive actions.
Both show the newest 50 rows. When there are more, a line under the table says how many of the total are
shown, next to a "Show older generations" or "Show older events" button.

## Driving it with muster-harness

```bash
$H launch $RUN && $H doctor $RUN
# 1. Apply a sync to produce Generation 1
$H api $RUN POST sync '{"confirm":true}'
$H api $RUN GET history                         # shows generation 1
$H screenshot $RUN history history-gen1.png

# 2. Roll back to Generation 1
$H api $RUN POST rollback '{"generation":1,"confirm":true}'
$H api $RUN GET history                         # shows generation 2 (rollback of 1)
$H screenshot $RUN history history-gen2.png
```

Observable end state: `GET /api/history` contains the newly created rollback generation with
`kind: "rollback", rollback_of: 1`, and the managed agent config files are restored to match that generation.

## Gotchas

- Rollback requires explicit `confirm: true` on the API (or `--yes` on the CLI).
- Rollback preserves adopted files and does not downgrade binaries. It creates a new forward generation (it does not erase history).
- `GET /api/history` returns everything, like `muster history --format json`. The panel asks for
  `history?limit=50` and follows the `older` cursors with `&before=<cursor>`.
- Secret values are never stored in history records or generation manifests.
