//! A server behind a Unix socket: who listens there is checked before the
//! first byte, for requests, health checks, and WebSockets, and a live change
//! of who is expected holds for connections that are already open.

#![cfg(all(unix, feature = "serve"))]

#[path = "support/account.rs"]
mod support;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proxy_net::core::{EndpointState, ErrorClass};
use proxy_net::{
    Finished, HealthCheck, HostHeader, Observer, Pool, ProxyBuilder, ProxyProtocol, Retry, Route,
    Running, UnixPeer,
};

const LONG: Duration = Duration::from_secs(20);

/// An HTTP server on a Unix socket. It keeps every connection open and
/// remembers what came on each.
struct App {
    path: PathBuf,
    /// The bytes of each connection, in the order they were accepted.
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl App {
    fn start() -> App {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("pn-{}-{n}.sock", std::process::id());
        // Short: a socket's path has little room.
        let path = Path::new("/tmp").join(name);
        let app = App {
            path,
            seen: Arc::default(),
        };
        app.listen();
        app
    }

    /// Listens at the path, in place of whatever was there.
    fn listen(&self) {
        let _ = std::fs::remove_file(&self.path);
        let listener = UnixListener::bind(&self.path).expect("bind");
        let seen = Arc::clone(&self.seen);
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(s) = s else { continue };
                let index = {
                    let mut all = seen.lock().unwrap();
                    all.push(Vec::new());
                    all.len() - 1
                };
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || answer(s, &seen, index));
            }
        });
    }

    fn url(&self) -> String {
        format!("unix:{}", self.path.display())
    }

    /// The user who listens: this one.
    fn uid(&self) -> u32 {
        std::fs::metadata(&self.path).expect("socket").uid()
    }

    fn connections(&self) -> Vec<String> {
        let all = self.seen.lock().unwrap();
        all.iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect()
    }

    fn pool(&self, peer: UnixPeer) -> Pool {
        Pool::new([self.url()])
            .unix_peer(peer)
            .retry(Retry::default().attempts(1))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn answer(mut s: UnixStream, seen: &Mutex<Vec<Vec<u8>>>, index: usize) {
    let mut buf = [0u8; 4096];
    let mut head = Vec::new();
    while let Ok(n) = s.read(&mut buf) {
        if n == 0 {
            return;
        }
        seen.lock().unwrap()[index].extend_from_slice(&buf[..n]);
        head.extend_from_slice(&buf[..n]);
        if head.ends_with(b"\r\n\r\n") {
            head.clear();
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    }
}

fn serve(builder: ProxyBuilder) -> Running {
    builder
        .build()
        .expect("build")
        .serve("127.0.0.1:0")
        .expect("serve")
}

fn get(running: &Running) -> u16 {
    let addr: SocketAddr = running.local_addr().expect("addr");
    let mut c = TcpStream::connect(addr).expect("connect");
    c.set_read_timeout(Some(LONG)).expect("timeout");
    c.write_all(b"GET /x HTTP/1.1\r\nHost: site.test\r\nConnection: close\r\n\r\n")
        .expect("write");
    let mut text = String::new();
    let _ = c.read_to_string(&mut text);
    text.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + LONG;
    while !ready() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The last endpoint and the failure of each request.
#[derive(Clone, Default)]
struct Failures(Arc<Mutex<Vec<Ended>>>);

type Ended = (String, Option<ErrorClass>);

impl Observer for Failures {
    fn finished(&self, exchange: &Finished<'_>) {
        let at = exchange.endpoint.map(ToString::to_string);
        self.0
            .lock()
            .unwrap()
            .push((at.unwrap_or_default(), exchange.failure));
    }
}

#[test]
fn test_requests_reach_the_expected_user_and_share_a_connection() {
    let app = App::start();
    let running = serve(ProxyBuilder::new().pool("app", app.pool(UnixPeer::user(app.uid()))));
    for _ in 0..3 {
        assert_eq!(get(&running), 200);
    }
    let seen = app.connections();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].matches("GET /x HTTP/1.1\r\n").count(), 3);
    assert!(seen[0].to_lowercase().contains("host: site.test\r\n"));
    let (r, attempts) = support::settled(&running.handle(), "unix");
    assert_eq!((r.answered, attempts[0].answered), (3, 3));
}

#[test]
fn test_another_user_gets_nothing() {
    let app = App::start();
    let wrong = app.uid() + 1;
    // No process here runs with this group.
    let group = 0x7fff_fff0;
    for peer in [
        UnixPeer::user(wrong),
        UnixPeer::user(app.uid()).group(group),
        UnixPeer::any().group(group),
    ] {
        let failures = Failures::default();
        let running = serve(
            ProxyBuilder::new()
                .pool(
                    "app",
                    // With the PROXY protocol, whose header goes first.
                    app.pool(peer).proxy_protocol(ProxyProtocol::V1),
                )
                .observer(failures.clone()),
        );
        assert_eq!(get(&running), 502, "{peer:?}");
        let (r, attempts) = support::settled(&running.handle(), "wrong user");
        assert_eq!((r.failed, attempts[0].unsent), (1, 1));
        let seen = failures.0.lock().unwrap().clone();
        assert_eq!(seen, [(app.url(), Some(ErrorClass::UpstreamPeer))]);
    }
    let bytes = app.connections();
    assert!(bytes.iter().all(String::is_empty), "{bytes:?}");
}

#[test]
fn test_the_proxy_header_comes_after_the_check() {
    let app = App::start();
    let pool = app.pool(UnixPeer::any()).proxy_protocol(ProxyProtocol::V1);
    let running = serve(ProxyBuilder::new().pool("app", pool));
    assert_eq!(get(&running), 200);
    assert!(app.connections()[0].starts_with("PROXY TCP4 127.0.0.1 "));
}

#[test]
fn test_a_live_change_of_user_holds_for_open_connections() {
    let app = App::start();
    let config = |peer| ProxyBuilder::new().pool("app", app.pool(peer));
    let running = serve(config(UnixPeer::user(app.uid())));
    assert_eq!(get(&running), 200);
    let h = running.handle();
    until("the connection is kept", || {
        h.health().pools[0].endpoints[0].idle == 1
    });
    h.reload(config(UnixPeer::user(app.uid() + 1)))
        .expect("reload");
    assert_eq!(get(&running), 502);
    h.reload(config(UnixPeer::any())).expect("reload");
    assert_eq!(get(&running), 200);
    let served: usize = app
        .connections()
        .iter()
        .map(|c| c.matches("GET ").count())
        .sum();
    assert_eq!(served, 2);
}

#[test]
fn test_a_server_that_starts_again_at_the_same_path() {
    let app = App::start();
    let running = serve(ProxyBuilder::new().pool("app", app.pool(UnixPeer::user(app.uid()))));
    assert_eq!(get(&running), 200);
    let h = running.handle();
    let addr = h.health().pools[0].endpoints[0].addr.clone();
    assert!(h.drain_endpoint("app", &addr));
    let left = h.wait_drained("app", &addr, LONG);
    assert!(matches!(left, proxy_net::Drained::Empty { .. }), "{left:?}");
    std::fs::remove_file(&app.path).expect("remove");
    assert!(h.restore_endpoint("app", &addr));
    assert_eq!(get(&running), 502, "nobody is there");
    app.listen();
    assert_eq!(get(&running), 200);
}

#[test]
fn test_health_checks_over_a_socket() {
    let app = App::start();
    for (peer, state) in [
        (UnixPeer::user(app.uid()), EndpointState::Healthy),
        (UnixPeer::user(app.uid() + 1), EndpointState::Unhealthy),
    ] {
        let before = app.connections().len();
        let check = HealthCheck::http("/up")
            .interval(Duration::from_millis(300))
            .timeout(Duration::from_millis(250));
        let running = serve(ProxyBuilder::new().pool("app", app.pool(peer).health(check)));
        let h = running.handle();
        until("the check decides", || {
            h.health().pools[0].endpoints[0].state == state
        });
        let seen = app.connections().split_off(before);
        if state == EndpointState::Healthy {
            let text = seen[0].to_lowercase();
            assert!(text.contains("host: localhost\r\n"), "{text}");
        } else {
            assert!(seen.iter().all(String::is_empty), "{seen:?}");
        }
    }
}

#[test]
fn test_the_endpoint_as_host_is_localhost() {
    let app = App::start();
    let running = serve(
        ProxyBuilder::new()
            .pool("app", app.pool(UnixPeer::any()))
            .route(Route::any().to("app").host_header(HostHeader::Endpoint)),
    );
    assert_eq!(get(&running), 200);
    let text = app.connections()[0].to_lowercase();
    assert!(text.contains("\r\nhost: localhost\r\n"), "{text}");
}

#[cfg(feature = "ws")]
mod websockets {
    use std::net::TcpStream;
    use std::os::unix::net::UnixListener;

    use proxy_net::{Pool, ProxyBuilder, Route, UnixPeer};
    use ws_net::{AcceptPolicy, ClientHandshake, Message, blocking};

    use super::{App, LONG, serve, support};

    #[test]
    fn test_a_websocket_over_a_socket() {
        let app = App::start();
        // This one speaks WebSocket: it takes the other one's place.
        std::fs::remove_file(&app.path).expect("remove");
        let listener = UnixListener::bind(&app.path).expect("bind");
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(s) = s else { continue };
                std::thread::spawn(move || {
                    let Ok((mut ws, _)) = blocking::accept_with(s, &AcceptPolicy::new()) else {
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
        for (peer, opens) in [
            (UnixPeer::user(app.uid()), true),
            (UnixPeer::user(app.uid() + 1), false),
        ] {
            let running = serve(
                ProxyBuilder::new()
                    .pool("app", Pool::new([app.url()]).unix_peer(peer))
                    .route(Route::any().to("app").websocket(true)),
            );
            let addr = running.local_addr().expect("addr");
            let s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(LONG)).expect("timeout");
            let hs = ClientHandshake::try_new().expect("handshake");
            let opened = blocking::connect_with(s, "a.test", "/", &hs);
            assert_eq!(opened.is_ok(), opens);
            if let Ok((mut ws, _)) = opened {
                for text in ["one", "two"] {
                    ws.send_text(text).expect("send");
                    match ws.read().expect("read") {
                        Message::Text(t) => assert_eq!(t, text),
                        other => panic!("expected text, got {other:?}"),
                    }
                }
            }
            let (r, attempts) = support::settled(&running.handle(), "websocket");
            let expected = if opens { (1, 0, 1) } else { (0, 1, 0) };
            assert_eq!((r.answered, r.failed, attempts[0].answered), expected);
        }
    }
}
