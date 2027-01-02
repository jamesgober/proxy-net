//! The transport seam: how the proxy reaches an endpoint.

use std::boxed::Box;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};
use std::vec::Vec;

use net_io::{
    ConnectOptions, MinRate, NetError, Phase, TcpConnection, UnixConnectOptions, UnixConnection,
};

use crate::core::{ErrorClass, TimeoutKind};
use crate::endpoint::EndpointAddr;
use crate::upstream::UnixPeer;

/// One connection to an upstream endpoint, as the forwarder uses it. Every
/// call takes a deadline; a call that passes it fails with a timeout.
///
/// Implement it for a transport of your own (an in-memory pair in tests, a
/// tunnel); [`TcpConnector`] gives the TCP one.
pub trait UpstreamIo: Send + 'static {
    /// Sends all of `bytes` by `deadline`.
    ///
    /// # Errors
    ///
    /// `Timeout(WriteIdle)`, `UpstreamReset`.
    fn send(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), ErrorClass>;

    /// Receives into `buf` by `deadline`; `Ok(0)` when the upstream closed.
    /// `kind` names the timeout reported when the deadline passes.
    ///
    /// # Errors
    ///
    /// `Timeout(kind)`, `UpstreamReset`.
    fn recv(
        &mut self,
        buf: &mut [u8],
        deadline: Instant,
        kind: TimeoutKind,
    ) -> Result<usize, ErrorClass>;

    /// True when the connection is open with nothing waiting, so a pooled
    /// connection may carry another request (a probe before every reuse).
    fn is_reusable(&mut self) -> bool;

    /// Closes the connection.
    fn close(&mut self);
}

/// Opens connections to endpoints.
pub trait Connector: Send + Sync + 'static {
    /// Connects to `endpoint` by `deadline` and sends `prelude` first (the
    /// PROXY protocol header, when the pool uses one; empty otherwise).
    ///
    /// # Errors
    ///
    /// `Connect`, `Tls`, `Timeout(Connect)`.
    fn connect(
        &self,
        endpoint: &EndpointAddr,
        prelude: &[u8],
        deadline: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass>;
}

/// TCP connections through net-io: happy eyeballs for names with several
/// addresses, the system resolver for host names, and net-io's deadlines. And
/// Unix sockets, once it is told who may listen there
/// ([`unix_peer`](TcpConnector::unix_peer)).
///
/// ```no_run
/// use std::time::{Duration, Instant};
/// use proxy_net::client::{Connector, TcpConnector};
/// let endpoint = proxy_net::Endpoint::parse("127.0.0.1:8080")?;
/// let conn = TcpConnector::new().connect(endpoint.addr(), b"", Instant::now() + Duration::from_secs(1));
/// # let _ = conn;
/// # Ok::<(), proxy_net::ConfigError>(())
/// ```
#[derive(Clone, Debug)]
pub struct TcpConnector {
    limits: net_io::Limits,
    guard_names: bool,
    unix_peer: Option<UnixPeer>,
}

/// Phase timeouts long enough that the per-call deadline always decides.
const LONG: Duration = Duration::from_secs(24 * 3600);

impl TcpConnector {
    /// A connector with net-io's phase timeouts set out of the way: every
    /// call's own deadline decides, and the minimum transfer rate is off
    /// (an upstream may legitimately trickle a long response).
    pub fn new() -> TcpConnector {
        let limits = net_io::Limits::builder()
            .read_timeout(LONG)
            .write_timeout(LONG)
            .idle_timeout(LONG)
            .min_rate(MinRate::off())
            .build()
            .unwrap_or_default();
        TcpConnector {
            limits,
            guard_names: false,
            unix_peer: None,
        }
    }

    /// Connects to Unix sockets too, when `peer` is who listens there (0.10).
    /// Without this they are refused.
    #[must_use]
    pub fn unix_peer(mut self, peer: UnixPeer) -> TcpConnector {
        self.unix_peer = Some(peer);
        self
    }

    /// A connector that resolves a name itself and dials only the addresses
    /// discovery would keep without an allowlist (D-079).
    pub(crate) fn guarding_names(mut self) -> TcpConnector {
        self.guard_names = true;
        self
    }
}

/// The addresses of `host:port` that discovery would keep without an
/// allowlist: no loopback, link-local, unspecified, multicast, or broadcast
/// address. Resolved with the system resolver, as net-io resolves.
pub(crate) fn guarded_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, ErrorClass> {
    let kept: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| ErrorClass::Connect)?
        .filter(|a| !super::discovery::special(a.ip()))
        .collect();
    if kept.is_empty() {
        return Err(ErrorClass::Connect);
    }
    Ok(kept)
}

impl Default for TcpConnector {
    fn default() -> TcpConnector {
        TcpConnector::new()
    }
}

fn connect_class(e: &NetError) -> ErrorClass {
    match e {
        NetError::TimedOut { .. } => ErrorClass::Timeout(TimeoutKind::Connect),
        _ => ErrorClass::Connect,
    }
}

impl TcpConnector {
    /// The TCP connection, with `prelude` sent.
    pub(crate) fn dial(
        &self,
        endpoint: &EndpointAddr,
        prelude: &[u8],
        deadline: Instant,
    ) -> Result<TcpConnection, ErrorClass> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorClass::Timeout(TimeoutKind::Connect));
        }
        let options = ConnectOptions::new()
            .timeout(left)
            .limits(self.limits.clone());
        let conn = match endpoint {
            EndpointAddr::Ip(addr) => TcpConnection::connect_with(*addr, options),
            EndpointAddr::Name { host, port } if self.guard_names => {
                TcpConnection::connect_with(&guarded_addrs(host, *port)?[..], options)
            }
            EndpointAddr::Name { host, port } => TcpConnection::connect_host(host, *port, options),
            // TLS over one is refused with the configuration.
            EndpointAddr::Unix(_) => return Err(ErrorClass::Connect),
        }
        .map_err(|e| connect_class(&e))?;
        let mut up = TcpUpstream { conn };
        if !prelude.is_empty() {
            up.send(prelude, deadline)
                .map_err(|_| ErrorClass::Connect)?;
        }
        Ok(up.conn)
    }
}

/// Connects to the socket at `path` by `deadline`, and goes on only when `peer`
/// is who listens there. Nothing is sent before that.
pub(crate) fn dial_unix(
    path: &str,
    peer: Option<UnixPeer>,
    limits: net_io::Limits,
    deadline: Instant,
) -> Result<UnixConnection, ErrorClass> {
    let peer = peer.ok_or(ErrorClass::UpstreamPeer)?;
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(ErrorClass::Timeout(TimeoutKind::Connect));
    }
    let options = UnixConnectOptions::new().timeout(left).limits(limits);
    let conn = UnixConnection::connect_with(path, options).map_err(|e| connect_class(&e))?;
    let (uid, gid) = match conn.peer_credentials() {
        Ok(c) => (c.uid, c.gid),
        Err(_) => (None, None),
    };
    if !peer.accepts(uid, gid) {
        conn.abort();
        return Err(ErrorClass::UpstreamPeer);
    }
    Ok(conn)
}

impl Connector for TcpConnector {
    fn connect(
        &self,
        endpoint: &EndpointAddr,
        prelude: &[u8],
        deadline: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
        if let EndpointAddr::Unix(path) = endpoint {
            let conn = dial_unix(path, self.unix_peer, self.limits.clone(), deadline)?;
            let mut up = UnixUpstream { conn };
            if !prelude.is_empty() {
                up.send(prelude, deadline)
                    .map_err(|_| ErrorClass::Connect)?;
            }
            return Ok(Box::new(up));
        }
        let conn = self.dial(endpoint, prelude, deadline)?;
        Ok(Box::new(TcpUpstream { conn }))
    }
}

/// A TCP connection to an upstream.
#[derive(Debug)]
pub struct TcpUpstream {
    conn: TcpConnection,
}

/// A connection to an upstream's Unix socket.
struct UnixUpstream {
    conn: UnixConnection,
}

fn io_class(e: &NetError, kind: TimeoutKind) -> ErrorClass {
    match e {
        NetError::TimedOut { .. } => ErrorClass::Timeout(kind),
        _ => ErrorClass::UpstreamReset,
    }
}

/// net-io's two kinds of connection have the same calls.
macro_rules! upstream_io {
    ($upstream:ty) => {
        impl UpstreamIo for $upstream {
            fn send(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), ErrorClass> {
                self.conn.set_phase(Phase::Sending);
                self.conn.set_exchange_deadline(Some(deadline));
                self.conn
                    .send_all(bytes)
                    .map_err(|e| io_class(&e, TimeoutKind::WriteIdle))
            }

            fn recv(
                &mut self,
                buf: &mut [u8],
                deadline: Instant,
                kind: TimeoutKind,
            ) -> Result<usize, ErrorClass> {
                self.conn.set_phase(Phase::Receiving);
                self.conn.set_exchange_deadline(Some(deadline));
                match self.conn.recv(buf) {
                    Ok(n) => Ok(n),
                    Err(NetError::Closed) => Ok(0),
                    Err(e) => Err(io_class(&e, kind)),
                }
            }

            fn is_reusable(&mut self) -> bool {
                matches!(self.conn.probe(), Ok(net_io::Health::Open))
            }

            fn close(&mut self) {
                let _ = self.conn.shutdown(std::net::Shutdown::Both);
            }
        }
    };
}

upstream_io!(TcpUpstream);
upstream_io!(UnixUpstream);

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use net_io::{NetError, UnixListener};

    use super::*;

    /// Who listens is checked before a byte goes out, on every system net-io
    /// has Unix sockets on. Windows does not tell the user: there only
    /// `any` passes.
    #[test]
    #[allow(clippy::print_stderr)]
    fn test_nothing_is_sent_before_the_listener_is_checked() {
        let path = std::env::temp_dir().join(std::format!("pn-{}.s", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            // An older Windows.
            Err(NetError::Unsupported { .. }) => return,
            Err(e) => panic!("{e}"),
        };
        let text = path.to_str().expect("a path in text");
        let soon = || Instant::now() + Duration::from_secs(10);
        let limits = net_io::Limits::default;
        let unasked = dial_unix(text, None, limits(), soon());
        assert!(matches!(unasked, Err(ErrorClass::UpstreamPeer)));
        let found = dial_unix(text, Some(UnixPeer::any()), limits(), soon()).expect("any");
        let uid = found.peer_credentials().ok().and_then(|c| c.uid);
        let mut met = vec![(UnixPeer::user(uid.map_or(1, |u| u + 1)), false)];
        met.extend(uid.map(|u| (UnixPeer::user(u), true)));
        met.push((UnixPeer::any(), true));
        let first = listener.accept_timeout(Duration::from_secs(20));
        let first = first.expect("accept").expect("the first");
        for (peer, good) in met {
            let endpoint = EndpointAddr::Unix(text.into());
            let connector = TcpConnector::new().unix_peer(peer);
            let made = connector.connect(&endpoint, b"PROXY", soon());
            // Without a limit this test did not end on macOS. Presumably a
            // connection closed before it is accepted is dropped there; that
            // is not confirmed. A refused one may be missing here, no other.
            let wait = Duration::from_secs(if good { 20 } else { 1 });
            let met = listener.accept_timeout(wait).expect("accept");
            let Some((mut server, _)) = met else {
                assert!(!good, "{peer:?} did not arrive");
                std::eprintln!("a refused connection did not arrive");
                assert!(matches!(made, Err(ErrorClass::UpstreamPeer)));
                continue;
            };
            let mut buf = [0u8; 16];
            match made {
                Ok(mut io) => {
                    assert!(good, "{peer:?}");
                    assert!(io.is_reusable());
                    assert_eq!(server.recv(&mut buf).expect("prelude"), 5);
                    server.send_all(b"hi").expect("send");
                    let n = io.recv(&mut buf, soon(), TimeoutKind::ReadIdle);
                    assert_eq!(n, Ok(2));
                    let past = Instant::now() + Duration::from_millis(30);
                    let none = io.recv(&mut buf, past, TimeoutKind::ReadIdle);
                    assert_eq!(none, Err(ErrorClass::Timeout(TimeoutKind::ReadIdle)));
                    drop(server);
                    assert!(!io.is_reusable());
                }
                Err(class) => {
                    assert!(!good, "{peer:?}");
                    assert_eq!(class, ErrorClass::UpstreamPeer);
                    // Closed, with nothing sent.
                    assert!(matches!(server.recv(&mut buf), Ok(0) | Err(_)));
                }
            }
        }
        drop((first, found, listener));
        let _ = std::fs::remove_file(&path);
        let gone = dial_unix(text, Some(UnixPeer::any()), limits(), soon());
        assert!(matches!(gone, Err(ErrorClass::Connect)));
    }
}
