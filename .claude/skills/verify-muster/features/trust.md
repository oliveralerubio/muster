# Signed fleet state

Inspect the trusted signing identity before enrolling another machine. After a deliberate
change to a disposable manifest, verify that the signed state and local pin agree.

## Sub-features

- `muster trust show` reports the current signature, governance digest, signer fingerprint and pin.
- `muster trust resign` publishes an intentional local change as an authorized admin.
- First enrollment uses the fingerprint from the already trusted machine.

## How to get to it (user POV)

Run `muster trust show` on the admin machine. Compare its fingerprint out of band before
using `--expect-signer` on a new machine. Only re-sign a change you made and understand.

## Driving it with muster-harness

```bash
$H launch $RUN && $H doctor $RUN
$H cli $RUN -- --format json trust show | jq -e '.result |
  .status == "verified" and .fleet_state.signature_valid and .fleet_state.governance_match
  and .trust_pin.epoch == .fleet_state.epoch'
$H cleanup $RUN
timeout -k 30s 600s "$(dirname "$H")/verify-access"
```

The `verify-access` script changes a synthetic policy in its own fresh configuration,
re-signs it and checks the same conditions before exercising the approval policy.
See [machines-team](machines-team.md) for the second machine.

## Gotchas

- Team changes can require recovery or `trust cosign`. This single-owner fixture omits co-signing, recovery and `trust checkpoint`.
- A signature alone does not establish the identity of an unfamiliar signer.
  Stop on unexpected state. Never use `trust resign` to clear an unexplained diagnostic.
