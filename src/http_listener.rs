//! The TCP listener behind the HTTP servers (`muster ui`, `muster mcp --http`,
//! the OAuth callback).

use std::error::Error;
use std::io;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::OwnedFd;

/// `tiny_http::Server::http` without the wait between headers and body.
///
/// tiny_http writes the headers and the body of a reply separately. With
/// Nagle's algorithm on, the body then waits for the client to acknowledge the
/// headers, which clients delay by about 40 ms.
pub(crate) fn serve(
    addr: impl ToSocketAddrs,
) -> Result<tiny_http::Server, Box<dyn Error + Send + Sync>> {
    tiny_http::Server::from_listener(bind(addr)?, None)
}

/// Bind `addr` with `TCP_NODELAY`, which accepted connections inherit on Linux
/// and macOS. tiny_http does not hand out the connections it accepts, so the
/// listener is the only place to set it.
fn bind(addr: impl ToSocketAddrs) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(addr)?;
    // std offers `set_nodelay` on streams only; the option belongs to the
    // socket, so a second handle to the same one will do.
    let socket = TcpStream::from(OwnedFd::from(listener.try_clone()?));
    let _ = socket.set_nodelay(true);
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_connections_send_the_body_without_waiting() {
        let listener = bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert!(accepted.nodelay().unwrap());
    }

    #[test]
    fn a_taken_port_is_still_an_error() {
        let taken = bind("127.0.0.1:0").unwrap();
        let error = bind(taken.local_addr().unwrap()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }

    /// `Server::http` would bring the wait back, and only a timing test over
    /// the wire could tell.
    #[test]
    fn servers_use_this_listener() {
        for source in [
            include_str!("mcp/http.rs"),
            include_str!("web/mod.rs"),
            include_str!("connections/loopback.rs"),
        ] {
            assert!(source.contains("http_listener::serve("));
            assert!(!source.contains("Server::http("));
        }
    }
}
