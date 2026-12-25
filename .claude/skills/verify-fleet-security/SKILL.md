---
name: verify-fleet-security
description: Verify Muster signed enrollment, quorum changes and vault revocation with TLC, real Rust signatures, Kani and the WebAssembly trace. Run when changing approval, trust, revocation or input validation.
---

# Verify fleet security

A machine needs approvals from distinct active admins for the current request and
signed fleet state. Revocation must remove it from the shared vault's readers.
Otherwise a machine could receive secrets after its permission ended.

## Run

Use a Linux test host, never one with `/etc/pruebas-solo-en-omarchy`. From the repo root
with stable Rust, Java 11+, GNU coreutils and curl, run the fast check on every change.

```bash
formal/check
```

This verifies the TLC 1.7.4 jar digest, checks the model, then runs the signed ballot
test with Cargo.lock. For Rust validator, quorum or demo changes, install the extra
tools once and run the full check. Use a writable scratch directory on disk.

```bash
rustup target add wasm32-unknown-unknown
cargo install --locked kani-verifier --version 0.68.0
cargo kani setup
cargo install --locked wasm-pack --version 0.15.1
# Also requires Node.js and git.
formal/check --all
```

Require TLC's empty queue and no errors, exactly one passing ballot test, and on
`--all` four successful Kani proofs plus the complete demo trace. Read every TLC
result with /statechart. If the full graph exceeds its chart budget, keep the full
run and draw a separate one-machine projection in scratch. Label it as a projection.
The trace uses generated data from `tests/wasm/fidelity.mjs`. To keep those inputs,
run `tests/wasm/run.sh` separately with TMPDIR set to a private scratch directory.

## Coverage and limits

Last confirmed against product commit `9ffc974106a3118475d0c24890e565af68ad2238`.

- `formal/team_revocation.tla` models committed results. `Enroll` maps to
  `src/commands/enroll.rs::request`. `Vote` and `CommitAdmission` map to
  `src/commands/approve.rs::approve_with_identity`, `src/fleet.rs::EnrollmentRequest::check_approvals`
  and `src/team.rs::Quorum::reached`. The last vote and admission publish together.
  `ChangeFleet` covers changes to the signed hash, including a role change or
  `bind_signing_key`. Pending approvals become uncountable even if their bytes remain.
  Votes retained after admission are historical witnesses. `Revoke` maps to
  `src/commands/revoke.rs::run` and `src/vault.rs::Vault::reencrypt`.
- TLC explores three new recipients, three potential admin members with separate
  machines, a nonempty active subset, quorum two and one shared group. It abstracts
  valid signatures, unique recipients and successful publication. It does not model
  concurrent writes, crashes, group-specific grants, recovery keys, prior plaintext,
  key rotation internals, transport or the complete signed epoch chain.
- `tests/test_fleet_state.rs::signed_quorum_counts_distinct_current_admins` executes
  the Rust verifier over all 400 ordered lists of zero to three entries from seven
  fixtures, including two machines of one admin, an older state, inactive or non-admin
  members and an unsigned entry. It uses real Ed25519 signatures on synthetic data.
- `src/verification.rs` checks all combinations of the prior writer/admin bits,
  governance equality and checkpoint flag against the production authorization
  function. Every governance change and checkpoint requires prior admin status.
  This abstracts signature verification and the computation of the digest.
  Run `cargo test --test integration isolate_migrates_roles_and_ciphertexts_together`
  to check actual member promotion and group grants with two machines.
- `src/verification.rs` uses Kani on `Quorum::reached` for every native usize count
  and positive threshold. `src/skills/lock.rs::is_valid_name` excludes separators,
  NUL and double dots. `src/providers/cli.rs::validate_bws_project` excludes a leading
  hyphen, whitespace and control characters. Both string proofs cover valid UTF-8
  up to six bytes with unwind limit ten. They do not prove behavior at larger sizes.
- `formal/team_revocation_trace.tla` checks one quorum-one scenario in
  `tests/wasm/scenario.mjs`. `crates/muster-wasm/src/fleet.rs::record_admission`
  emits separate Approve and Admit observations of one commit. The trace checks
  actual decryption by simulated machines. It cannot prove every execution.

## When something changes

Diff the covered functions and all other writers of the same state since the
recorded commit. Replay any shortest path using the matching command handlers.
If a transition cannot happen, correct the model and record why. If the command
reproduces it, keep the failed property, report the sequence and isolate the fix.
An unreachable demo or a failed build is a blocked check.

In a disposable copy, require one extra vote at the exact quorum in
`Quorum::reached`. Both the ballot test and Kani must fail. For the model,
retain a pending vote across an admin change or retain a vault reader after
revocation. Each variant must fail its own rule. Drop each change, rerun the
original and check the diff. Only advance the sync commit after confirming
the mapping and rerunning every affected check. Use /maintain-formal-verification-skill
after changes that skipped these steps.
