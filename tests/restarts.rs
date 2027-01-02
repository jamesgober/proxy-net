//! Restarting a server behind the proxy: an endpoint counted empty is empty,
//! whatever way its requests and WebSockets end.

#![cfg(feature = "serve")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use proxy_net::client::{Connector, TcpConnector, UpstreamIo};
use proxy_net::core::{EndpointState, ErrorClass, TimeoutKind};
use proxy_net::{
    DrainUnknown, Drained, Endpoint, EndpointAddr, Listening, Pool, ProxyBuilder, ProxyHandle,
    Route, Running,
};

const LONG: Duration = Duration::from_secs(20);

/// An upstream that answers `GET /` at once and anything else when it is let
/// through, and knows how many connections are open to it.
#[derive(Clone)]
struct Upstream {
    addr: SocketAddr,
    go: Arc<AtomicBool>,
    served: Arc<AtomicUsize>,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

fn read_head(s: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut b) {
            Ok(1) => head.push(b[0]),
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

impl Upstream {
    fn start() -> Upstream {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let up = Upstream {
            addr: listener.local_addr().expect("addr"),
            go: Arc::default(),
            served: Arc::default(),
            open: Arc::default(),
        };
        let all = up.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                all.open
                    .lock()
                    .expect("lock")
                    .push(s.try_clone().expect("clone"));
                let up = all.clone();
                std::thread::spawn(move || {
                    while let Some(head) = read_head(&mut s) {
                        let _ = up.served.fetch_add(1, Ordering::SeqCst);
                        if !head.starts_with("GET / ") {
                            let until = Instant::now() + LONG;
                            while !up.go.load(Ordering::SeqCst) && Instant::now() < until {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                        if s.write_all(reply).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        up
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::parse(&self.addr.to_string()).expect("endpoint")
    }

    fn name(&self) -> EndpointAddr {
        self.endpoint().addr().clone()
    }

    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }

    /// Connections to it that the proxy has not closed.
    fn still_open(&self) -> usize {
        let open = self.open.lock().expect("lock");
        open.iter()
            .filter(|s| {
                let _ = s.set_nonblocking(true);
                let n = s.peek(&mut [0u8; 1]);
                let _ = s.set_nonblocking(false);
                matches!(n, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            })
            .count()
    }
}

fn serve(pool: Pool) -> (Running, ProxyHandle, SocketAddr) {
    let running = ProxyBuilder::new()
        .pool("app", pool)
        .route(Route::any().to("app").websocket(true))
        .build()
        .expect("build")
        .serve("127.0.0.1:0")
        .expect("serve");
    let addr = running.local_addr().expect("addr");
    let handle = running.handle();
    (running, handle, addr)
}

fn send(addr: SocketAddr, path: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(LONG)).expect("timeout");
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"
    )
    .expect("write");
    s
}

fn status(mut s: TcpStream) -> u16 {
    let mut text = String::new();
    let _ = s.read_to_string(&mut text);
    text.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0)
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + LONG;
    while !f() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn requests_left(d: Drained) -> Option<u32> {
    match d {
        Drained::Left { requests, .. } => Some(requests),
        _ => None,
    }
}

#[test]
fn test_wait_drained_waits_for_a_running_request_then_says_empty() {
    let up = Upstream::start();
    let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
    let client = send(addr, "/slow");
    until("the request arrived", || up.served() == 1);
    assert!(h.drain_endpoint("app", &up.name()));
    let soon = h.wait_drained("app", &up.name(), Duration::from_millis(30));
    assert_eq!(requests_left(soon), Some(1));
    up.go.store(true, Ordering::SeqCst);
    assert!(matches!(
        h.wait_drained("app", &up.name(), LONG),
        Drained::Empty { .. }
    ));
    // The connection that carried it is closed already, not kept.
    assert_eq!(h.health().pools[0].endpoints[0].open, 0);
    assert_eq!(status(client), 200);
}

#[test]
fn test_what_cannot_be_told_is_said_so() {
    let up = Upstream::start();
    let (_p, h, _) = serve(Pool::new([up.addr.to_string()]));
    let other = Endpoint::parse("127.0.0.1:1").expect("addr").addr().clone();
    for (pool, addr, why) in [
        ("app", up.name(), DrainUnknown::NotDraining),
        ("app", other, DrainUnknown::NoSuchEndpoint),
        ("nope", up.name(), DrainUnknown::NoSuchEndpoint),
    ] {
        assert_eq!(h.drained(pool, &addr), Drained::Unknown(why));
        assert_eq!(h.wait_drained(pool, &addr, LONG), Drained::Unknown(why));
    }
}

#[test]
fn test_a_restore_while_waiting_ends_the_wait() {
    let up = Upstream::start();
    let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
    let _client = send(addr, "/slow");
    until("the request arrived", || up.served() == 1);
    assert!(h.drain_endpoint("app", &up.name()));
    let waiting = {
        let (h, name) = (h.clone(), up.name());
        std::thread::spawn(move || h.wait_drained("app", &name, LONG))
    };
    std::thread::sleep(Duration::from_millis(30));
    assert!(h.restore_endpoint("app", &up.name()));
    assert_eq!(
        waiting.join().expect("join"),
        Drained::Unknown(DrainUnknown::NotDraining)
    );
    up.go.store(true, Ordering::SeqCst);
}

#[test]
fn test_requests_from_before_a_change_are_counted() {
    let (up, other) = (Upstream::start(), Upstream::start());
    let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
    let client = send(addr, "/slow");
    until("the request arrived", || up.served() == 1);
    // Two configurations later, removed and added back in between.
    h.set_endpoints("app", &[other.endpoint()]).expect("remove");
    h.set_endpoints("app", &[other.endpoint()]).expect("again");
    h.set_endpoints("app", &[up.endpoint(), other.endpoint()])
        .expect("add");
    assert!(h.drain_endpoint("app", &up.name()));
    assert_eq!(requests_left(h.drained("app", &up.name())), Some(1));
    up.go.store(true, Ordering::SeqCst);
    assert!(matches!(
        h.wait_drained("app", &up.name(), LONG),
        Drained::Empty { .. }
    ));
    assert_eq!(status(client), 200);
}

/// A change that is refused changes nothing, also for an endpoint that an
/// earlier one removed: who waits for its end goes on waiting.
#[cfg(feature = "tls")]
#[test]
fn test_a_refused_change_does_not_end_a_wait() {
    let (up, other) = (Upstream::start(), Upstream::start());
    let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
    let client = send(addr, "/slow");
    until("the request arrived", || up.served() == 1);
    assert!(h.drain_endpoint("app", &up.name()));
    let waiting = {
        let (h, name) = (h.clone(), up.name());
        std::thread::spawn(move || h.wait_drained("app", &name, LONG))
    };
    std::thread::sleep(Duration::from_millis(200));
    h.set_endpoints("app", &[other.endpoint()]).expect("remove");
    let both = [up.addr.to_string(), other.addr.to_string()];
    let bad = proxy_net::UpstreamTls::new().roots_pem(b"no certificate");
    let refused = ProxyBuilder::new()
        .pool("app", Pool::new(both))
        .pool("bad", Pool::new(["10.0.0.1:443"]).tls(bad))
        .route(Route::any().path("/bad").to("bad"))
        .route(Route::any().to("app"));
    let e = h.reload(refused).expect_err("refused").to_string();
    assert!(e.contains("root certificates"), "{e}");
    std::thread::sleep(Duration::from_millis(50));
    up.go.store(true, Ordering::SeqCst);
    let end = waiting.join().expect("join");
    assert!(matches!(end, Drained::Empty { .. }), "{end:?}");
    assert_eq!(status(client), 200);
}

#[test]
fn test_an_endpoint_removed_while_waiting_is_followed_to_its_end() {
    let (up, other) = (Upstream::start(), Upstream::start());
    let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
    let client = send(addr, "/slow");
    until("the request arrived", || up.served() == 1);
    assert!(h.drain_endpoint("app", &up.name()));
    let done = Arc::new(AtomicBool::new(false));
    let begun = Arc::new(AtomicBool::new(false));
    let waiting = {
        let (h, name, done) = (h.clone(), up.name(), Arc::clone(&done));
        let begun = Arc::clone(&begun);
        std::thread::spawn(move || {
            begun.store(true, Ordering::SeqCst);
            let d = h.wait_drained("app", &name, LONG);
            done.store(true, Ordering::SeqCst);
            d
        })
    };
    // It must have looked once before the removal.
    until("it waits", || begun.load(Ordering::SeqCst));
    std::thread::sleep(Duration::from_millis(200));
    h.set_endpoints("app", &[other.endpoint()]).expect("remove");
    std::thread::sleep(Duration::from_millis(50));
    assert!(!done.load(Ordering::SeqCst), "said empty too early");
    up.go.store(true, Ordering::SeqCst);
    assert!(matches!(
        waiting.join().expect("join"),
        Drained::Empty { .. }
    ));
    assert_eq!(status(client), 200);
}

/// Connections that note, as they close, what their endpoint still counts.
struct Noting {
    handle: Arc<OnceLock<ProxyHandle>>,
    at_close: Arc<Mutex<Vec<u32>>>,
}

struct Noted(Box<dyn UpstreamIo>, Noting);

impl Connector for Noting {
    fn connect(
        &self,
        endpoint: &EndpointAddr,
        prelude: &[u8],
        deadline: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
        let io = TcpConnector::new().connect(endpoint, prelude, deadline)?;
        let noting = Noting {
            handle: Arc::clone(&self.handle),
            at_close: Arc::clone(&self.at_close),
        };
        Ok(Box::new(Noted(io, noting)))
    }
}

impl UpstreamIo for Noted {
    fn send(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), ErrorClass> {
        self.0.send(bytes, deadline)
    }

    fn recv(
        &mut self,
        buf: &mut [u8],
        deadline: Instant,
        kind: TimeoutKind,
    ) -> Result<usize, ErrorClass> {
        self.0.recv(buf, deadline, kind)
    }

    fn is_reusable(&mut self) -> bool {
        self.0.is_reusable()
    }

    fn close(&mut self) {
        if let Some(h) = self.1.handle.get() {
            let active = h.health().pools[0].endpoints[0].active;
            self.1.at_close.lock().expect("lock").push(active);
        }
        self.0.close();
    }
}

#[test]
fn test_a_failed_request_is_counted_until_its_connection_is_closed() {
    let up = Upstream::start();
    let (handle, at_close) = (Arc::default(), Arc::default());
    let running = ProxyBuilder::new()
        .pool(
            "app",
            Pool::new([up.addr.to_string()])
                .timeouts(proxy_net::Timeouts::default().response_head(Duration::from_millis(200))),
        )
        .route(Route::any().to("app"))
        .connector(Noting {
            handle: Arc::clone(&handle),
            at_close: Arc::clone(&at_close),
        })
        .build()
        .expect("build")
        .serve("127.0.0.1:0")
        .expect("serve");
    let _ = handle.set(running.handle());
    let addr = running.local_addr().expect("addr");
    assert_eq!(status(send(addr, "/slow")), 504);
    let seen = at_close.lock().expect("lock").clone();
    assert!(!seen.is_empty(), "nothing was closed");
    assert!(
        seen.iter().all(|n| *n == 1),
        "counts at the close: {seen:?}"
    );
}

#[test]
fn test_a_client_that_leaves_gives_its_place_back() {
    let up = Upstream::start();
    let pool = Pool::new([up.addr.to_string()])
        .timeouts(proxy_net::Timeouts::default().response_head(Duration::from_millis(300)));
    let (_p, h, addr) = serve(pool);
    drop(send(addr, "/slow"));
    until("the request arrived", || up.served() >= 1);
    assert!(h.drain_endpoint("app", &up.name()));
    assert!(matches!(
        h.wait_drained("app", &up.name(), LONG),
        Drained::Empty { .. }
    ));
    until("its connection closed", || up.still_open() == 0);
}

/// Tells the clients to stop, also when a check fails.
struct StopAtEnd<'a>(&'a AtomicBool);

impl Drop for StopAtEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn test_nothing_arrives_after_empty_and_nothing_is_lost() {
    // Clients ask all the time while one of two servers is taken out and
    // brought back. Nothing may reach it between `Empty` and the restore.
    let (a, b) = (Upstream::start(), Upstream::start());
    let (_p, h, addr) = serve(Pool::new([a.addr.to_string(), b.addr.to_string()]));
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let clients: Vec<_> = (0..4)
            .map(|_| {
                let stop = &stop;
                s.spawn(move || {
                    let (mut asked, mut bad) = (0, 0);
                    while !stop.load(Ordering::SeqCst) {
                        asked += 1;
                        bad += usize::from(status(send(addr, "/")) != 200);
                        // Each request is a connection, and Windows has
                        // 16,384 ports for those that just ended too.
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    (asked, bad)
                })
            })
            .collect();
        let ends = StopAtEnd(&stop);
        let mut late = 0;
        for round in 0..40 {
            let before = a.served();
            until("it takes requests", || a.served() > before);
            assert!(h.drain_endpoint("app", &a.name()));
            assert!(matches!(
                h.wait_drained("app", &a.name(), LONG),
                Drained::Empty { .. }
            ));
            let at_empty = a.served();
            if round % 2 == 0 {
                // A live change in between must not reopen it.
                h.set_endpoints("app", &[a.endpoint(), b.endpoint()])
                    .expect("change");
            }
            std::thread::sleep(Duration::from_millis(5));
            late += a.served() - at_empty;
            assert!(h.restore_endpoint("app", &a.name()));
        }
        drop(ends);
        let (mut asked, mut bad) = (0, 0);
        for c in clients {
            let (n, m) = c.join().expect("join");
            asked += n;
            bad += m;
        }
        assert_eq!((late, bad), (0, 0), "of {asked} requests");
        assert!(asked >= 200, "only {asked} requests");
    });
}

#[test]
fn test_restore_starts_without_history() {
    let up = Upstream::start();
    let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
    assert!(!h.restore_endpoint("app", &up.name()), "was not draining");
    assert!(h.drain_endpoint("app", &up.name()));
    assert_eq!(status(send(addr, "/")), 503);
    assert!(h.restore_endpoint("app", &up.name()));
    assert!(!h.restore_endpoint("app", &up.name()), "restored already");
    let e = h.health().pools[0].endpoints[0].clone();
    assert_eq!((e.state, e.eligible), (EndpointState::Unknown, true));
    assert_eq!(status(send(addr, "/")), 200);
    // The drain is gone for later changes too, and connections are kept.
    h.set_endpoints("app", &[up.endpoint()]).expect("change");
    assert_eq!(status(send(addr, "/")), 200);
    until("an idle connection", || {
        h.health().pools[0].endpoints[0].idle == 1
    });
}

#[test]
fn test_ready_follows_the_listener_and_the_pools() {
    let up = Upstream::start();
    let proxy = ProxyBuilder::new()
        .pool("app", Pool::new([up.addr.to_string()]))
        .build()
        .expect("build");
    let h = proxy.handle();
    assert_eq!(h.ready().listening, Listening::No);
    assert!(!h.ready().is_ready());
    let running = proxy.serve("127.0.0.1:0").expect("serve");
    assert_eq!(h.ready().listening, Listening::Yes);
    assert!(h.ready().is_ready());
    assert!(h.drain_endpoint("app", &up.name()));
    assert_eq!(h.ready().pools[0].healthy, 0);
    assert!(!h.ready().is_ready());
    assert!(h.restore_endpoint("app", &up.name()));
    assert!(h.ready().is_ready());
    let addr = running.local_addr().expect("addr");
    let client = send(addr, "/slow");
    until("the request arrived", || up.served() == 1);
    let stopping = std::thread::spawn(move || running.drain(LONG));
    until("stopping", || h.ready().listening == Listening::Stopping);
    assert!(!h.ready().is_ready());
    up.go.store(true, Ordering::SeqCst);
    let _ = stopping.join().expect("join");
    assert_eq!(h.ready().listening, Listening::No);
    assert_eq!(status(client), 200);
}

#[cfg(feature = "ws")]
mod websockets {
    use super::*;
    use proxy_net::ProxyHandle;
    use ws_net::{AcceptPolicy, ClientHandshake, blocking};

    fn echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                std::thread::spawn(move || {
                    let Ok((mut ws, _)) = blocking::accept_with(stream, &AcceptPolicy::new())
                    else {
                        return;
                    };
                    while let Ok(m) = ws.read() {
                        if m.is_data() && ws.send(&m).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    fn connect(addr: SocketAddr) -> blocking::WebSocket<TcpStream> {
        let s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(LONG)).expect("timeout");
        let hs = ClientHandshake::try_new().expect("handshake");
        let (ws, _) = blocking::connect_with(s, &addr.to_string(), "/", &hs).expect("upgrade");
        ws
    }

    fn websockets(h: &ProxyHandle, e: &EndpointAddr) -> u32 {
        match h.drained("app", e) {
            Drained::Left { websockets, .. } => websockets,
            _ => 0,
        }
    }

    #[test]
    fn test_open_websockets_count_across_changes_and_however_they_end() {
        let up = echo();
        let name = Endpoint::parse(&up.to_string())
            .expect("addr")
            .addr()
            .clone();
        let (_p, h, addr) = serve(Pool::new([up.to_string()]));
        let (mut a, b) = (connect(addr), connect(addr));
        h.set_endpoints(
            "app",
            &[Endpoint::parse(&up.to_string()).expect("endpoint")],
        )
        .expect("change");
        assert!(h.drain_endpoint("app", &name));
        assert_eq!(websockets(&h, &name), 2);
        let e = h.health().pools[0].endpoints[0].clone();
        assert_eq!((e.active, e.websockets), (2, 2));
        // Still usable while it drains.
        a.send_text("hello").expect("send");
        let _ = a.read().expect("read");
        a.close(ws_net::CloseCode::NORMAL, "").expect("close");
        until("the closed one left", || websockets(&h, &name) == 1);
        // One whose client is gone without a word.
        drop(b);
        assert!(matches!(
            h.wait_drained("app", &name, LONG),
            Drained::Empty { .. }
        ));
    }

    #[test]
    fn test_an_upgrade_the_upstream_refuses_gives_its_place_back() {
        let up = Upstream::start();
        let (_p, h, addr) = serve(Pool::new([up.addr.to_string()]));
        for _ in 0..3 {
            let s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(LONG)).expect("timeout");
            let hs = ClientHandshake::try_new().expect("handshake");
            assert!(blocking::connect_with(s, &addr.to_string(), "/", &hs).is_err());
        }
        assert!(h.drain_endpoint("app", &up.name()));
        assert!(matches!(
            h.wait_drained("app", &up.name(), LONG),
            Drained::Empty { .. }
        ));
    }

    #[test]
    fn test_an_upgrade_the_client_side_refuses_gives_its_place_back() {
        let name = echo().to_string();
        let (_p, h, addr) = serve(Pool::new([name.as_str()]));
        let name = Endpoint::parse(&name).expect("addr").addr().clone();
        for lines in [
            "Sec-WebSocket-Version: 13\r\n",
            "Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: short\r\n",
            "Sec-WebSocket-Version: 7\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        ] {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(LONG)).expect("timeout");
            write!(
                s,
                "GET / HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n{lines}\r\n"
            )
            .expect("write");
            let got = status(s);
            println!("{got} {:?} {lines:?}", h.health().pools[0].endpoints[0]);
            assert_ne!(got, 101);
        }
        assert!(h.drain_endpoint("app", &name));
        assert!(matches!(
            h.wait_drained("app", &name, Duration::from_secs(2)),
            Drained::Empty { .. }
        ));
    }
}
