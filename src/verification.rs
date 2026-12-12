//! Kani bounded model-checking proofs. Compiled only under `cargo kani`.
//! See `docs/security/verification.md`.

use crate::providers::cli::validate_bws_project;
use crate::skills::lock::is_valid_name;

const N: usize = 6;

fn bounded_str(bytes: &[u8; N], len: usize) -> Option<&str> {
    std::str::from_utf8(&bytes[..len]).ok()
}

/// Any accepted skill name is a single safe path component.
#[kani::proof]
#[kani::unwind(10)]
fn is_valid_name_blocks_path_traversal() {
    let bytes: [u8; N] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= N);
    if let Some(s) = bounded_str(&bytes, len) {
        if is_valid_name(s) {
            let b = s.as_bytes();
            let mut i = 0;
            while i < b.len() {
                assert!(b[i] != b'/');
                assert!(b[i] != b'\\');
                assert!(b[i] != b'\0');
                if i + 1 < b.len() {
                    assert!(!(b[i] == b'.' && b[i + 1] == b'.'));
                }
                i += 1;
            }
        }
    }
}

/// Any accepted Bitwarden project ID cannot be parsed as a flag or smuggle
/// whitespace/control characters.
#[kani::proof]
#[kani::unwind(10)]
fn validate_bws_project_blocks_flag_injection() {
    let bytes: [u8; N] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= N);
    if let Some(s) = bounded_str(&bytes, len) {
        if validate_bws_project(s).is_ok() {
            assert!(!s.starts_with('-'));
            assert!(!s.chars().any(|c| c.is_whitespace() || c.is_control()));
        }
    }
}

/// Even at the threshold or at usize::MAX, there must be no missing votes.
#[kani::proof]
fn quorum_requires_all_votes() {
    let received: usize = kani::any();
    let required: usize = kani::any();
    kani::assume(required > 0);
    let quorum = crate::team::Quorum { received, required };
    assert_eq!(quorum.reached(), required.saturating_sub(received) == 0);
}

/// A new role in the proposed manifest cannot authorize its own signature.
/// Cover every combination of the old signer's privileges and change kind.
#[kani::proof]
fn changing_governance_requires_a_prior_admin() {
    let unchanged: bool = kani::any();
    let checkpoint: bool = kani::any();
    let admin: bool = kani::any();
    let writer: bool = kani::any();
    let accepted = crate::fleet_state::authorized_transition(unchanged, checkpoint, admin, writer);
    if !unchanged || checkpoint {
        assert_eq!(accepted, admin);
    } else {
        assert_eq!(accepted, writer);
    }
}
