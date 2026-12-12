# Fleet machines, enrollments, and team members

Manage machines in the fleet (enrolled machines and pending enrollments) and team members (roles,
status, approvals and rejections).

## Sub-features

- List enrolled machines and pending enrollment requests (`GET /api/machines`, `muster machine list`).
- Approve or reject a machine's pending enrollment (`POST /api/approve`, `POST /api/reject`, `muster approve`, `muster reject`).
- Remove an enrolled machine (`POST /api/machine/rm`, `muster machine rm`).
- List team members and groups (`GET /api/members`, `GET /api/groups`, `muster member list`, `muster group list`).
- Invite a member (`POST /api/member/add`, `muster member add`).
- Approve or reject a pending member (`POST /api/member/approve`, `POST /api/member/reject`, `muster member approve`, `muster member reject`).

## How to get to it (user POV)

In the web panel, the **Machines** tab shows enrolled fleet members and pending enrollment requests
with "Approve" and "Reject" buttons. The **Team** tab shows members (with their role, status, groups,
and action buttons for pending members) and groups. CLI equivalents: `muster machine list`, `muster enroll`,
`muster approve`, `muster reject`, `muster member ...`.

## Driving it with muster-harness

```bash
$H launch $RUN && $H doctor $RUN
# Use a separate machine identity and the same disposable local fleet repo.
S="$MUSTER_VERIFY_ROOT/$RUN"
mkdir "$S/box-a"
BIN=$(jq -er .bin "$S/meta.json")
fp=$($H cli $RUN -- --format json trust show | jq -er .result.fleet_state.signer_fingerprint)
env -i HOME="$S/box-a" PATH="$PATH" "$BIN" --config "$S/home/.config/muster" \
  --format json --yes --expect-signer "$fp" enroll --name box-a | jq -e .ok

$H api $RUN GET machines                               # shows box-a in result.pending
$H screenshot $RUN machines machines-pending.png
$H api $RUN POST approve '{"name":"box-a","confirm":true}'
$H api $RUN GET machines                               # box-a is now in result.machines (status active)

$H api $RUN POST revoke '{"name":"box-a","confirm":true}'
$H api $RUN GET machines                               # box-a has left the fleet

# 2. Team members: add, approve, reject
$H api $RUN POST member/add '{"name":"alice","confirm":true}'
$H api $RUN POST member/add '{"name":"bob","confirm":true}'
$H api $RUN GET members                                # alice and bob are pending
$H screenshot $RUN team team-pending.png
$H api $RUN POST member/approve '{"name":"alice","confirm":true}'
$H api $RUN POST member/reject '{"name":"bob","confirm":true}'
$H api $RUN GET members                                # alice is active; bob is removed
```

Observable end state: `GET /api/machines` shows box-a after approval, then no box-a after revocation. Both leave the pending list empty.
`GET /api/members` shows `alice` as `active` and `bob` is absent.

## Gotchas

- Machine enrollment requests are stored in `<config_dir>/enroll/<name>.toml`.
- An approver must have an admin role or provide the break-glass recovery key.
- Rejection discards recorded approvals and removes the request file; it is not a revocation (the machine or member can apply afresh).
- Quorum rules apply when multiple admins exist (`[team] required_approvals`).

## Server isolation

Run `cargo test --locked --test integration -- isolate_ explicit_readers temporary_connection revoked_machine_rotation`
on the test host. These scenarios use throwaway homes and providers. Verify the
preview preserves ciphertext, the worker can still read its deployment group,
and both self-promotion and adding itself to a private group fail. Verify a new
group stays private. The compatibility scenario deliberately covers current
groups only. The rotation test requires zero provider calls until the revocation
is published and one rotation after sync retries. The temporary OAuth test
requires provider expiry and zero refreshes. Run `cargo test --locked --lib --
security_alerts:: rotation::` for delivery retries and AWS version checks.
