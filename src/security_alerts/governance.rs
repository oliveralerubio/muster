use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::fleet_state::{canonical_bytes, TrustAnchor};
use crate::signing::to_hex;

#[derive(Deserialize, Serialize)]
pub(super) struct Boundary {
    hash: String,
    epoch: u64,
    governance: String,
    snapshot: Option<Governance>,
}

impl Boundary {
    pub(super) fn matches(&self, pin: &TrustAnchor) -> bool {
        self.hash == pin.payload_hash && self.snapshot.is_some() == pin.snapshot.is_some()
    }

    pub(super) fn new(pin: &TrustAnchor) -> Result<Self, ()> {
        let snapshot = pin
            .snapshot
            .as_ref()
            .map(|snapshot| {
                if fingerprint(snapshot)? != pin.governance {
                    return Err(());
                }
                Governance::new(snapshot)
            })
            .transpose()?;
        Ok(Self {
            hash: pin.payload_hash.clone(),
            epoch: pin.epoch,
            governance: pin.governance.clone(),
            snapshot,
        })
    }

    pub(super) fn alert(&self, next: &Self) -> Option<Alert> {
        if next.epoch <= self.epoch || next.governance == self.governance {
            return None;
        }
        let mut changes = self.snapshot.as_ref()?.changes(next.snapshot.as_ref()?);
        if changes.is_empty() {
            changes.insert(Kind::OtherGovernanceChanged, 1);
        }
        let id = to_hex(&Sha256::digest(format!(
            "muster security alert v1\n{}\n{}",
            self.hash, next.hash
        )));
        Some(Alert {
            id,
            epoch: next.epoch,
            changes,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Governance {
    machines: BTreeMap<String, String>,
    members: BTreeMap<String, Member>,
    sections: BTreeMap<Kind, String>,
}

#[derive(Deserialize, Serialize)]
struct Member {
    active: bool,
    access: String,
    record: String,
}

impl Governance {
    fn new(snapshot: &Value) -> Result<Self, ()> {
        let machines = keyed(&snapshot["machines"], fingerprint)?;
        let members = keyed(&snapshot["members"], |member| {
            Ok(Member {
                active: member["status"] == "active",
                access: fingerprint(&json!([member["role"], member["machines"]]))?,
                record: fingerprint(member)?,
            })
        })?;
        let sections = [
            (
                Kind::GroupAccessChanged,
                fingerprint(&json!([snapshot["groups"], snapshot["explicit_readers"]]))?,
            ),
            (
                Kind::SecretPolicyChanged,
                fingerprint(&snapshot["secrets"])?,
            ),
            (
                Kind::ProviderPolicyChanged,
                fingerprint(&json!([
                    snapshot["providers"],
                    snapshot["profile_providers"]
                ]))?,
            ),
            (
                Kind::McpAccessChanged,
                fingerprint(&snapshot["mcp_reveal"])?,
            ),
            (
                Kind::QuorumChanged,
                fingerprint(&snapshot["required_approvals"])?,
            ),
            (
                Kind::RevocationsChanged,
                fingerprint(&json!([
                    snapshot["revoked_recipients"],
                    snapshot["revoked_signing_keys"]
                ]))?,
            ),
            (Kind::RecoveryChanged, fingerprint(&snapshot["recovery"])?),
            (Kind::CloudAccessChanged, fingerprint(&snapshot["cloud"])?),
        ]
        .into();
        Ok(Self {
            machines,
            members,
            sections,
        })
    }

    fn changes(&self, next: &Self) -> BTreeMap<Kind, usize> {
        let mut changes = BTreeMap::new();
        let mut add = |kind| *changes.entry(kind).or_default() += 1;
        for name in self
            .machines
            .keys()
            .chain(next.machines.keys())
            .collect::<BTreeSet<_>>()
        {
            match (self.machines.get(name), next.machines.get(name)) {
                (None, Some(_)) => add(Kind::MachineEnrolled),
                (Some(_), None) => add(Kind::MachineRemoved),
                (Some(old), Some(new)) if old != new => add(Kind::MachineCredentialsChanged),
                _ => {}
            }
        }
        for name in self
            .members
            .keys()
            .chain(next.members.keys())
            .collect::<BTreeSet<_>>()
        {
            match (self.members.get(name), next.members.get(name)) {
                (None, Some(new)) if new.active => add(Kind::MemberActivated),
                (None, Some(_)) => add(Kind::MemberInvited),
                (Some(old), None) if old.active => add(Kind::MemberRemoved),
                (Some(_), None) => add(Kind::InvitationRemoved),
                (Some(old), Some(new)) if new.active != old.active => {
                    add(if new.active {
                        Kind::MemberActivated
                    } else {
                        Kind::MemberDeactivated
                    });
                }
                (Some(old), Some(new)) if new.access != old.access => {
                    add(Kind::MemberAccessChanged)
                }
                (Some(old), Some(new)) if new.record != old.record => {
                    add(Kind::MemberApprovalChanged)
                }
                _ => {}
            }
        }
        for (kind, digest) in &next.sections {
            if self.sections.get(kind) != Some(digest) {
                add(*kind);
            }
        }
        changes
    }
}

fn keyed<T>(
    value: &Value,
    project: impl Fn(&Value) -> Result<T, ()>,
) -> Result<BTreeMap<String, T>, ()> {
    value
        .as_object()
        .ok_or(())?
        .iter()
        .map(|(name, value)| Ok((to_hex(&Sha256::digest(name.as_bytes())), project(value)?)))
        .collect()
}

fn fingerprint(value: &Value) -> Result<String, ()> {
    Ok(to_hex(&Sha256::digest(
        canonical_bytes(value).map_err(|_| ())?,
    )))
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Kind {
    MachineEnrolled,
    MachineRemoved,
    MachineCredentialsChanged,
    MemberInvited,
    MemberActivated,
    MemberRemoved,
    MemberDeactivated,
    InvitationRemoved,
    MemberAccessChanged,
    MemberApprovalChanged,
    GroupAccessChanged,
    SecretPolicyChanged,
    ProviderPolicyChanged,
    McpAccessChanged,
    QuorumChanged,
    RevocationsChanged,
    RecoveryChanged,
    CloudAccessChanged,
    OtherGovernanceChanged,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::MachineEnrolled => "Machine enrollment",
            Self::MachineRemoved => "Machine removal",
            Self::MachineCredentialsChanged => "Machine credential change",
            Self::MemberInvited => "Member invitation",
            Self::MemberActivated => "Member activation",
            Self::MemberRemoved => "Member removal",
            Self::MemberDeactivated => "Member deactivation",
            Self::InvitationRemoved => "Invitation removal",
            Self::MemberAccessChanged => "Member access change",
            Self::MemberApprovalChanged => "Member approval change",
            Self::GroupAccessChanged => "Group access change",
            Self::SecretPolicyChanged => "Secret policy change",
            Self::ProviderPolicyChanged => "Provider policy change",
            Self::McpAccessChanged => "MCP access change",
            Self::QuorumChanged => "Approval quorum change",
            Self::RevocationsChanged => "Credential revocation list change",
            Self::RecoveryChanged => "Recovery credential change",
            Self::CloudAccessChanged => "Cloud access change",
            Self::OtherGovernanceChanged => "Governance change",
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Alert {
    pub(super) id: String,
    epoch: u64,
    changes: BTreeMap<Kind, usize>,
}

impl Alert {
    pub(super) fn message(&self) -> String {
        let mut message = format!("Accepted fleet governance at epoch {}", self.epoch);
        for (kind, count) in &self.changes {
            message.push_str(&format!("\n{} ({count})", kind.label()));
        }
        message
    }
}
