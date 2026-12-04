# Doctor: what every error says, and what `--fix` repairs

Every diagnostic Muster prints has three parts:

- **message**: what happened;
- **why** (`cause` in JSON): the usual reason behind it;
- **fix** (`fix` in JSON): the exact command that repairs it.

```text
error[vault_corrupt]: secret group `db`: not a valid age file (…/vault/db.age)
  why: a vault file is truncated, edited by hand, missing its pair or left half-written by an interrupted command
  fix: muster doctor --fix --yes
  hint: restore vault/db.age and vault/db.meta.json from the config repo history …
```

The cause and fix come from the remedy catalog in `src/remedy.rs`, one entry
per diagnostic code; a site that knows more (the agent's real install command,
the file to edit) sets its own. A unit test fails when a code raised anywhere
in `src/` has no entry, and another keeps the catalog's "`muster doctor --fix`"
fixes equal to the list of codes doctor repairs (`doctor::AUTO_REPAIRED`).
JSON clients that only read `suggestion` still get the fix there.

## What `muster doctor --fix` repairs

Repairs run in passes, re-examining the machine after each one: git state
first, then files, then installs, then commits and agent files. A repair
that unblocks another check (an aborted merge lets the repo sync) lets the
next pass handle it. Repairs that only add or restrict run right away. Repairs
that overwrite, move, remove or cancel something, or that install or download
agent code, ask once for the whole run (`--yes` answers for you). Every
overwritten or moved file is kept under
`~/.local/state/muster/doctor-backups/<time>/` before it changes (versions
only the git index held go under `staged/`).

| Problem | Repair |
| --- | --- |
| Key, state or secret files readable by other users | `chmod` to 0600 / 0700 |
| `muster.toml`, `fleet.state.json` or vault files damaged, deleted, replaced or edited without a signature | Cancel an unfinished git operation, then restore the newest version in the history that the fleet's signature verifies against this machine's trust pin (each attempt that does not verify is undone; without a pin nothing is restored) |
| `muster.toml` / `muster.lock` that does not parse | Restore the newest committed version that parses |
| Damaged vault group | Restore the newest committed version that decrypts; set aside stray files git never knew |
| Vault group still encrypted for a revoked machine | Re-encrypt it for the remaining readers |
| Unknown id in `[agents] enabled` | Replace it with the closest known id, or drop it |
| Pinned agent CLI missing, too old or broken | Install the version pinned in `muster.lock` (SHA-256 checked) |
| Agent CLI installed outside PATH | Link it into `~/.local/bin` |
| Agent CLI not installed and not pinned | `npm install -g <official package>` when npm is available |
| Unfinished merge, rebase, cherry-pick or conflicted `stash pop` | Cancel it (conflicted files are backed up) |
| Stale `.git/index.lock` (older than 30 s, no git process running in the repo), detached HEAD | Remove the lock; check out `main` without losing a commit |
| `.git` deleted or damaged | `git init` and commit, or fetch the history again from `origin` |
| Uncommitted, unpushed or unpulled changes | Commit, pull and push (`muster sync` transport) |
| Interrupted sync or revocation | Finish or roll back the interrupted step |
| Drift, deleted managed files, config not applied | Re-apply the managed configuration |
| Agent config file that does not parse | Set it aside and write it again |
| Corrupted secret lease file | Set it aside |

## The fault catalog

`tests/test_doctor_faults.rs` provokes each failure below on a healthy
sandboxed machine (Claude pinned in `muster.lock`, a vault secret resolved
into Claude's config, instructions in the repo, a bare Git remote), then runs
`muster doctor`, `muster doctor --fix --yes` and `muster doctor` again. A
fault counts as repaired when its symptom is gone, no error is left, and what
it endangered still works (the secret still decrypts, the journal is gone).
The test also checks that every error and warning shown before the repair
has a cause and a fix, and it fails if any fault's result changes or if less
than 90 % repair themselves.

Result (2026-12-04): **53 of 58 faults repaired on their own (91.4 %)**.

| Area | Fault | Result |
| --- | --- | --- |
| permissions | identity readable by other users | repaired |
| permissions | state directory open to other users | repaired |
| permissions | agent config holding a resolved secret readable by others | repaired |
| permissions | secret lease file readable by others | repaired |
| permissions | recovery key file readable by others | repaired |
| config | `muster.toml` syntax error (uncommitted edit) | repaired |
| config | `muster.toml` emptied | repaired |
| config | merge conflict markers committed into `muster.toml` | repaired |
| config | `muster.toml` with an invalid value committed | repaired |
| config | `muster.toml` deleted | repaired |
| config | `muster.lock` corrupted | repaired |
| config | `muster.lock` with a bad checksum committed | repaired |
| config | `fleet.state.json` deleted | repaired |
| config | governance edited by hand without a signature | repaired |
| config | typo in `[agents] enabled` | repaired |
| agents | pinned agent CLI not installed | repaired |
| agents | agent CLI older than the supported minimum | repaired |
| agents | pinned agent CLI that no longer runs | repaired |
| agents | dangling link where the pinned agent CLI was | repaired |
| agents | agent CLI installed outside PATH | repaired |
| agents | enabled agent never installed and not pinned (npm available) | repaired |
| git | uncommitted changes in the config repo | repaired |
| git | local commits not pushed | repaired |
| git | remote commits not pulled | repaired |
| git | local and remote history diverged | repaired |
| git | branch lost its upstream | repaired |
| git | merge stopped on a conflict | repaired |
| git | merge stopped with one conflict resolved and staged (the resolution is backed up) | repaired |
| config | merge stopped on a conflict in `muster.toml` | repaired |
| git | rebase stopped on a conflict | repaired |
| git | cherry-pick stopped on a conflict | repaired |
| git | stash pop left conflicted files | repaired |
| git | stale `index.lock` from a killed git | repaired |
| git | detached HEAD | repaired |
| git | `.git` folder deleted | repaired |
| git | `.git` folder damaged | repaired |
| vault | ciphertext overwritten (uncommitted) | repaired |
| vault | ciphertext deleted | repaired |
| vault | metadata deleted | repaired |
| vault | metadata corrupted | repaired |
| vault | truncated vault file committed | repaired |
| vault | stray half-written vault group | repaired |
| vault | file replaced by another group's ciphertext | repaired |
| vault | revoked machine's key back in a group (old copy restored) | repaired |
| vault | revocation interrupted half-way | repaired |
| agent files | managed key edited by hand (drift) | repaired |
| agent files | managed instructions file deleted | repaired |
| agent files | managed skill deleted from the agent | repaired |
| agent files | configuration changed but not applied | repaired |
| agent files | agent config file with invalid JSON | repaired |
| agent files | instructions source deleted from the config repo | repaired |
| agent files | sync killed while writing agent files | repaired |
| state | secret lease file corrupted | repaired |
| needs you | config repo remote deleted | `fix` names the step; the remote is gone |
| needs you | git not installed | `fix` is this machine's package manager command |
| needs you | machine identity deleted | `muster enroll`, then an admin approves |
| needs you | this machine's key revoked | new identity and `muster enroll`; an admin approves |
| needs you | referenced secret missing from the vault | `muster secret list`; only you have the value |

The five that need you are by design: doctor never installs system packages
with `sudo`, never re-admits a machine to the fleet on its own, and cannot
invent a secret or a remote. An enabled, unpinned agent on a machine without
npm also needs you: its `fix` is the agent's official installer command.
