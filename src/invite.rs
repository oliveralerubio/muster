//! Invitation links: an admin hands a person one link (or its QR code) and
//! that person's empty machine joins the fleet with it, without anyone
//! copying keys or remote URLs by hand.
//!
//! The link carries the fleet's Git remote, the fleet signer's fingerprint
//! (the pin `join` would otherwise ask for), the invited member and a
//! one-time invitation code. The joining machine still generates its own
//! keys: its enrollment request carries an HMAC of its keys and nonce under
//! the code, and only the admin machine that issued the invitation (which
//! keeps the code in its local state, never in the repo) approves it
//! automatically, once, before the invitation expires.

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::errors::MusterError;
use crate::fleet::EnrollmentRequest;

/// Prefix of an encoded invitation token.
pub const TOKEN_PREFIX: &str = "mi1.";
/// Page that turns a link into the one command to paste. The token travels in
/// the URL fragment, which browsers never send to the server.
pub const DEFAULT_PAGE: &str = "https://oliveralerubio.github.io/muster/join/";
/// Installer the join command pipes into `sh`.
pub const INSTALLER: &str =
    "https://raw.githubusercontent.com/oliveralerubio/muster/main/install.sh";
const INVITES_DIR: &str = "invites";
const PROOF_DOMAIN: &[u8] = b"muster invite v1\0";

/// What the link carries. Encoded compactly (binary, then base64url) so the
/// link stays short enough for a QR code a phone reads at a glance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// Git remote of the fleet's config repo.
    pub r: String,
    /// Full fingerprint of the fleet signer (`SHA256:<64 hex>`).
    pub s: String,
    /// Invitation id (12 hex).
    pub i: String,
    /// One-time invitation code (32 hex).
    pub c: String,
    /// Invited member.
    pub m: String,
}

const TOKEN_VERSION: u8 = 1;
const SIGNER_LEN: usize = 32;
const ID_LEN: usize = 6;
const CODE_LEN: usize = 16;
const CHECK_LEN: usize = 4;

impl Token {
    pub fn encode(&self) -> String {
        let hex = |h: &str| crate::signing::from_hex(h).unwrap_or_default();
        let mut bytes = vec![TOKEN_VERSION];
        bytes.extend(hex(self.s.trim_start_matches("SHA256:")));
        bytes.extend(hex(&self.i));
        bytes.extend(hex(&self.c));
        bytes.push(self.m.len().min(255) as u8);
        bytes.extend(self.m.as_bytes());
        bytes.extend(self.r.as_bytes());
        // A link cut short in a chat must fail loudly, not join a shorter URL.
        let check = sha2::Digest::finalize(<Sha256 as sha2::Digest>::new_with_prefix(&bytes));
        bytes.extend(&check[..CHECK_LEN]);
        format!("{TOKEN_PREFIX}{}", b64url_encode(&bytes))
    }

    /// Accepts the bare token, a link whose fragment holds it, or the token
    /// with stray whitespace or quotes around it (pasted from chat).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let start = text.find(TOKEN_PREFIX)?;
        let encoded: String = text[start + TOKEN_PREFIX.len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let bytes = b64url_decode(&encoded)?;
        let (bytes, check) = bytes.split_at(bytes.len().checked_sub(CHECK_LEN)?);
        let digest = sha2::Digest::finalize(<Sha256 as sha2::Digest>::new_with_prefix(bytes));
        if digest[..CHECK_LEN] != *check {
            return None;
        }
        let (&version, rest) = bytes.split_first()?;
        if version != TOKEN_VERSION || rest.len() < SIGNER_LEN + ID_LEN + CODE_LEN + 1 {
            return None;
        }
        let (signer, rest) = rest.split_at(SIGNER_LEN);
        let (id, rest) = rest.split_at(ID_LEN);
        let (code, rest) = rest.split_at(CODE_LEN);
        let (&member_len, rest) = rest.split_first()?;
        if rest.len() <= member_len as usize {
            return None;
        }
        let (member, remote) = rest.split_at(member_len as usize);
        let token = Self {
            r: String::from_utf8(remote.to_vec()).ok()?,
            s: format!("SHA256:{}", crate::signing::to_hex(signer)),
            i: crate::signing::to_hex(id),
            c: crate::signing::to_hex(code),
            m: String::from_utf8(member.to_vec()).ok()?,
        };
        crate::machine::validate_name(&token.m).ok()?;
        Some(token)
    }

    /// Whether `text` is an invitation (bare, quoted or in a link) rather
    /// than a Git URL.
    pub fn looks_like(text: &str) -> bool {
        let text = text.trim().trim_start_matches(['\'', '"']);
        text.starts_with(TOKEN_PREFIX) || text.contains(&format!("#{TOKEN_PREFIX}"))
    }

    pub fn link(&self) -> String {
        let page =
            crate::platform::env::var("MUSTER_INVITE_PAGE").unwrap_or_else(|_| DEFAULT_PAGE.into());
        format!("{page}#{}", self.encode())
    }

    /// The one line to paste on the new machine.
    pub fn command(&self) -> String {
        // The token goes in the environment, never in a process's arguments.
        format!(
            "curl -fsSL {INSTALLER} | MUSTER_INVITE='{}' sh",
            self.encode()
        )
    }
}

/// The claim a joining machine puts in its enrollment request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub id: String,
    /// HMAC-SHA256 (hex) under the invitation code of the request's keys.
    pub proof: String,
}

/// HMAC-SHA256 keyed by the invitation code over the invitation id and every
/// request field the approval grants access to.
fn mac(code: &[u8], id: &str, req: &EnrollmentRequest) -> Option<Hmac<Sha256>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(code).ok()?;
    mac.update(PROOF_DOMAIN);
    for field in [
        id,
        req.name.as_str(),
        req.recipient.as_str(),
        req.signing_key.as_deref().unwrap_or_default(),
        req.nonce.as_str(),
    ] {
        mac.update(&(field.len() as u64).to_be_bytes());
        mac.update(field.as_bytes());
    }
    Some(mac)
}

/// The proof (hex) a joining machine puts in its request's claim.
pub fn proof(code_hex: &str, id: &str, req: &EnrollmentRequest) -> Option<String> {
    let mac = mac(&crate::signing::from_hex(code_hex)?, id, req)?;
    Some(crate::signing::to_hex(&mac.finalize().into_bytes()))
}

/// Constant-time check of a request's claim against a pending invitation.
pub fn verify(pending: &Pending, req: &EnrollmentRequest) -> bool {
    let Some(claim) = req.invite.as_ref().filter(|c| c.id == pending.id) else {
        return false;
    };
    let (Some(code), Some(given)) = (
        crate::signing::from_hex(&pending.code),
        crate::signing::from_hex(&claim.proof),
    ) else {
        return false;
    };
    mac(&code, &pending.id, req).is_some_and(|mac| mac.verify_slice(&given).is_ok())
}

/// An invitation this admin machine issued and has not seen used yet. Kept
/// only in this machine's state directory (0600): the code never enters the
/// config repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub id: String,
    pub code: String,
    pub member: String,
    #[serde(default)]
    pub groups: Vec<String>,
    pub created_at: String,
    /// RFC 3339; the invitation is ignored and deleted after it.
    pub expires_at: String,
}

impl Pending {
    pub fn new(
        member: &str,
        groups: Vec<String>,
        ttl: time::Duration,
    ) -> Result<Self, MusterError> {
        let mut id = [0u8; 6];
        let mut code = [0u8; 16];
        getrandom::getrandom(&mut id)
            .and_then(|()| getrandom::getrandom(&mut code))
            .map_err(|e| MusterError::Operational(format!("no randomness available: {e}")))?;
        let now = time::OffsetDateTime::now_utc();
        Ok(Self {
            id: crate::signing::to_hex(&id),
            code: crate::signing::to_hex(&code),
            member: member.to_string(),
            groups,
            created_at: rfc3339(now),
            expires_at: rfc3339(now + ttl),
        })
    }

    pub fn expired(&self) -> bool {
        time::OffsetDateTime::parse(
            &self.expires_at,
            &time::format_description::well_known::Rfc3339,
        )
        .map_or(true, |at| at <= time::OffsetDateTime::now_utc())
    }

    fn path(state_dir: &Path, id: &str) -> PathBuf {
        state_dir.join(INVITES_DIR).join(format!("{id}.json"))
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), MusterError> {
        crate::lock::create_private_dir(&state_dir.join(INVITES_DIR))?;
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| MusterError::Operational(format!("cannot encode invitation: {e}")))?;
        crate::vault::write_atomic(&Self::path(state_dir, &self.id), &bytes)
    }

    pub fn remove(state_dir: &Path, id: &str) -> Result<(), MusterError> {
        match crate::platform::fs::remove_file(Self::path(state_dir, id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(MusterError::Operational(format!("invitation {id}: {e}"))),
        }
    }

    /// Unexpired invitations of this machine; expired ones are deleted.
    pub fn all(state_dir: &Path) -> Vec<Self> {
        let Ok(entries) = crate::platform::fs::read_dir(state_dir.join(INVITES_DIR)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Ok(bytes) = crate::platform::fs::read(entry.path()) else {
                continue;
            };
            let Ok(pending) = serde_json::from_slice::<Self>(&bytes) else {
                continue;
            };
            if pending.expired() {
                let _ = crate::platform::fs::remove_file(entry.path());
            } else {
                out.push(pending);
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }
}

fn rfc3339(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .expect("RFC 3339 formatting of a UTC time cannot fail")
}

/// `24h`, `30m`, `7d`, or a bare number of hours.
pub fn parse_ttl(text: &str) -> Result<time::Duration, MusterError> {
    let text = text.trim();
    let (digits, unit) = text.split_at(
        text.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len()),
    );
    let n: i64 = digits.parse().map_err(|_| {
        MusterError::Usage(format!(
            "invalid --expires '{text}': use e.g. 30m, 24h or 7d"
        ))
    })?;
    let ttl = match unit {
        "m" => time::Duration::minutes(n),
        "" | "h" => time::Duration::hours(n),
        "d" => time::Duration::days(n),
        _ => {
            return Err(MusterError::Usage(format!(
                "invalid --expires '{text}': use e.g. 30m, 24h or 7d"
            )))
        }
    };
    if ttl <= time::Duration::ZERO || ttl > time::Duration::days(30) {
        return Err(MusterError::Usage(
            "--expires must be between 1 minute and 30 days".into(),
        ));
    }
    Ok(ttl)
}

/// QR code of `text` for a terminal: two rows per character with half blocks,
/// dark modules drawn as spaces on a light quiet zone so it scans on dark and
/// light themes.
#[cfg(feature = "native")]
pub fn qr_terminal(text: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L).ok()?;
    let width = code.width();
    let colors = code.to_colors();
    let dark = |x: isize, y: isize| {
        x >= 0
            && y >= 0
            && (x as usize) < width
            && (y as usize) < width
            && colors[y as usize * width + x as usize] == qrcode::Color::Dark
    };
    let quiet = 2isize;
    let mut out = String::new();
    let mut y = -quiet;
    while y < width as isize + quiet {
        for x in -quiet..width as isize + quiet {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (false, false) => '█',
                (false, true) => '▀',
                (true, false) => '▄',
                (true, true) => ' ',
            });
        }
        out.push('\n');
        y += 2;
    }
    Some(out)
}

/// QR code of `text` as an SVG document (for the web panel).
#[cfg(feature = "native")]
pub fn qr_svg(text: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color<'_>>()
            .min_dimensions(240, 240)
            .quiet_zone(true)
            .build(),
    )
}

/// Without the `native` feature there is no QR renderer: the link is shown
/// as text only.
#[cfg(not(feature = "native"))]
pub fn qr_terminal(_text: &str) -> Option<String> {
    None
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = B64.iter().position(|&b| b == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> Token {
        Token {
            r: "https://git.example.com/team/fleet.git".into(),
            s: format!("SHA256:{}", "ab".repeat(32)),
            i: "0a1b2c3d4e5f".into(),
            c: "00".repeat(16),
            m: "beto".into(),
        }
    }

    fn request() -> EnrollmentRequest {
        EnrollmentRequest {
            name: "beto-laptop".into(),
            recipient: "age1abc".into(),
            signing_key: Some("musterpk1abc".into()),
            nonce: "ff".repeat(16),
            platform: "linux".into(),
            muster_version: "0".into(),
            agents: Vec::new(),
            created_at: "2026-12-04T00:00:00Z".into(),
            approvals: Vec::new(),
            host: None,
            role: None,
            profile: None,
            member: None,
            invite: None,
        }
    }

    #[test]
    fn base64url_round_trips_every_length() {
        for len in 0..40 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64url_decode(&b64url_encode(&bytes)).unwrap(), bytes);
        }
    }

    #[test]
    fn token_parses_from_bare_link_and_pasted_command() {
        let t = token();
        assert_eq!(Token::parse(&t.encode()), Some(t.clone()));
        assert_eq!(Token::parse(&t.link()), Some(t.clone()));
        assert_eq!(
            Token::parse(&format!("  '{}'\n", t.encode())),
            Some(t.clone())
        );
        assert_eq!(Token::parse("https://example.com/repo.git"), None);
        let encoded = t.encode();
        assert_eq!(Token::parse(&encoded[..encoded.len() - 40]), None);
        assert!(Token::looks_like(&t.link()));
        assert!(Token::looks_like(&format!("'{}'", t.encode())));
        assert!(!Token::looks_like("https://example.com/mi1.git"));
    }

    #[test]
    fn proof_binds_keys_nonce_and_invitation() {
        let pending = Pending {
            id: "0a1b2c3d4e5f".into(),
            code: "11".repeat(16),
            member: "beto".into(),
            groups: Vec::new(),
            created_at: String::new(),
            expires_at: String::new(),
        };
        let mut req = request();
        req.invite = Some(Claim {
            id: pending.id.clone(),
            proof: proof(&pending.code, &pending.id, &req).unwrap(),
        });
        assert!(verify(&pending, &req));
        for tamper in [
            |r: &mut EnrollmentRequest| r.recipient = "age1evil".into(),
            |r: &mut EnrollmentRequest| r.signing_key = Some("musterpk1evil".into()),
            |r: &mut EnrollmentRequest| r.nonce = "00".repeat(16),
            |r: &mut EnrollmentRequest| r.name = "other".into(),
        ] {
            let mut bad = req.clone();
            tamper(&mut bad);
            assert!(!verify(&pending, &bad));
        }
        let other = Pending {
            code: "22".repeat(16),
            ..pending.clone()
        };
        assert!(!verify(&other, &req));
        let mut no_claim = req.clone();
        no_claim.invite = None;
        assert!(!verify(&pending, &no_claim));
    }

    #[test]
    fn ttl_parses_units_and_rejects_nonsense() {
        assert_eq!(parse_ttl("30m").unwrap(), time::Duration::minutes(30));
        assert_eq!(parse_ttl("24h").unwrap(), time::Duration::hours(24));
        assert_eq!(parse_ttl("2").unwrap(), time::Duration::hours(2));
        assert_eq!(parse_ttl("7d").unwrap(), time::Duration::days(7));
        for bad in ["", "0h", "31d", "1w", "h"] {
            assert!(parse_ttl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn qr_renders_for_a_full_link() {
        let qr = qr_terminal(&token().link()).unwrap();
        assert!(qr.lines().count() > 10);
        assert!(qr_svg(&token().link()).unwrap().starts_with("<?xml"));
    }
}
