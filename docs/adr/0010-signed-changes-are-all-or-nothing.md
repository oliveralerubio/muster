# Signed changes are all or nothing, and no machine is left without a key

A machine enrolled before the fleet state was signed (ADR 0005) kept its
place in `muster.toml` but never got a `signing_key`: the legacy migration only
records the key of the machine that runs it. Such a machine can read secrets
but cannot sign anything, and it had no way out. The refusal told it to run
`muster enroll`, and `enroll` refused because the machine is already a
member.

When an agent on such a machine ran `muster secret add`, the command wrote the
vault files, failed to sign them, and left them in the working tree. From then
on every verification refused the repo ("unsigned ciphertext") and the
machine's scheduled syncs failed until someone moved the files by hand.

## Decision

**A change to signed files is a transaction.** Before a mutating command
runs, `trust::guard` saves the files the fleet signature covers
(`muster.toml`, `fleet.state.json`, `vault/*.age`, `vault/*.meta.json`) and
the local pin to a journal in the local state directory. When the command
ends, `trust::settle` checks whether those files still verify against the
fleet state. If they don't, it puts them back as the command found them, so
the command's work is undone whether it failed, could not sign, or returned
an error halfway. A command that dies before `settle` (crash, kill, power loss)
leaves the journal. The next command, holding the mutation lock, does the same
check and restore before verifying, and reports
`interrupted_change_restored`.

Signed leftovers are never undone. If `git commit` fails after the signature,
the files verify as they are and stay. A command that commits more than once
refreshes the journal after each commit, so a later failure undoes only what
came after it.

**Refuse before asking.** The `secret` commands check signing authority
before writing anything, and before the password dialog opens. The check
compares the governance digest the change would produce with the pinned one,
so a writer whose `--allow` matches an existing signed policy is not asked
for admin authority.

**A keyless machine asks for its key.** `muster sync` on a machine listed
without a signing key publishes an enrollment request carrying the key it
holds (`signing_key_pending`). An admin's sync reports the request with its
fingerprint (`signing_key_approval_needed`). `muster approve <machine>` then
records the key, as a governance change signed like any other, after
checking that the request comes from the enrolled machine's own age
recipient and that no other machine holds that key. `muster trust show`
prints the machine's own key fingerprint so the approver can compare it out
of band. The security model is the one enrollment already uses: an admin
approves a request that travels through the fleet repo.

## Rejected

- **Setting aside unsigned vault files automatically when this machine's
  history records a change to that group.** A history entry does not prove the
  files came from that command. Rotate records its entry before decrypting,
  for example. The check also followed symlinks and dropped staged copies.
  Unexplained unsigned content is still refused, and the error names
  `muster doctor --fix --yes`, which restores the signed copy and keeps a
  backup.
- **Warning in `status` when another machine's `last_sync` is old.**
  `last_sync` only moves when the applied profile changes, so a healthy
  machine looks stale.
- **Approving keys automatically.** Anyone who can push to the fleet remote
  could then bind their own key to a trusted machine name.
