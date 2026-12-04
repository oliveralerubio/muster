//! The real network transport: DNS resolution checked against SSRF rules,
//! the connection pinned to the checked addresses, no proxy, no automatic
//! redirects, a total timeout and a response size cap.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};

use super::{Inbound, Limits, Outbound, Transport, TransportError};

/// Where an address sits for SSRF purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpClass {
    Public,
    /// Loopback, RFC 1918, CGNAT, unique local IPv6: reachable only with
    /// `private_network = true`.
    Private,
    /// Never reachable: unspecified, link-local (cloud metadata lives there),
    /// multicast, broadcast, documentation and reserved ranges.
    Blocked,
}

/// Classify one address. IPv4-mapped and IPv4-compatible IPv6 addresses are
/// classified as the IPv4 address they carry.
pub fn classify(ip: IpAddr) -> IpClass {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify_v4(v4);
            }
            let segments = v6.segments();
            if v6.is_unspecified() || v6.is_multicast() {
                return IpClass::Blocked;
            }
            if v6.is_loopback() {
                return IpClass::Private;
            }
            // fe80::/10 link-local.
            if segments[0] & 0xffc0 == 0xfe80 {
                return IpClass::Blocked;
            }
            // fd00:ec2::254 (AWS metadata over IPv6) sits inside fc00::/7.
            if v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254) {
                return IpClass::Blocked;
            }
            // fc00::/7 unique local.
            if segments[0] & 0xfe00 == 0xfc00 {
                return IpClass::Private;
            }
            // ::/96 IPv4-compatible, 64:ff9b::/96 NAT64, 2001:db8::/32 docs.
            if segments[..6] == [0; 6] {
                return IpClass::Blocked;
            }
            if segments[0] == 0x64 && segments[1] == 0xff9b {
                let v4 = Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                );
                return classify_v4(v4);
            }
            if segments[0] == 0x2001 && segments[1] == 0xdb8 {
                return IpClass::Blocked;
            }
            IpClass::Public
        }
    }
}

fn classify_v4(ip: Ipv4Addr) -> IpClass {
    let [a, b, c, _] = ip.octets();
    if ip.is_unspecified()
        || a == 0
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || a >= 240
        || ip.is_documentation()
        // 192.0.0.0/24 IETF protocol assignments (Oracle metadata 192.0.0.192).
        || (a == 192 && b == 0 && c == 0)
        // 100.100.100.200 Alibaba metadata, inside CGNAT but never a target.
        || ip == Ipv4Addr::new(100, 100, 100, 200)
        // 198.18.0.0/15 benchmarking.
        || (a == 198 && (b & 0xfe) == 18)
    {
        return IpClass::Blocked;
    }
    if ip.is_loopback() || ip.is_private() || (a == 100 && (b & 0xc0) == 64) {
        return IpClass::Private;
    }
    IpClass::Public
}

/// Metadata host names refused before any lookup.
fn is_metadata_name(host: &str) -> bool {
    matches!(
        host,
        "metadata.google.internal" | "metadata" | "metadata.azure.internal"
    ) || host.ends_with(".internal.metadata")
}

/// The production transport.
#[derive(Debug, Default, Clone, Copy)]
pub struct HttpTransport;

/// Resolver that hands ureq exactly the addresses already checked.
#[cfg(feature = "native")]
#[derive(Debug)]
struct Pinned(Vec<SocketAddr>);

#[cfg(feature = "native")]
impl ureq::unversioned::resolver::Resolver for Pinned {
    fn resolve(
        &self,
        _uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let mut out = self.empty();
        for addr in self.0.iter().take(16) {
            out.push(*addr);
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}

fn error(code: &'static str, message: impl Into<String>) -> TransportError {
    TransportError {
        code,
        message: message.into(),
    }
}

/// Resolve `host:port` and keep only addresses the request may reach.
pub fn checked_addresses(request: &Outbound) -> Result<Vec<SocketAddr>, TransportError> {
    if is_metadata_name(&request.host) {
        return Err(error(
            "fetch_destination_blocked",
            format!(
                "{} is a cloud metadata endpoint and is never fetched",
                request.host
            ),
        ));
    }
    let resolved: Vec<SocketAddr> = match request.host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, request.port)],
        Err(_) => (request.host.as_str(), request.port)
            .to_socket_addrs()
            .map_err(|e| {
                error(
                    "fetch_dns_failed",
                    format!("cannot resolve {}: {e}", request.host),
                )
            })?
            .collect(),
    };
    if resolved.is_empty() {
        return Err(error(
            "fetch_dns_failed",
            format!("{} has no addresses", request.host),
        ));
    }
    // Every address must pass: a name that mixes public and private
    // addresses is how DNS rebinding reaches internal services.
    for addr in &resolved {
        match classify(addr.ip()) {
            IpClass::Blocked => {
                return Err(error(
                    "fetch_destination_blocked",
                    format!(
                        "{} resolves to {}, a link-local, metadata or reserved address that \
                         is never fetched",
                        request.host,
                        addr.ip()
                    ),
                ))
            }
            IpClass::Private if !request.private_network => {
                return Err(error(
                    "fetch_destination_private",
                    format!(
                        "{} resolves to {}, a loopback or private address; the secret's rule \
                         needs `private_network = true` for that",
                        request.host,
                        addr.ip()
                    ),
                ))
            }
            IpClass::Public if !request.https => {
                return Err(error(
                    "fetch_https_required",
                    format!(
                        "{} is a public address: credentials only travel to it over https://",
                        request.host
                    ),
                ))
            }
            _ => {}
        }
    }
    Ok(resolved)
}

#[cfg(feature = "native")]
impl Transport for HttpTransport {
    fn send(&self, request: &Outbound, limits: &Limits) -> Result<Inbound, TransportError> {
        let started = crate::platform::time::Instant::now();
        // The system resolver has no timeout of its own: resolve on a
        // thread and give up when the call's time is spent. The copy holds
        // only the destination, never the credential.
        let lookup = Outbound {
            method: String::new(),
            // The URL can carry the credential (query injection).
            url: String::new(),
            https: request.https,
            host: request.host.clone(),
            port: request.port,
            headers: Vec::new(),
            body: None,
            private_network: request.private_network,
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(checked_addresses(&lookup));
        });
        let addresses = receiver
            .recv_timeout(limits.timeout)
            .map_err(|_| timeout())??;
        let remaining = limits.timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(timeout());
        }
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(remaining))
            .max_response_header_size(64 * 1024)
            .user_agent(concat!("muster/", env!("CARGO_PKG_VERSION")))
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            Pinned(addresses),
        );
        let mut builder = ureq::http::Request::builder()
            .method(request.method.as_str())
            .uri(request.url.as_str());
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let body = request.body.clone().unwrap_or_default();
        let http_request = builder
            .body(body)
            .map_err(|e| error("fetch_invalid_request", format!("invalid request: {e}")))?;
        let mut response = agent.run(http_request).map_err(map_error)?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let max = limits.max_response_bytes as u64;
        let mut body = Vec::new();
        response
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .reader()
            .take(max + 1)
            .read_to_end(&mut body)
            .map_err(|e| match e.downcast::<ureq::Error>() {
                Ok(inner) => map_error(inner),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => timeout(),
                Err(e) => error("fetch_failed", format!("reading the response failed: {e}")),
            })?;
        if body.len() as u64 > max {
            return Err(error(
                "fetch_response_too_large",
                format!(
                    "the response is larger than the {} byte limit; ask for less (a range, a \
                     page, a filter) or raise --max-response-bytes",
                    limits.max_response_bytes
                ),
            ));
        }
        Ok(Inbound {
            status,
            headers,
            body,
        })
    }
}

#[cfg(feature = "native")]
fn timeout() -> TransportError {
    error(
        "fetch_timeout",
        "the upstream did not answer within the fetch timeout",
    )
}

#[cfg(feature = "native")]
fn map_error(e: ureq::Error) -> TransportError {
    match e {
        ureq::Error::Timeout(_) => timeout(),
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => timeout(),
        ureq::Error::HostNotFound => error("fetch_dns_failed", "the host was not found"),
        ureq::Error::BodyExceedsLimit(_) => error(
            "fetch_response_too_large",
            "the response is larger than the limit",
        ),
        other => error("fetch_failed", format!("the request failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ssrf_ranges() {
        let class = |s: &str| classify(s.parse().unwrap());
        for public in ["8.8.8.8", "140.82.112.5", "2606:4700::1111"] {
            assert_eq!(class(public), IpClass::Public, "{public}");
        }
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "::1",
            "fd12::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert_eq!(class(private), IpClass::Private, "{private}");
        }
        for blocked in [
            "0.0.0.0",
            "169.254.169.254",
            "fe80::1",
            "fd00:ec2::254",
            "100.100.100.200",
            "192.0.0.192",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::ffff:169.254.169.254",
            "::7f00:1",
        ] {
            assert_eq!(class(blocked), IpClass::Blocked, "{blocked}");
        }
    }
}
