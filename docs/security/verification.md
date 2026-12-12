# Security verification

See [Server isolation](server-isolation.md) for migration, short-lived OAuth
connections, notifications and emergency rotation. Run the isolated integration
scenarios with synthetic providers and machine identities.

```sh
cargo test --locked --test integration -- isolate_ explicit_readers temporary_connection revoked_machine_rotation
cargo test --locked --lib -- rotation:: security_alerts:: explicit_readers
```

Run `formal/check` to explore signed enrollment and revocation with TLC and check
400 ordered approval lists against the Rust implementation. CI also runs
`.claude/skills/verify-muster/harness/verify-access` against a disposable local
fleet. It verifies the signed policy, human approval, audited use and revocation.

For setup, coverage and counterexamples see the
[formal verification skill](../../.claude/skills/verify-fleet-security/SKILL.md)
and the [live journeys](../../.claude/skills/verify-muster/features/README.md).

| Layer | Tool | Where | What it covers |
| --- | --- | --- | --- |
| Property tests | `proptest` | `tests/test_security_properties.rs` | `is_valid_name`, `validate_bws_project`, `client_agent`, `approval_identity`, `write_atomic` (manifest + vault), recorded approvers; engine symlink checks live in `src/engine/mod.rs` tests |
| Fuzzing | `cargo-fuzz` (libFuzzer) | `fuzz/` | skill names, bws project IDs, `Manifest` and `SkillsLock` TOML parsing |
| Bounded model checking | Kani | `src/verification.rs` | prior-admin authorization for governance changes and checkpoints, quorum threshold for all native counts and positive requirements, no `..`, `/`, `\`, NUL in accepted names; no leading `-`/whitespace/control in bws IDs (inputs up to 6 bytes) |
| Signed fleet state | integration tests | `tests/test_fleet_state.rs`, `src/fleet_state.rs` tests | canonical JSON stability, signature and epoch chain, anti-rollback, deleted state, forged ciphertext, TOFU pin and `--expect-signer`, legacy migration, hand-edit refusal, signed approvals ([ADR 0005](../adr/0005-signed-fleet-state.md)) |
| Protocol model | TLA+ / TLC | `formal/` | revoked recipients leave the shared group, pending votes expire on signed changes and admission needs two distinct active admins |
| WebAssembly fidelity | Node + TLC | `tests/wasm/` | the wasm build (`crates/muster-wasm`) writes the same adapter files byte for byte as the native CLI; vaults encrypted by one decrypt in the other; the demo's revocation states are a trace of `formal/team_revocation.tla` (`formal/team_revocation_trace.tla`) |

## Run

```sh
# Property tests (default 512 cases each)
cargo test --test integration test_security_properties::

# Fuzzing (nightly + `cargo install cargo-fuzz`)
cargo +nightly fuzz list
cargo +nightly fuzz run fuzz_skill_name
scripts/fuzz_smoke.sh 200      # quick compile-and-run check of every target

# TLC 1.8.0, signatures, Kani 0.68.0 and the WebAssembly trace
formal/check --all

# WebAssembly vs native (wasm-pack, node, Java; downloads tla2tools.jar once)
tests/wasm/run.sh
tests/wasm/size.sh             # .wasm size per build profile (needs wasm-opt, brotli)
```

## Notes

- `validate_bws_project` rejects a leading `-`, whitespace, control characters
  and IDs longer than 64 bytes.
- `client_agent` normalizes case, spaces and underscores before matching known
  adapters and aliases. Pi also uses per-server `pi-mcp-<server>` names.
- `approval_identity` lowercases the SHA-256, so hex case does not change the
  approval; agent, version, URL and digest each do.
- The TLA+ model abstracts crypto: re-encryption is the atomic update of
  `vaultReaders`. It checks the protocol, not the age implementation.
- The WebAssembly build is the same crate without its `native` feature:
  `src/platform/` swaps the filesystem, environment, clock and git for
  in-memory versions, and network, hub and cloud code is left out. The trace
  check maps the demo's real fleet repo (manifest machines, revoked
  recipients, pending requests, who can decrypt the vault) onto the model's
  variables after every step.

## Signed fleet state (ADR 0005)

```sh
cargo test --test integration test_fleet_state::
muster trust show      # epoch, signer fingerprints, local pin
muster trust resign    # after an intentional hand edit of muster.toml
```

- Check the signer fingerprint out of band when a new machine first pins the
  fleet (or pass `muster sync --expect-signer SHA256:...`); the first pin is
  trust-on-first-use.
- Commands that consume security state (sync, status, doctor, secret
  get/add/rotate/rm, approve, revoke, rekey, member and group changes) verify
  `fleet.state.json` against `<state_dir>/trust.json` first. A rolled-back,
  forked, unsigned or tampered repo is refused, and a refused pull is undone.
- Enrollment approvals are Ed25519 signatures over the request (name,
  recipient, signing key, member, role, profile, created_at, nonce). Altering
  any of them invalidates earlier approvals; bare-name approvals never count.
- Not covered: no TLA+ model of the epoch chain yet (the existing model still
  abstracts crypto). MCP `clientInfo` remains advisory. Muster pins the agent in
  entries for its built-in MCP server. In a manual entry, use `muster mcp --agent <id>`.
  When the remote jumps several epochs, Muster accepts a state signed by a key
  authorized under the last accepted state without walking the history.
