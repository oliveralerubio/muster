----------------------- MODULE team_revocation_trace -----------------------
\* Trace validation: checks that a run of the real implementation is a
\* behaviour of team_revocation.tla. The run is the WebAssembly demo scenario
\* (tests/wasm/scenario.mjs), whose every step goes through Muster's real
\* command handlers; tests/wasm/fidelity.mjs exports the recorded states as
\* the module team_revocation_trace_data (Trace, TraceMachines, TraceAdmins)
\* and runs TLC on this spec with team_revocation_trace.cfg.
\*
\* Each recorded step names the model action it claims to be. TLC accepts
\* the trace only if every step is that action (its guard holds and it
\* produces exactly the recorded next state) or, for "Stutter", leaves the
\* state unchanged; the safety invariants of team_revocation must hold in
\* every recorded state, and the whole trace must be consumed.
\*
\* Recorded states come from the fleet's shared repository (muster.toml,
\* enrollment requests, and which machines' own age identities decrypt the
\* vault). `approve` admits a machine in one commit; the recorder splits it
\* into the model's Approve and Admit steps (the intermediate state differs
\* only in `approvals`). `init` likewise enrolls, approves and admits its own
\* machine at once.
EXTENDS Naturals, Sequences, TLC, team_revocation_trace_data

CONSTANTS Machines, Admins, Quorum

VARIABLES enrolled, revoked, requests, approvals, activeAdmins, vaultReaders, i

Model == INSTANCE team_revocation

modelVars == <<enrolled, revoked, requests, approvals, activeAdmins, vaultReaders>>

IsState(s) ==
    /\ enrolled = s.enrolled
    /\ revoked = s.revoked
    /\ requests = s.requests
    /\ approvals = s.approvals
    /\ activeAdmins = s.activeAdmins
    /\ vaultReaders = s.vaultReaders

BecomesState(s) ==
    /\ enrolled' = s.enrolled
    /\ revoked' = s.revoked
    /\ requests' = s.requests
    /\ approvals' = s.approvals
    /\ activeAdmins' = s.activeAdmins
    /\ vaultReaders' = s.vaultReaders

TraceInit ==
    /\ i = 1
    /\ Trace[1].action = "Init"
    /\ Model!Init
    /\ IsState(Trace[1])

StepIs(s) ==
    CASE s.action = "Enroll"  -> Model!Enroll(s.machine)
      [] s.action = "Approve" -> Model!Approve(s.machine, s.admin)
      [] s.action = "Admit"   -> Model!Admit(s.machine)
      [] s.action = "Revoke"  -> Model!Revoke(s.machine)
      [] s.action = "Stutter" -> UNCHANGED modelVars
      [] OTHER                -> FALSE

TraceNext ==
    /\ i < Len(Trace)
    /\ i' = i + 1
    /\ StepIs(Trace[i + 1])
    /\ BecomesState(Trace[i + 1])

TraceSpec == TraceInit /\ [][TraceNext]_<<modelVars, i>> /\ WF_<<modelVars, i>>(TraceNext)

SafetyHolds ==
    /\ Model!TypeOK
    /\ Model!UnrevokedAccessOnly
    /\ Model!ApprovalsFromActiveAdmins

\* The whole recorded run is a behaviour of the model.
TraceConsumed == <>(i = Len(Trace))
=============================================================================
