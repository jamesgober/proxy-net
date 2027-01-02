//! The WebSocket bridge (feature `ws`): serve-net terminates the client's
//! WebSocket, ws-net opens a new one to the upstream, and every message is
//! parsed on one side and written again on the other. No frame passes
//! through as raw bytes, and a tunnel opens only after the upstream's
//! genuine 101 with the accept key for the key the proxy sent (T-11).
//!
//! Toward a pool with TLS (`wss`), the session sits under the same lock as
//! the upstream WebSocket state, and the reading thread hands it ciphertext
//! from its own clone of the socket; see `client::split`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serve_net::{ConnectionId, Envelope, WebSocketConn, WebSocketService, WsMessage, WsSender};
use ws_net::{ClientHandshake, Connection, Event, HeadReader, ServerHandshake};

use crate::client::forward::prelude;
use crate::client::runtime::Runtime;
use crate::core::account::{Reached, Then};
use crate::core::balance::WebSocketHold;
use crate::core::{
    ErrorClass, FieldList, ForwardFacts, LimitKind, Outcome, RefusalKind, request_fields,
};
use crate::endpoint::EndpointAddr;
use crate::pool::PoolConfig;

/// Fields ws-net writes itself on the upstream handshake.
const OWN: &[&str] = &[
    "host",
    "upgrade",
    "connection",
    "origin",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
];

/// The most distinct subprotocol names the bridge answers with. serve-net
/// takes the chosen name as `&'static str`, so each new one is kept for the
/// life of the process; the cap bounds that memory.
const MAX_PROTOCOLS: usize = 64;

fn intern(name: &str) -> Option<&'static str> {
    static NAMES: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(n) = names.iter().find(|n| **n == name) {
        return Some(n);
    }
    if names.len() >= MAX_PROTOCOLS {
        return None;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    names.push(leaked);
    Some(leaked)
}

/// The upstream's socket: TCP, or a Unix socket.
enum Sock {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

/// The same call on either kind.
macro_rules! each {
    ($sock:expr, $s:ident => $call:expr) => {
        match $sock {
            Sock::Tcp($s) => $call,
            #[cfg(unix)]
            Sock::Unix($s) => $call,
        }
    };
}

impl Sock {
    fn try_clone(&self) -> std::io::Result<Sock> {
        Ok(match self {
            Sock::Tcp(s) => Sock::Tcp(s.try_clone()?),
            #[cfg(unix)]
            Sock::Unix(s) => Sock::Unix(s.try_clone()?),
        })
    }

    fn set_read_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
        each!(self, s => s.set_read_timeout(d))
    }

    fn set_write_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
        each!(self, s => s.set_write_timeout(d))
    }

    fn shutdown(&self) {
        let _ = each!(self, s => s.shutdown(std::net::Shutdown::Both));
    }

    /// The TCP stream, for TLS: a Unix socket has none.
    #[cfg(feature = "tls")]
    fn tcp(&self) -> Option<&TcpStream> {
        match self {
            Sock::Tcp(s) => Some(s),
            #[cfg(unix)]
            Sock::Unix(_) => None,
        }
    }
}

impl Read for &Sock {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        each!(self, s => { let mut s = s; s.read(buf) })
    }
}

impl Write for &Sock {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        each!(self, s => { let mut s = s; s.write(buf) })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        each!(self, s => { let mut s = s; s.flush() })
    }
}

/// The write side of the upstream socket, with TLS on it for a pool that
/// has TLS.
enum Wire {
    Plain(Sock),
    #[cfg(feature = "tls")]
    Tls(Sock, Box<crate::client::split::TlsHalf>),
}

impl Wire {
    /// The plaintext in bytes read from the socket, and whether the peer
    /// ended TLS.
    fn absorb<'a>(&'a mut self, read: &'a [u8]) -> std::io::Result<(&'a [u8], bool)> {
        match self {
            Wire::Plain(_) => Ok((read, false)),
            #[cfg(feature = "tls")]
            Wire::Tls(w, half) => half.absorb(read, &mut &*w),
        }
    }

    /// Sends from `bytes`: how many went, or 0 when TLS must read more first.
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(w) => (&*w).write_all(bytes).map(|()| bytes.len()),
            #[cfg(feature = "tls")]
            Wire::Tls(w, half) => half.send(bytes, &mut &*w),
        }
    }

    /// Ends the connection (`close_notify` first with TLS).
    fn shutdown(&mut self) {
        match self {
            Wire::Plain(w) => w.shutdown(),
            #[cfg(feature = "tls")]
            Wire::Tls(w, half) => {
                half.close(&mut &*w);
                w.shutdown();
            }
        }
    }
}

/// An upstream WebSocket that passed its handshake, waiting for serve-net's
/// 101 to the client.
struct Pending {
    read: Sock,
    wire: Wire,
    conn: Connection,
    idle: Duration,
    write_idle: Duration,
    /// The endpoint's count of open WebSockets holds this one. Last, so the
    /// socket closes before the count goes down.
    hold: WebSocketHold,
}

/// A bridged connection in both directions.
struct Live {
    /// The upstream connection's state and the socket's write side.
    out: Mutex<(Connection, Wire)>,
    /// Signalled after each read from the upstream, for a send that TLS held
    /// until more input arrived.
    fed: Condvar,
    write_idle: Duration,
    closed: AtomicBool,
    code: AtomicU32,
    /// Declared after `out`, so the socket closes before the count goes down.
    _hold: WebSocketHold,
}

/// Open bridges, by the client connection.
#[derive(Default)]
pub(crate) struct Bridges {
    pending: Mutex<HashMap<ConnectionId, Pending>>,
    live: Mutex<HashMap<ConnectionId, Arc<Live>>>,
}

impl Bridges {
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashMap<ConnectionId, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_live(&self) -> std::sync::MutexGuard<'_, HashMap<ConnectionId, Arc<Live>>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The client's connection does not become a WebSocket: closes the one
    /// opened to the upstream for it.
    pub(crate) fn forget(&self, connection: ConnectionId) {
        let gone = self.lock_pending().remove(&connection);
        drop(gone);
    }
}

/// Connects to the endpoint. The listener behind a Unix socket is checked first
/// ([`Pool::unix_peer`](crate::Pool::unix_peer)), as for any request.
fn dial(addr: &EndpointAddr, pool: &PoolConfig, deadline: Instant) -> Result<Sock, ErrorClass> {
    let guard = pool.guards_names();
    let addrs: Vec<SocketAddr> = match addr {
        EndpointAddr::Ip(a) => vec![*a],
        EndpointAddr::Name { host, port } if guard => {
            crate::client::connector::guarded_addrs(host, *port)?
        }
        EndpointAddr::Name { host, port } => (&**host, *port)
            .to_socket_addrs()
            .map_err(|_| ErrorClass::Connect)?
            .collect(),
        #[cfg(unix)]
        EndpointAddr::Unix(path) => {
            let limits = net_io::Limits::default();
            let conn =
                crate::client::connector::dial_unix(path, pool.unix_peer(), limits, deadline)?;
            let peer = pool.unix_peer();
            return conn
                .into_std_if(|c| peer.is_some_and(|p| p.accepts(c.uid, c.gid)))
                .map(Sock::Unix)
                .map_err(|_| ErrorClass::UpstreamPeer);
        }
        // Refused when the configuration was built.
        #[cfg(not(unix))]
        EndpointAddr::Unix(_) => return Err(ErrorClass::UpstreamPeer),
    };
    for a in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Ok(s) = TcpStream::connect_timeout(&a, left) {
            let _ = s.set_nodelay(true);
            return Ok(Sock::Tcp(s));
        }
    }
    Err(ErrorClass::Connect)
}

/// Reads once from the upstream within `deadline` and appends the
/// plaintext to `into`.
fn read_more(
    read: &Sock,
    wire: &mut Wire,
    into: &mut Vec<u8>,
    deadline: Instant,
) -> Result<(), ErrorClass> {
    let timeout = ErrorClass::Timeout(crate::core::TimeoutKind::ResponseHead);
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(timeout);
    }
    read.set_read_timeout(Some(left))
        .map_err(|_| ErrorClass::UpstreamReset)?;
    let mut chunk = [0u8; 2048];
    let mut reader = read;
    let n = match reader.read(&mut chunk) {
        Ok(0) => return Err(ErrorClass::UpstreamReset),
        Ok(n) => n,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Err(timeout);
        }
        Err(_) => return Err(ErrorClass::UpstreamReset),
    };
    let (plain, closed) = wire.absorb(&chunk[..n]).map_err(|_| ErrorClass::Tls)?;
    if closed && plain.is_empty() {
        return Err(ErrorClass::UpstreamReset);
    }
    into.extend_from_slice(plain);
    Ok(())
}

/// What `open` needs from the client's request.
pub(crate) struct Upgrade<'a> {
    pub fields: Vec<(&'a str, &'a [u8])>,
    pub method: &'a [u8],
    /// The target as received.
    pub received: &'a str,
    pub target: &'a [u8],
    pub host: &'a [u8],
    pub client: Option<SocketAddr>,
    pub https: bool,
    pub peer: Option<SocketAddr>,
    pub hops: u8,
}

impl Upgrade<'_> {
    /// Whether serve-net will accept it: the same check it makes, so that no
    /// endpoint is chosen for one that it refuses.
    pub(crate) fn is_valid(&self) -> bool {
        ServerHandshake::from_request("GET", self.received, self.fields.iter().copied()).is_ok()
    }
}

/// The status of a response head that is not a 101.
fn declined(head: &[u8]) -> Option<u16> {
    let rest = head.strip_prefix(b"HTTP/1.")?;
    let code = rest.get(2..5)?;
    let status = std::str::from_utf8(code).ok()?.parse().ok()?;
    (rest.get(1) == Some(&b' ') && status != 101).then_some(status)
}

/// Opens the upstream WebSocket for a client's upgrade on `route`: picks an
/// endpoint, connects, sends a fresh handshake (the client's subprotocols
/// offered, no extensions), and checks the upstream's 101 and accept key.
/// Returns the subprotocol the upstream chose.
pub(crate) fn open(
    bridges: &Bridges,
    rt: &Runtime,
    route: usize,
    pool: usize,
    up: &Upgrade<'_>,
    connection: ConnectionId,
) -> Result<Option<&'static str>, ErrorClass> {
    let (Some(r), Some(cfg), Some(prt)) = (
        rt.config.routes().get(route),
        rt.config.pool_at(pool),
        rt.pools.get(pool),
    ) else {
        return Err(ErrorClass::NoEndpoint);
    };
    #[cfg(feature = "tls")]
    let tls = prt.tls.clone();
    #[cfg(not(feature = "tls"))]
    if cfg.tls().is_some() {
        // Refused when the configuration was built; never in the clear.
        return Err(ErrorClass::Tls);
    }
    let (id, hold) = prt
        .balancer
        .choose_websocket(|| rt.tick())
        .ok_or(ErrorClass::NoEndpoint)?;
    let endpoint = cfg
        .endpoints()
        .get(id.index())
        .ok_or(ErrorClass::NoEndpoint)?;
    let timeouts = cfg.timeouts();
    let mut attempt = prt.balancer.attempt(id);
    let mut reached = Reached::Nothing;
    // The endpoint was asked for a connection.
    let mut dialed = false;
    // It answered, and not with a 101.
    let mut other = None;
    let result = (|| {
        // The upstream request's fields, rewritten as for any request.
        let facts = ForwardFacts::new(up.method, up.target, up.host, endpoint)
            .client(up.client)
            .https(up.https)
            .listener(rt.listener)
            .chain(up.peer, up.hops);
        let mut list = FieldList::new();
        let mut target = Vec::new();
        request_fields(&up.fields, &facts, r, &rt.config, &mut list, &mut target)?;
        let host = String::from_utf8_lossy(list.get("host").unwrap_or(b"")).into_owned();
        let invalid = ErrorClass::Refused(RefusalKind::InvalidField);
        let target = String::from_utf8(target).map_err(|_| invalid)?;
        let offered: Vec<String> = up
            .fields
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("sec-websocket-protocol"))
            .flat_map(|(_, v)| {
                String::from_utf8_lossy(v)
                    .split(',')
                    .map(|p| p.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .filter(|p| !p.is_empty())
            .collect();
        let offered: Vec<&str> = offered.iter().map(String::as_str).collect();
        let mut hs = ClientHandshake::try_new().map_err(|_| ErrorClass::UpstreamProtocol)?;
        if !offered.is_empty() {
            hs = hs.with_protocols(&offered);
        }
        if let Some(origin) = up
            .fields
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("origin"))
            .and_then(|(_, v)| std::str::from_utf8(v).ok())
        {
            hs = hs.with_origin(origin);
        }
        for (name, value) in list.iter() {
            if !OWN.contains(&name) {
                hs = hs.with_header(name, value);
            }
        }
        let mut out = Vec::new();
        hs.write_request(&host, &target, &mut out)
            .map_err(|_| invalid)?;
        dialed = true;
        let deadline = Instant::now() + timeouts.connect_value();
        let stream = dial(endpoint.addr(), cfg, deadline)?;
        stream
            .set_write_timeout(Some(timeouts.write_idle_value()))
            .map_err(|_| ErrorClass::Connect)?;
        let pre = prelude(cfg.proxy_protocol(), up.client, rt.listener, up.host);
        if !pre.is_empty() {
            (&stream).write_all(&pre).map_err(|_| ErrorClass::Connect)?;
        }
        let write = stream.try_clone().map_err(|_| ErrorClass::UpstreamReset)?;
        #[cfg(feature = "tls")]
        let mut wire = match &tls {
            Some(t) => {
                let session = t.session(endpoint.addr())?;
                let half = crate::client::split::TlsHalf::handshake(
                    session,
                    stream.tcp().ok_or(ErrorClass::Tls)?,
                    deadline,
                )?;
                Wire::Tls(write, Box::new(half))
            }
            None => Wire::Plain(write),
        };
        #[cfg(not(feature = "tls"))]
        let mut wire = Wire::Plain(write);
        let head_deadline = Instant::now() + timeouts.response_head_value();
        // The plaintext received so far: the 101, then any frames after it.
        let mut buf: Vec<u8> = Vec::with_capacity(1024);
        let mut at = 0;
        reached = Reached::Sending;
        if let Some(a) = attempt.as_mut() {
            a.sent();
        }
        while at < out.len() {
            match wire.send(&out[at..]) {
                Ok(0) => read_more(&stream, &mut wire, &mut buf, head_deadline)?,
                Ok(n) => at += n,
                Err(_) => return Err(ErrorClass::UpstreamReset),
            }
        }
        let mut reader = HeadReader::new();
        let mut head = || {
            if let Some(a) = attempt.as_mut() {
                a.head();
            }
        };
        let (protocol, conn, leftover) = loop {
            if buf.len() > 16 * 1024 {
                return Err(ErrorClass::Limit(LimitKind::ResponseHead));
            }
            // A response that is not a valid 101 for this key fails here:
            // no tunnel opens (T-11).
            match reader.client(&hs, &buf) {
                Ok(Some((verified, len))) => {
                    head();
                    reached = Reached::Head;
                    let protocol = match verified.protocol {
                        Some(p) => Some(intern(p).ok_or_else(|| {
                            // The bridge has no room for another name.
                            other = Some(101);
                            ErrorClass::UpstreamProtocol
                        })?),
                        None => None,
                    };
                    let conn = hs.connection(&verified);
                    reached = Reached::Whole;
                    break (protocol, conn, buf[len..].to_vec());
                }
                Ok(None) => read_more(&stream, &mut wire, &mut buf, head_deadline)?,
                Err(_) => {
                    // It answered, and not with a 101 we can use.
                    other = declined(&buf);
                    if buf.starts_with(b"HTTP/1.") {
                        head();
                        reached = Reached::Head;
                    }
                    return Err(ErrorClass::UpstreamProtocol);
                }
            }
        };
        let mut conn = conn;
        let _ = conn.feed(&leftover);
        let _ = bridges.lock_pending().insert(
            connection,
            Pending {
                hold,
                read: stream,
                wire,
                conn,
                idle: timeouts.tunnel_idle_value(),
                write_idle: timeouts.write_idle_value(),
            },
        );
        Ok(protocol)
    })();
    if let Some(a) = attempt {
        a.end(reached, Then::Settled);
    }
    let outcome = match &result {
        Ok(_) => Outcome::Success,
        // Saying no is an answer, and nothing is learned about an endpoint
        // that was not asked.
        Err(_) if other.is_some() || !dialed => Outcome::Neutral,
        Err(c) => Outcome::from(*c),
    };
    // A server error is noted as for any request.
    if let Some(status @ 500..=599) = other {
        prt.balancer.answered(id, status);
    }
    match outcome {
        Outcome::Success => prt.balancer.answered(id, 101),
        Outcome::Failure => prt.balancer.distrust(id),
        Outcome::Neutral => {}
    }
    if let Some(t) = prt.health.record(id, outcome, rt.tick()) {
        rt.changed(pool, t);
    }
    result
}

/// The serve-net side of the bridge.
pub(crate) struct BridgeService {
    pub bridges: Arc<Bridges>,
}

/// How a flush of the upstream WebSocket's output ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flushed {
    Done,
    /// TLS cannot seal until more input arrives; the rest stays queued.
    Held,
    Failed,
}

fn flush(conn: &mut Connection, wire: &mut Wire) -> Flushed {
    loop {
        let out = conn.output();
        if out.is_empty() {
            return Flushed::Done;
        }
        match wire.send(out) {
            Ok(0) => return Flushed::Held,
            Ok(n) => conn.advance_output(n),
            Err(_) => return Flushed::Failed,
        }
    }
}

/// Upstream to client: reads the upstream, re-frames each message for the
/// client through serve-net's sender, until either side closes. `live` comes
/// before `read`, so the socket is closed before the count goes down.
fn pump(live: Arc<Live>, read: Sock, sender: WsSender, idle: Duration) {
    let _ = read.set_read_timeout(Some(idle));
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match (&read).read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut messages: Vec<(bool, Vec<u8>)> = Vec::new();
        let mut ended = false;
        {
            let mut guard = live.out.lock().unwrap_or_else(PoisonError::into_inner);
            let (conn, wire) = &mut *guard;
            let (plain, tls_closed) = match wire.absorb(&buf[..n]) {
                Ok(found) => found,
                Err(_) => {
                    live.code.store(1011, Ordering::Release);
                    (&[][..], true)
                }
            };
            ended |= tls_closed;
            let mut at = 0;
            while at < plain.len() {
                at += conn.feed(&plain[at..]).max(1);
                loop {
                    match conn.poll() {
                        Ok(Event::Text(t)) => messages.push((true, t.as_bytes().to_vec())),
                        Ok(Event::Binary(b)) => messages.push((false, b.to_vec())),
                        Ok(Event::Close(frame)) => {
                            let code = frame.map_or(1000, |f| u32::from(u16::from(f.code)));
                            live.code.store(code, Ordering::Release);
                            ended = true;
                            break;
                        }
                        Ok(Event::NeedInput) => break,
                        Ok(_) => {}
                        Err(_) => {
                            live.code.store(1002, Ordering::Release);
                            ended = true;
                            break;
                        }
                    }
                }
                if ended {
                    break;
                }
            }
            // Held output goes with the next flush, after more input.
            let _ = flush(conn, wire);
        }
        live.fed.notify_all();
        for (text, bytes) in messages {
            let sent = if text {
                sender.send_text(&String::from_utf8_lossy(&bytes))
            } else {
                sender.send_binary(&bytes)
            };
            if sent.is_err() {
                ended = true;
                break;
            }
        }
        if ended {
            break;
        }
    }
    live.closed.store(true, Ordering::Release);
    live.fed.notify_all();
    // The upstream ended: close the client's side now, after the messages
    // already queued, rather than at its next message (G-14, closed by
    // serve-net 0.9). A code that may not be sent becomes 1011. After the
    // client closed first, this does nothing.
    let code = u16::try_from(live.code.load(Ordering::Acquire)).unwrap_or(1011);
    let code = if matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
        code
    } else {
        1011
    };
    let _ = sender.close(code, "");
}

impl WebSocketService for BridgeService {
    fn opened(&self, env: &Envelope, conn: &mut WebSocketConn<'_>) {
        let Some(p) = self.bridges.lock_pending().remove(&env.connection()) else {
            let _ = conn.close(1011, "no upstream");
            return;
        };
        let live = Arc::new(Live {
            out: Mutex::new((p.conn, p.wire)),
            fed: Condvar::new(),
            write_idle: p.write_idle,
            closed: AtomicBool::new(false),
            code: AtomicU32::new(1001),
            _hold: p.hold,
        });
        let _ = self
            .bridges
            .lock_live()
            .insert(env.connection(), Arc::clone(&live));
        let sender = conn.sender();
        let idle = p.idle;
        let read = p.read;
        let spawned = std::thread::Builder::new()
            .name("proxy-net-ws".into())
            .spawn(move || pump(live, read, sender, idle));
        if spawned.is_err() {
            let _ = conn.close(1011, "no thread for the bridge");
        }
    }

    fn message(&self, env: &Envelope, message: WsMessage<'_>, conn: &mut WebSocketConn<'_>) {
        let live = self.bridges.lock_live().get(&env.connection()).cloned();
        let Some(live) = live else {
            let _ = conn.close(1011, "no upstream");
            return;
        };
        if live.closed.load(Ordering::Acquire) {
            let code = u16::try_from(live.code.load(Ordering::Acquire)).unwrap_or(1011);
            let _ = conn.close(code, "");
            return;
        }
        let mut guard = live.out.lock().unwrap_or_else(PoisonError::into_inner);
        let sent = match message {
            WsMessage::Text(t) => guard.0.send_text(t).is_ok(),
            WsMessage::Binary(b) => guard.0.send_binary(b).is_ok(),
            _ => true,
        };
        let mut flushed = if sent {
            let (up, wire) = &mut *guard;
            flush(up, wire)
        } else {
            Flushed::Failed
        };
        // TLS held the send for the rest of a message from the upstream:
        // wait for the reading thread, within the write timeout.
        let deadline = Instant::now() + live.write_idle;
        while flushed == Flushed::Held && !live.closed.load(Ordering::Acquire) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            guard = live
                .fed
                .wait_timeout(guard, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            let (up, wire) = &mut *guard;
            flushed = flush(up, wire);
        }
        if flushed != Flushed::Done {
            live.closed.store(true, Ordering::Release);
            drop(guard);
            let _ = conn.close(1011, "upstream failed");
        }
    }

    fn closed(&self, env: &Envelope, code: Option<u16>) {
        let Some(live) = self.bridges.lock_live().remove(&env.connection()) else {
            return;
        };
        let mut guard = live.out.lock().unwrap_or_else(PoisonError::into_inner);
        let (up, wire) = &mut *guard;
        let close = code
            .map(ws_net::CloseCode::new)
            .filter(ws_net::CloseCode::is_sendable)
            .unwrap_or(ws_net::CloseCode::NORMAL);
        let _ = up.close(close, "");
        let _ = flush(up, wire);
        wire.shutdown();
        live.closed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_status_of_an_upstream_that_declines() {
        for (head, status) in [
            (&b"HTTP/1.1 403 No\r\n\r\n"[..], Some(403)),
            (b"HTTP/1.0 500 X\r\n\r\n", Some(500)),
            (b"HTTP/1.1 200\r\n\r\n", Some(200)),
            (b"HTTP/1.1 101 Switching Protocols\r\n\r\n", None),
            (b"HTTP/1.1 4x3 No\r\n\r\n", None),
            (b"HTTP/1.1 4", None),
            (b"garbage\r\n\r\n", None),
            (b"", None),
        ] {
            assert_eq!(declined(head), status, "{head:?}");
        }
    }
}
