# Adapter definitions are signed data, updated apart from the binary

Agents change where and how they keep their configuration more often than
Muster ships releases: a file moves, a key is renamed, a value is spelled
differently, a key becomes required. Until now each change meant a new Muster
binary on every machine, and until it arrived Muster kept writing a layout the
agent no longer read, without saying so.

## Decision

The version-dependent part of each adapter is data in
[`adapters/definitions.json`](../../adapters/definitions.json):

- each agent's **minimum version** and the range of versions the definitions
  were **tested** with;
- **layouts** by agent version range: files that moved (`files`), directories
  that moved (`dirs`), and key rewrites in JSON and TOML files (`move` with
  optional value renames, `set` for a constant the agent needs).

The render code stays in the binary and writes one logical layout. Muster reads
the installed agent's `--version`, picks the last layout whose range matches,
and translates: the agent's file to the logical layout before render, the
result back to the agent's layout after it. Entries Muster wrote under an old
path or key are removed by the usual ownership records; the user's own keys are
kept, and entries left under an old key move to the new one.

`muster doctor` warns `agent_version_untested` when the installed version is
outside the tested range, and `outdated_binary` (as before) below the minimum.

## Distribution and trust

- A copy is compiled into each binary. A newer copy (higher `serial`) is
  published as `definitions.signed.json` on the `adapter-definitions` GitHub
  release by `.github/workflows/adapter-definitions.yml` whenever the file
  changes on `main`.
- The envelope carries an Ed25519 signature over a domain-separated message.
  Only publisher keys compiled into the binary are trusted (debug builds also
  trust `MUSTER_ADAPTER_DEFINITIONS_TEST_KEY`, for tests). The cached copy is
  verified again each time it is loaded.
- `serial` only goes up: an older or equal copy is never adopted, so a replayed
  old file cannot undo a fix. `schema` and `min_muster` let a copy require a
  newer binary; older binaries keep what they have and say why.
- Overrides are relative paths without `..`, under the same base as the file
  they replace. Rewrites are refused on project files shared by several agents
  (`.mcp.json`, `AGENTS.md`). Unknown fields or operations reject the copy.
- `muster agents definitions update` downloads on request. `muster sync` checks
  at most once a day (hourly after a failure); a failure is a warning and the
  sync goes on with the definitions in use. `MUSTER_ADAPTER_DEFINITIONS_UPDATE=off`
  turns the check off. Nothing else touches the network.

## Consequences

- A format change that is a move, rename, value respelling or new constant is
  fixed for every user by editing the JSON on `main`, without a release.
  Structural changes (a new shape the render code does not produce) still need
  a new binary; the untested-version warning is how users and maintainers learn
  about them.
- The publisher key is a GitHub Actions secret. If it is lost or exposed, a
  release adds a new key to `TRUSTED_KEYS` and drops the old one; until then
  binaries keep using their compiled-in or cached copy.
- Definitions can redirect where Muster writes agent files, which may hold
  resolved secrets. That power is limited to paths under the agent's own base
  and requires the publisher signature.
