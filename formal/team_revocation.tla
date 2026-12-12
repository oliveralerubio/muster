------------------------- MODULE team_revocation -------------------------
\* Completed fleet transitions for a shared group. Machine ids stand for
\* unique recipients, admin ids for people with separate signing machines.
EXTENDS Naturals, FiniteSets

CONSTANTS Machines, Admins, Quorum
ASSUME Quorum \in 1..Cardinality(Admins)

VARIABLES enrolled, revoked, requests, approvals, activeAdmins, vaultReaders
vars == <<enrolled, revoked, requests, approvals, activeAdmins, vaultReaders>>

TypeOK ==
    /\ enrolled \subseteq Machines
    /\ revoked \subseteq Machines
    /\ requests \subseteq Machines
    /\ approvals \in [Machines -> SUBSET Admins]
    /\ activeAdmins \subseteq Admins
    /\ vaultReaders \subseteq Machines

Init ==
    /\ enrolled = {}
    /\ revoked = {}
    /\ requests = {}
    /\ approvals = [m \in Machines |-> {}]
    /\ activeAdmins = Admins
    /\ vaultReaders = {}

\* commands/enroll.rs: request for a fresh recipient.
Enroll(m) ==
    /\ m \notin enrolled \cup requests \cup revoked
    /\ requests' = requests \cup {m}
    /\ UNCHANGED <<enrolled, revoked, approvals, activeAdmins, vaultReaders>>

\* fleet.rs: check_approvals verifies against the current fleet hash.
\* For pending requests we track only countable votes, not the bytes on
\* disk. For admitted machines we retain the witnesses at admission.
AfterChange == [n \in Machines |-> IF n \in requests THEN {} ELSE approvals[n]]

CanVote(m, a) ==
    /\ m \in requests
    /\ a \in activeAdmins
    /\ a \notin approvals[m]

Approve(m, a) ==
    /\ CanVote(m, a)
    /\ approvals' = [approvals EXCEPT ![m] = @ \cup {a}]
    /\ UNCHANGED <<enrolled, revoked, requests, activeAdmins, vaultReaders>>

CommitAdmission(m, votes) ==
    /\ m \in requests
    /\ Cardinality(votes \cap activeAdmins) >= Quorum
    /\ enrolled' = enrolled \cup {m}
    /\ requests' = requests \ {m}
    /\ vaultReaders' = vaultReaders \cup {m}
    /\ approvals' = [AfterChange EXCEPT ![m] = votes]
    /\ UNCHANGED <<revoked, activeAdmins>>

\* commands/approve.rs: the final vote and admission publish together.
Vote(m, a) ==
    /\ CanVote(m, a)
    /\ LET votes == approvals[m] \cup {a}
       IN IF Cardinality(votes) < Quorum THEN Approve(m, a)
          ELSE CommitAdmission(m, votes)

\* The Wasm recorder emits the two observations separately (record_admission).
Admit(m) == CommitAdmission(m, approvals[m])

\* commands/revoke.rs: observe only the committed result of the transaction.
Revoke(m) ==
    /\ m \in enrolled
    /\ enrolled' = enrolled \ {m}
    /\ revoked' = revoked \cup {m}
    /\ vaultReaders' = vaultReaders \ {m}
    /\ approvals' = AfterChange
    /\ UNCHANGED <<requests, activeAdmins>>

\* A signed fleet change (including a role change or a key binding) can
\* leave the admin set unchanged. Its new hash still invalidates old votes.
ChangeFleet ==
    /\ activeAdmins' \in (SUBSET Admins) \ {{}}
    /\ approvals' = AfterChange
    /\ UNCHANGED <<enrolled, revoked, requests, vaultReaders>>

Next ==
    \/ \E m \in Machines : Enroll(m)
    \/ \E m \in Machines, a \in Admins : Vote(m, a)
    \/ \E m \in Machines : Revoke(m)
    \/ ChangeFleet

Spec == Init /\ [][Next]_vars

UnrevokedAccessOnly ==
    /\ revoked \cap (vaultReaders \cup enrolled \cup requests) = {}
    /\ vaultReaders = enrolled

ApprovalsFromActiveAdmins ==
    /\ \A m \in requests : approvals[m] \subseteq activeAdmins
    /\ \A m \in enrolled \cup revoked : Cardinality(approvals[m]) >= Quorum

\* Read the pre-commit electorate, even when admins change after admission.
ValidTransition ==
    /\ \A m \in enrolled' \ enrolled :
          /\ approvals'[m] \subseteq activeAdmins
          /\ Cardinality(approvals'[m] \ approvals[m]) = 1
    /\ (enrolled' # enrolled \/ activeAdmins' # activeAdmins) =>
          (\A m \in requests' : approvals'[m] = {})

SignedTransitions == [][ValidTransition]_vars
=============================================================================
