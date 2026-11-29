//! Removing a credential from everything an upstream sends back.
//!
//! The base forms (raw, JSON/TOML-escaped, URL-encoded, base64) are those of
//! `secret run`'s `scrub_secrets`, which this module calls first. On top of
//! them it removes the forms an HTTP API is likely to echo: URL-safe and
//! unpadded base64, base64 at any byte alignment inside a longer blob, and
//! the exact material that was injected (a Basic auth pair, a formatted
//! header value).

use std::collections::BTreeMap;

use crate::secrets::SecretValue;

const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn base64(bytes: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(char::from(table[(n >> 18) as usize & 63]));
        out.push(char::from(table[(n >> 12) as usize & 63]));
        if chunk.len() > 1 {
            out.push(char::from(table[(n >> 6) as usize & 63]));
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(table[n as usize & 63]));
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Standard padded base64.
pub(crate) fn base64_std(bytes: &[u8]) -> String {
    base64(bytes, STD, true)
}

/// Every additional text form of `material` to remove.
fn extra_forms(material: &str) -> Vec<String> {
    let bytes = material.as_bytes();
    let mut forms = vec![
        material.to_owned(),
        base64(bytes, STD, true),
        base64(bytes, STD, false),
        base64(bytes, URL, true),
        base64(bytes, URL, false),
    ];
    // Inside a longer base64 blob the material can start at any of three
    // byte offsets; the characters that depend only on it are stable.
    for offset in 0..3 {
        for table in [STD, URL] {
            let mut padded = vec![0u8; offset];
            padded.extend_from_slice(bytes);
            let encoded = base64(&padded, table, false);
            let start = (offset * 8).div_ceil(6);
            let end = (padded.len() * 8) / 6;
            if end > start + 8 {
                forms.push(encoded[start..end].to_owned());
            }
        }
    }
    forms.retain(|f| f.len() >= 4);
    forms
}

/// `application/x-www-form-urlencoded` form of `bytes`: like [`percent`],
/// but a space is `+` (uppercase hex; matched in any hex case).
fn form_percent(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        if b == b' ' {
            out.push(b'+');
        } else if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'*') {
            out.push(b);
        } else {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        }
    }
    out
}

/// Percent-encoding of `bytes` (uppercase hex; matched in any hex case).
fn percent(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b);
        } else {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        }
    }
    out
}

/// Does `needle` (a percent form) start `hay`, with the two hex digits after
/// each `%` compared in any case? `%2f`, `%2F` and `%2f%3D` decode the same.
fn percent_match(hay: &[u8], needle: &[u8]) -> bool {
    if hay.len() < needle.len() {
        return false;
    }
    let mut hex = 0;
    for (h, n) in hay.iter().zip(needle) {
        let same = if hex > 0 {
            hex -= 1;
            h.eq_ignore_ascii_case(n)
        } else {
            h == n
        };
        if !same {
            return false;
        }
        if *n == b'%' {
            hex = 2;
        }
    }
    true
}

/// Replace every occurrence of a percent form, in any hex case.
fn replace_percent(hay: &[u8], needle: &[u8], replacement: &[u8]) -> Option<Vec<u8>> {
    if needle.is_empty() || !needle.contains(&b'%') {
        return None;
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    let mut hit = false;
    while i < hay.len() {
        if percent_match(&hay[i..], needle) {
            out.extend_from_slice(replacement);
            i += needle.len();
            hit = true;
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    hit.then_some(out)
}

/// Scrubs text and bytes for one fetch.
pub struct Scrubber {
    secrets: BTreeMap<String, SecretValue>,
    replacement: String,
    extra: Vec<String>,
    /// Percent forms, matched with the hex digits in any case.
    percent: Vec<Vec<u8>>,
}

impl Scrubber {
    /// `materials` are the strings actually sent (the header value, the
    /// Basic auth pair), each removed in its own forms too.
    pub fn new(reference: &str, value: &SecretValue, materials: &[String]) -> Self {
        let all: Vec<String> = std::iter::once(value.expose().to_owned())
            .chain(materials.iter().cloned())
            .collect();
        let mut extra: Vec<String> = all.iter().flat_map(|m| extra_forms(m)).collect();
        let mut percent: Vec<Vec<u8>> = all
            .iter()
            .flat_map(|m| [percent(m.as_bytes()), form_percent(m.as_bytes())])
            .collect();
        // A form without any escape (`a+b` for `a b`) is matched exactly.
        for form in percent
            .iter()
            .filter(|f| !f.contains(&b'%') && f.len() >= 4)
        {
            extra.push(String::from_utf8(form.clone()).expect("ASCII form"));
        }
        percent.sort_by_key(|f| std::cmp::Reverse(f.len()));
        percent.dedup();
        // Longest first, so a form is never left half-replaced by a shorter one.
        extra.sort_by_key(|f| std::cmp::Reverse(f.len()));
        extra.dedup();
        Self {
            secrets: BTreeMap::from([(reference.to_owned(), value.clone())]),
            replacement: format!("<redacted:{reference}>"),
            extra,
            percent,
        }
    }

    /// Scrub text; `true` when anything was removed.
    pub fn text(&self, text: &str) -> (String, bool) {
        let (mut out, mut redacted) = crate::commands::secret::scrub_secrets(text, &self.secrets);
        for form in &self.extra {
            if out.contains(form.as_str()) {
                out = out.replace(form.as_str(), &self.replacement);
                redacted = true;
            }
        }
        for form in &self.percent {
            // The needle is ASCII, so only ASCII spans are replaced and the
            // text stays valid UTF-8.
            if let Some(next) = replace_percent(out.as_bytes(), form, self.replacement.as_bytes()) {
                out = String::from_utf8(next).expect("ASCII-only replacement");
                redacted = true;
            }
        }
        (out, redacted)
    }

    /// Whether `text` carries any form of the value, ignoring ASCII case
    /// (HTTP header names arrive lowercased).
    pub fn carries_ignoring_case(&self, text: &str) -> bool {
        let hay = text.to_ascii_lowercase();
        let value = self.secrets.values().next().map_or("", SecretValue::expose);
        crate::commands::secret::secret_redaction_forms(value)
            .iter()
            .chain(&self.extra)
            .map(|f| f.to_ascii_lowercase())
            .chain(
                self.percent
                    .iter()
                    .map(|f| String::from_utf8_lossy(f).to_ascii_lowercase()),
            )
            .any(|f| !f.is_empty() && hay.contains(&f))
    }

    /// Scrub raw bytes (a non-UTF-8 body).
    pub fn bytes(&self, bytes: &[u8]) -> (Vec<u8>, bool) {
        let mut out = bytes.to_vec();
        let mut redacted = false;
        let base = crate::commands::secret::secret_redaction_forms(
            self.secrets.values().next().map_or("", SecretValue::expose),
        );
        for form in base.iter().chain(&self.extra) {
            let needle = form.as_bytes();
            if needle.is_empty() {
                continue;
            }
            let mut i = 0;
            let mut next = Vec::with_capacity(out.len());
            let mut hit = false;
            while i < out.len() {
                if out[i..].starts_with(needle) {
                    next.extend_from_slice(self.replacement.as_bytes());
                    i += needle.len();
                    hit = true;
                } else {
                    next.push(out[i]);
                    i += 1;
                }
            }
            if hit {
                out = next;
                redacted = true;
            }
        }
        for form in &self.percent {
            if let Some(next) = replace_percent(&out, form, self.replacement.as_bytes()) {
                out = next;
                redacted = true;
            }
        }
        (out, redacted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_value_inside_longer_base64_at_every_alignment() {
        let value = SecretValue::new("tok_FAKE_0123456789abcdef".into());
        let scrub = Scrubber::new("native://a/b", &value, &[]);
        for prefix in ["", "x", "xy", "user:"] {
            let blob = base64_std(format!("{prefix}tok_FAKE_0123456789abcdef!").as_bytes());
            let (out, redacted) = scrub.text(&format!("Basic {blob}"));
            assert!(redacted, "{prefix}: {out}");
            assert!(!out.contains(&blob));
        }
        let (out, _) = scrub.bytes(b"\xff\xfetok_FAKE_0123456789abcdef\x00");
        assert!(!String::from_utf8_lossy(&out).contains("tok_FAKE"));
    }

    #[test]
    fn removes_form_urlencoding_with_lowercase_escapes() {
        let value = SecretValue::new("demo value/with+chars 42".into());
        let scrub = Scrubber::new("native://a/b", &value, &[]);
        for echoed in [
            "demo+value%2Fwith%2Bchars+42",
            "demo+value%2fwith%2bchars+42",
            "demo%20value%2fwith%2bchars%2042",
        ] {
            let (out, redacted) = scrub.text(&format!("q={echoed}&x=1"));
            assert!(redacted, "{echoed}: {out}");
            assert_eq!(out, "q=<redacted:native://a/b>&x=1");
            let (bytes, hit) = scrub.bytes(format!("\u{0}\u{ff}{echoed}").as_bytes());
            assert!(
                hit && !String::from_utf8_lossy(&bytes).contains("chars"),
                "{echoed}"
            );
        }
    }

    #[test]
    fn removes_percent_encoding_in_either_hex_case() {
        let value = SecretValue::new("demo/key+FAKE=".into());
        let scrub = Scrubber::new("native://a/b", &value, &[]);
        for echoed in [
            "demo%2Fkey%2BFAKE%3D",
            "demo%2fkey%2bFAKE%3d",
            "demo%2fkey%2BFAKE%3d",
        ] {
            let (out, redacted) = scrub.text(&format!("q={echoed}&x=1"));
            assert!(redacted, "{echoed}: {out}");
            assert_eq!(out, "q=<redacted:native://a/b>&x=1");
            let (bytes, hit) = scrub.bytes(format!("\u{0}\u{ff}{echoed}").as_bytes());
            assert!(
                hit && !String::from_utf8_lossy(&bytes).contains("FAKE"),
                "{echoed}"
            );
        }
        // Values outside percent-encoding still have to match exactly.
        let (out, _) = scrub.text("DEMO%2Fkey%2BFAKE%3D");
        assert_eq!(out, "DEMO%2Fkey%2BFAKE%3D");
    }
}
