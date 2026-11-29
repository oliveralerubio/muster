//! Usage rules: where a secret may go and how it is attached.
//!
//! A rule comes from the service catalog (`service = "github"`) or from a
//! hand-written `[secrets."<ref>".fetch]` table. This module parses target
//! URLs strictly and matches them against the rule; it never touches the
//! network.

use std::net::IpAddr;

use crate::manifest::{FetchRule, SecretPolicy};

use super::services::{self, Inject};
use super::BrokerError;

/// Methods `secret_fetch` sends.
pub const METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// How the credential travels in the outgoing request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Injection {
    /// `<name>: <format with {value}>`.
    Header { name: String, format: String },
    /// Bearer, or the raw value when it starts with one of these prefixes.
    BearerUnlessPrefixed { raw_prefixes: Vec<String> },
    /// `?<name>=<value>`.
    Query(String),
    /// `Authorization: Basic base64(<user>:<value>)`.
    Basic(String),
}

impl Injection {
    /// The header the credential occupies, which an agent may never set.
    pub fn header_name(&self) -> Option<&str> {
        match self {
            Self::Header { name, .. } => Some(name),
            Self::BearerUnlessPrefixed { .. } | Self::Basic(_) => Some("Authorization"),
            Self::Query(_) => None,
        }
    }
}

/// A resolved usage rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// `github`, or `fetch` for a hand-written rule.
    pub source: String,
    pub hosts: Vec<String>,
    pub methods: Vec<String>,
    pub paths: Vec<String>,
    pub injection: Injection,
    pub private_network: bool,
}

/// The rule of a policy: its catalog service, else its `fetch` table.
pub fn resolve(policy: &SecretPolicy) -> Option<Rule> {
    // A connection's `service` may name an OAuth provider outside this
    // catalog; its `fetch` table is the rule then (see `validate_policy`).
    if let Some(service) = policy.service.as_deref().and_then(services::find) {
        let injection = match service.inject {
            Inject::Bearer => Injection::Header {
                name: "Authorization".into(),
                format: "Bearer {value}".into(),
            },
            Inject::Header { name, prefix } => Injection::Header {
                name: name.into(),
                format: format!("{prefix}{{value}}"),
            },
            Inject::BearerUnlessPrefixed { raw_prefixes } => Injection::BearerUnlessPrefixed {
                raw_prefixes: raw_prefixes.iter().map(|p| (*p).to_owned()).collect(),
            },
        };
        return Some(Rule {
            source: service.id.into(),
            hosts: service.hosts.iter().map(|h| (*h).to_owned()).collect(),
            methods: Vec::new(),
            paths: service.paths.iter().map(|p| (*p).to_owned()).collect(),
            injection,
            private_network: false,
        });
    }
    let fetch = policy.fetch.as_ref()?;
    Some(Rule {
        source: "fetch".into(),
        hosts: fetch.hosts.iter().map(|h| h.to_ascii_lowercase()).collect(),
        methods: fetch
            .methods
            .iter()
            .map(|m| m.to_ascii_uppercase())
            .collect(),
        paths: fetch.paths.clone(),
        injection: fetch_injection(fetch),
        private_network: fetch.private_network,
    })
}

fn fetch_injection(fetch: &FetchRule) -> Injection {
    if let Some(name) = &fetch.query {
        Injection::Query(name.clone())
    } else if let Some(user) = &fetch.basic_user {
        Injection::Basic(user.clone())
    } else {
        Injection::Header {
            name: fetch
                .header
                .clone()
                .unwrap_or_else(|| "Authorization".into()),
            format: fetch
                .format
                .clone()
                .unwrap_or_else(|| "Bearer {value}".into()),
        }
    }
}

/// Manifest validation of the `service` and `fetch` keys of one policy.
pub fn validate_policy(policy: &SecretPolicy) -> Result<(), String> {
    if let Some(id) = &policy.service {
        if services::find(id).is_none() {
            let ids: Vec<&str> = services::SERVICES.iter().map(|s| s.id).collect();
            let hint = crate::manifest::closest(id, &ids)
                .map(|c| format!("; did you mean `{c}`?"))
                .unwrap_or_default();
            return Err(format!(
                "unknown service `{id}` (known: {}){hint} For another service, write a \
                 [secrets.\"<ref>\".fetch] rule with its hosts",
                services::known_ids()
            ));
        }
        if policy.fetch.is_some() {
            return Err("use either `service` or a `fetch` rule, not both".into());
        }
    }
    let Some(fetch) = &policy.fetch else {
        return Ok(());
    };
    if fetch.hosts.is_empty() {
        return Err("fetch.hosts must list at least one host".into());
    }
    for host in &fetch.hosts {
        validate_host_pattern(host).map_err(|e| format!("fetch.hosts: {e}"))?;
    }
    for method in &fetch.methods {
        if !METHODS.contains(&method.to_ascii_uppercase().as_str()) {
            return Err(format!(
                "fetch.methods: unknown method `{method}` (known: {})",
                METHODS.join(", ")
            ));
        }
    }
    for path in &fetch.paths {
        if !path.starts_with('/') || path.chars().any(|c| c.is_control() || c == ' ') {
            return Err(format!(
                "fetch.paths: `{path}` must start with `/` and have no spaces"
            ));
        }
    }
    let ways = usize::from(fetch.query.is_some())
        + usize::from(fetch.basic_user.is_some())
        + usize::from(fetch.header.is_some() || fetch.format.is_some());
    if ways > 1 {
        return Err("fetch: choose one of header/format, query or basic_user".into());
    }
    if let Some(header) = &fetch.header {
        if !is_token(header) || is_hop_or_reserved(header) {
            return Err(format!(
                "fetch.header: `{header}` is not a usable header name"
            ));
        }
    }
    if let Some(format) = &fetch.format {
        if format.matches("{value}").count() != 1 || format.chars().any(char::is_control) {
            return Err("fetch.format must contain `{value}` exactly once".into());
        }
    }
    if let Some(query) = &fetch.query {
        if query.is_empty()
            || !query
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(format!(
                "fetch.query: `{query}` is not a usable parameter name"
            ));
        }
    }
    if let Some(user) = &fetch.basic_user {
        if user.contains(':') || user.chars().any(char::is_control) {
            return Err("fetch.basic_user must not contain `:`".into());
        }
    }
    Ok(())
}

/// `host`, `*.domain` or either with `:port`.
pub fn validate_host_pattern(pattern: &str) -> Result<(), String> {
    let (host, port) = split_host_port(pattern)
        .ok_or_else(|| format!("`{pattern}` is not a host or host:port"))?;
    if port == Some(0) {
        return Err(format!("`{pattern}`: port 0"));
    }
    let name = host.strip_prefix("*.").unwrap_or(host);
    let literal = host.starts_with('[') || host.parse::<IpAddr>().is_ok();
    if literal && host.starts_with("*.") {
        return Err(format!("`{pattern}`: a wildcard needs a domain name"));
    }
    if !literal && (!is_dns_name(name) || (host.starts_with("*.") && !name.contains('.'))) {
        return Err(format!("`{pattern}` is not a valid host name"));
    }
    Ok(())
}

/// A parsed, normalized target URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub https: bool,
    /// Lowercase name, or the literal IP (IPv6 without brackets).
    pub host: String,
    pub port: u16,
    /// Path, never empty, never with dot segments.
    pub path: String,
    /// Raw query string without `?`.
    pub query: Option<String>,
}

impl Target {
    pub fn default_port(&self) -> bool {
        self.port == if self.https { 443 } else { 80 }
    }

    /// `host` or `host:port` (non-default port), as written in rules.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub fn origin(&self) -> String {
        format!(
            "{}://{}",
            if self.https { "https" } else { "http" },
            self.authority()
        )
    }

    pub fn url(&self) -> String {
        match &self.query {
            Some(q) => format!("{}{}?{q}", self.origin(), self.path),
            None => format!("{}{}", self.origin(), self.path),
        }
    }

    pub fn ip(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }
}

fn invalid_url(url: &str, why: &str) -> BrokerError {
    BrokerError::denied(
        "fetch_invalid_url",
        format!("cannot fetch `{}`: {why}", short(url)),
        Some("Pass an absolute https:// URL without user info.".into()),
    )
}

fn short(text: &str) -> String {
    text.chars().take(200).collect()
}

/// Parse an absolute `http(s)://` URL strictly: no user info, ASCII host,
/// no dot segments or encoded separators in the path.
pub fn parse_url(url: &str) -> Result<Target, BrokerError> {
    if url.chars().any(|c| c.is_control() || c == ' ' || c == '\\') {
        return Err(invalid_url(
            url,
            "it contains spaces, backslashes or control characters",
        ));
    }
    let (https, rest) = if let Some(rest) = strip_prefix_ci(url, "https://") {
        (true, rest)
    } else if let Some(rest) = strip_prefix_ci(url, "http://") {
        (false, rest)
    } else {
        return Err(invalid_url(
            url,
            "only http:// and https:// URLs are fetched",
        ));
    };
    let rest = rest.split('#').next().unwrap_or("");
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return Err(invalid_url(url, "user info in URLs is refused"));
    }
    let (host, port) =
        split_host_port(authority).ok_or_else(|| invalid_url(url, "the host is not valid"))?;
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.parse::<IpAddr>().is_err() && !is_dns_name(&host) {
        return Err(invalid_url(
            url,
            "the host is not a valid ASCII name or IP address",
        ));
    }
    let port = port.unwrap_or(if https { 443 } else { 80 });
    if port == 0 {
        return Err(invalid_url(url, "port 0"));
    }
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q.to_owned())),
        None => (tail, None),
    };
    let path = if path.is_empty() { "/" } else { path };
    let lower = path.to_ascii_lowercase();
    if ["%2e", "%2f", "%5c", "%00"]
        .iter()
        .any(|e| lower.contains(e))
        || path.split('/').any(|s| s == "." || s == "..")
    {
        return Err(
            invalid_url(url, "the path has dot segments or encoded separators")
                .with_code("fetch_path_not_allowed"),
        );
    }
    Ok(Target {
        https,
        host,
        port,
        path: path.to_owned(),
        query,
    })
}

/// Resolve a `Location` value against the current target.
pub fn join(base: &Target, location: &str) -> Result<Target, BrokerError> {
    let location = location.split('#').next().unwrap_or("");
    if location.is_empty() {
        return parse_url(&base.url());
    }
    if location.starts_with('?') {
        // A query-only reference keeps the base path (RFC 3986 5.2.2).
        return parse_url(&format!("{}{}{location}", base.origin(), base.path));
    }
    if location.contains("://") {
        return parse_url(location);
    }
    if let Some(rest) = location.strip_prefix("//") {
        let scheme = if base.https { "https" } else { "http" };
        return parse_url(&format!("{scheme}://{rest}"));
    }
    let path = if location.starts_with('/') {
        location.to_owned()
    } else {
        let dir = base.path.rsplit_once('/').map_or("", |(d, _)| d);
        format!("{dir}/{location}")
    };
    parse_url(&format!("{}{path}", base.origin()))
}

impl Rule {
    pub fn allows_host(&self, target: &Target) -> bool {
        self.hosts
            .iter()
            .any(|pattern| host_matches(pattern, target))
    }

    pub fn allows_method(&self, method: &str) -> bool {
        self.methods.is_empty() || self.methods.iter().any(|m| m == method)
    }

    pub fn allows_path(&self, path: &str) -> bool {
        self.paths.is_empty()
            || self
                .paths
                .iter()
                .any(|p| glob(p.as_bytes(), path.as_bytes()))
    }
}

fn host_matches(pattern: &str, target: &Target) -> bool {
    let Some((host, port)) = split_host_port(pattern) else {
        return false;
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let port_ok = match port {
        Some(p) => p == target.port,
        None => target.default_port(),
    };
    let host_ok = match host.strip_prefix("*.") {
        Some(domain) => target
            .host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.')),
        None => host == target.host,
    };
    port_ok && host_ok
}

/// `*` matches within one path segment, `**` across segments.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) if rest.first() == Some(&b'*') => {
            let rest = &rest[1..];
            (0..=text.len()).any(|i| glob(rest, &text[i..]))
        }
        Some((b'*', rest)) => {
            let segment = text.iter().position(|&c| c == b'/').unwrap_or(text.len());
            (0..=segment).any(|i| glob(rest, &text[i..]))
        }
        Some((c, rest)) => text.first() == Some(c) && glob(rest, &text[1..]),
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    // `get` instead of slicing: `text` may have a multibyte character there.
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

/// `host`, `[v6]`, with an optional `:port`.
fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty() {
        return None;
    }
    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let (host, rest) = authority.split_at(close + 1);
        host[1..close].parse::<std::net::Ipv6Addr>().ok()?;
        return match rest.strip_prefix(':') {
            Some(port) => Some((host, Some(port.parse().ok()?))),
            None if rest.is_empty() => Some((host, None)),
            None => None,
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Some((host, Some(port.parse().ok()?))),
        Some(_) => None,
        None => Some((authority, None)),
    }
}

fn is_dns_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// An RFC 9110 token (header names, methods).
pub fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Headers an agent may never set: connection management, framing, routing
/// and proxy credentials.
pub fn is_hop_or_reserved(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "upgrade"
            | "expect"
            | "forwarded"
            | "x-forwarded-for"
            | "x-forwarded-host"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str) -> Target {
        parse_url(url).unwrap()
    }

    #[test]
    fn a_multibyte_character_at_the_scheme_offset_is_an_error_not_a_panic() {
        for url in ["abcdefg\u{20ac}x", "http\u{e9}://x", "\u{1f600}\u{1f600}"] {
            assert!(parse_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_query_only_location_keeps_the_path() {
        let base = target("https://api.example.com/v1/items?page=1");
        let next = join(&base, "?page=2").unwrap();
        assert_eq!(next.path, "/v1/items");
        assert_eq!(next.query.as_deref(), Some("page=2"));
        let same = join(&base, "#top").unwrap();
        assert_eq!(same.path, "/v1/items");
        assert_eq!(join(&base, "other").unwrap().path, "/v1/other");
    }

    #[test]
    fn parses_strictly() {
        let t = target("HTTPS://API.GitHub.com/user?x=1#frag");
        assert_eq!(
            (t.https, t.host.as_str(), t.port),
            (true, "api.github.com", 443)
        );
        assert_eq!(
            (t.path.as_str(), t.query.as_deref()),
            ("/user", Some("x=1"))
        );
        assert_eq!(target("http://[::1]:8080").authority(), "[::1]:8080");
        for bad in [
            "ftp://x",
            "https://user:pw@host/",
            "https://host/a/../b",
            "https://host/a%2fb",
            "https://hö.st/",
            "https://host:0/",
            "https://host/ a",
            "https://host\\@evil/",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hosts_ports_and_wildcards() {
        let rule = Rule {
            source: "fetch".into(),
            hosts: vec!["*.example.com".into(), "127.0.0.1:8080".into()],
            methods: vec![],
            paths: vec![],
            injection: Injection::Query("k".into()),
            private_network: false,
        };
        assert!(rule.allows_host(&target("https://a.example.com/")));
        assert!(rule.allows_host(&target("https://a.b.example.com/")));
        assert!(!rule.allows_host(&target("https://example.com/")));
        assert!(!rule.allows_host(&target("https://evilexample.com/")));
        assert!(!rule.allows_host(&target("https://a.example.com:8443/")));
        assert!(rule.allows_host(&target("http://127.0.0.1:8080/")));
        assert!(!rule.allows_host(&target("http://127.0.0.1/")));
    }

    #[test]
    fn path_globs() {
        assert!(glob(b"/redirect-*", b"/redirect-same"));
        assert!(!glob(b"/api/*", b"/api/a/b"));
        assert!(glob(b"/api/**", b"/api/a/b"));
        assert!(glob(b"/echo", b"/echo"));
        assert!(!glob(b"/echo", b"/echo/x"));
    }

    #[test]
    fn redirects_resolve_relative_locations() {
        let base = target("https://h.example/a/b?q");
        assert_eq!(join(&base, "/c").unwrap().url(), "https://h.example/c");
        assert_eq!(join(&base, "c").unwrap().url(), "https://h.example/a/c");
        assert_eq!(join(&base, "//o.example/x").unwrap().host, "o.example");
    }
}
