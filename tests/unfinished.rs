//! An exchange that ends before it is complete, in every way one can: the
//! connection opened to the upstream for it is closed at once.

#![cfg(feature = "ws")]

#[path = "support/account.rs"]
mod support;

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use proxy_net::serve_net::{
    self, Admit, Admitted, Checkpoint, CheckpointAt, Envelope, ListenerSpec, Server, Shed, Verdict,
    WorkerId, Workers,
};
use proxy_net::{Limits, Pool, PoolLimits, Proxy, ProxyBuilder, ProxyHandle, Route, Timeouts};
use ws_net::{AcceptPolicy, blocking};

const LONG: Duration = Duration::from_secs(20);
/// Far below the minute an idle or forgotten connection may live here.
const SOON: Duration = Duration::from_secs(5);
const UPGRADE: &str = "GET / HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
    Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";

#[derive(Clone, Copy)]
enum Speaks {
    /// Accepts the WebSocket once it is let through.
    WebSocket,
    /// Reads and never answers.
    Nothing,
    /// Answers with a body that does not end.
    Endless,
}

/// An upstream that tells when a request arrived and when its connection
/// ended.
struct Upstream {
    addr: SocketAddr,
    arrived: Receiver<()>,
    ended: Receiver<()>,
    go: Arc<AtomicBool>,
}

fn drain_reads(s: &mut impl Read) {
    let mut buf = [0u8; 4096];
    while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
}

impl Upstream {
    fn start(speaks: Speaks) -> Upstream {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (arrive, arrived) = channel();
        let (end, ended) = channel();
        let go = Arc::new(AtomicBool::new(true));
        let open = Arc::clone(&go);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let (arrive, end, open) = (arrive.clone(), end.clone(), Arc::clone(&open));
                std::thread::spawn(move || {
                    let mut first = [0u8; 1];
                    if !matches!(s.peek(&mut first), Ok(1)) {
                        return;
                    }
                    let _ = arrive.send(());
                    match speaks {
                        Speaks::WebSocket => {
                            let until = Instant::now() + LONG;
                            while !open.load(Ordering::SeqCst) && Instant::now() < until {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            if let Ok((mut ws, _)) = blocking::accept_with(s, &AcceptPolicy::new())
                            {
                                while ws.read().is_ok() {}
                            }
                        }
                        Speaks::Nothing => drain_reads(&mut s),
                        Speaks::Endless => {
                            let _ = s.read(&mut [0u8; 4096]);
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 1000000000\r\n\r\n",
                            );
                            while s.write_all(&[b'x'; 4096]).is_ok() {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        }
                    }
                    let _ = end.send(());
                });
            }
        });
        Upstream {
            addr,
            arrived,
            ended,
            go,
        }
    }

    fn proxy(&self) -> Proxy {
        ProxyBuilder::new()
            .pool(
                "app",
                Pool::new([self.addr.to_string()])
                    .limits(PoolLimits::default().idle_timeout(Duration::from_secs(60)))
                    .timeouts(Timeouts::default().response_head(Duration::from_secs(1))),
            )
            .route(Route::any().to("app").websocket(true))
            .limits(Limits::default().max_request_body(1 << 20))
            .build()
            .expect("build")
    }

    fn arrives(&self) {
        self.arrived.recv_timeout(LONG).expect("a request arrived");
    }

    /// The connection ends, and nothing is counted on the upstream any more.
    fn ends_soon(&self, h: &ProxyHandle, what: &str) {
        assert!(
            self.ended.recv_timeout(SOON).is_ok(),
            "{what}: the upstream connection is still open"
        );
        let until = Instant::now() + SOON;
        loop {
            let e = h.health().pools[0].endpoints[0].clone();
            let left = (e.active, e.websockets, e.open);
            if left == (0, 0, 0) {
                return;
            }
            assert!(Instant::now() < until, "{what}: still counted: {left:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn client(addr: SocketAddr, text: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(LONG)).expect("timeout");
    s.write_all(text.as_bytes()).expect("write");
    s
}

/// Every ending is in the account, and `right` says it is the right one.
fn ends(
    h: &ProxyHandle,
    what: &str,
    right: impl Fn(&proxy_net::Requests, &proxy_net::Attempts) -> bool,
) {
    let (requests, attempts) = support::settled(h, what);
    assert!(
        right(&requests, &attempts[0]),
        "{what}: {requests:?} {:?}",
        attempts[0]
    );
}

/// Enough of a body that the proxy has begun to pass it on.
fn upload(s: &mut TcpStream) {
    s.write_all(&vec![b'x'; 200_000]).expect("write");
}

fn answer(s: &mut TcpStream) -> String {
    let mut head = [0u8; 12];
    match s.read_exact(&mut head) {
        Ok(()) => String::from_utf8_lossy(&head[9..]).into_owned(),
        Err(_) => "closed".to_string(),
    }
}

/// A server of the application's own that turns requests away at one point.
#[derive(Clone, Copy)]
struct TurnAway(&'static str);

impl Checkpoint for TurnAway {
    fn check(&self, _env: &Envelope, at: CheckpointAt) -> Verdict {
        match (self.0, at) {
            ("deny admitted", CheckpointAt::Admitted)
            | ("deny reply", CheckpointAt::BeforeReply) => Verdict::Deny { status: 403 },
            ("kill admitted", CheckpointAt::Admitted)
            | ("kill reply", CheckpointAt::BeforeReply) => Verdict::Kill,
            _ => Verdict::Pass,
        }
    }
}

impl Admit for TurnAway {
    fn admit(&self, _worker: WorkerId, _env: &Envelope) -> Result<Admitted, Shed> {
        if self.0 == "shed" {
            return Err(Shed {
                retry_after: None,
                close: true,
            });
        }
        Ok(Admitted { token: 0 })
    }

    fn release(&self, _worker: WorkerId, _env: &Envelope, _admitted: Admitted) {}
}

fn own_server(proxy: &Proxy, how: TurnAway) -> serve_net::Running {
    Server::builder()
        .listener(ListenerSpec::tcp("own", "127.0.0.1:0"))
        .workers(Workers::blocking(4))
        .limits(
            serve_net::Limits::new()
                .head_timeout(Duration::from_millis(400))
                .request_timeout(Duration::from_millis(500))
                .max_body(1 << 20),
        )
        .admit(how)
        .checkpoint(how)
        .serve(proxy.service())
        .expect("serve")
}

#[test]
fn test_upgrades_the_server_turns_away() {
    for how in ["shed", "deny admitted", "kill admitted"] {
        let up = Upstream::start(Speaks::WebSocket);
        let proxy = up.proxy();
        let h = proxy.handle();
        let server = own_server(&proxy, TurnAway(how));
        let mut c = client(server.local_addr().expect("addr"), UPGRADE);
        let got = answer(&mut c);
        assert_ne!(got, "101", "{how}");
        up.arrives();
        up.ends_soon(&h, how);
        ends(&h, how, |r, a| {
            (r.refused + r.failed, r.left, a.answered) == (1, 0, 1)
        });
    }
}

#[test]
fn test_upgrades_whose_client_leaves() {
    // Before the upstream answered, and right after the 101.
    let up = Upstream::start(Speaks::WebSocket);
    let running = up.proxy().serve("127.0.0.1:0").expect("serve");
    let h = running.handle();
    let addr = running.local_addr().expect("addr");
    up.go.store(false, Ordering::SeqCst);
    let c = client(addr, UPGRADE);
    up.arrives();
    let _ = c.shutdown(Shutdown::Both);
    drop(c);
    std::thread::sleep(Duration::from_millis(50));
    up.go.store(true, Ordering::SeqCst);
    up.ends_soon(&h, "left before the 101");
    let mut c = client(addr, UPGRADE);
    assert_eq!(answer(&mut c), "101");
    drop(c);
    up.ends_soon(&h, "left after the 101");
    ends(&h, "left", |r, a| {
        (r.started, r.failed, r.refused, a.answered) == (2, 0, 0, 2)
    });
}

#[test]
fn test_an_upgrade_the_upstream_does_not_answer_in_time() {
    let up = Upstream::start(Speaks::Nothing);
    let running = up.proxy().serve("127.0.0.1:0").expect("serve");
    let h = running.handle();
    let mut c = client(running.local_addr().expect("addr"), UPGRADE);
    assert_eq!(answer(&mut c), "504");
    up.ends_soon(&h, "no answer");
    ends(&h, "no answer", |r, a| (r.failed, a.lost) == (1, 1));
}

#[test]
fn test_an_upgrade_while_the_proxy_stops() {
    let up = Upstream::start(Speaks::WebSocket);
    let running = up.proxy().serve("127.0.0.1:0").expect("serve");
    let h = running.handle();
    up.go.store(false, Ordering::SeqCst);
    let _c = client(running.local_addr().expect("addr"), UPGRADE);
    up.arrives();
    let stop = std::thread::spawn(move || running.drain(Duration::from_millis(200)));
    std::thread::sleep(Duration::from_millis(50));
    up.go.store(true, Ordering::SeqCst);
    up.ends_soon(&h, "stopped");
    let _ = support::settled(&h, "stopped");
    let _ = stop.join().expect("join");
}

#[test]
fn test_requests_whose_client_leaves() {
    for (what, speaks, text) in [
        (
            "during the upload",
            Speaks::Nothing,
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 500000\r\n\r\n",
        ),
        (
            "while waiting",
            Speaks::Nothing,
            "GET / HTTP/1.1\r\nHost: a\r\n\r\n",
        ),
        (
            "during the download",
            Speaks::Endless,
            "GET / HTTP/1.1\r\nHost: a\r\n\r\n",
        ),
    ] {
        let up = Upstream::start(speaks);
        let running = up.proxy().serve("127.0.0.1:0").expect("serve");
        let h = running.handle();
        let mut c = client(running.local_addr().expect("addr"), text);
        if text.starts_with("POST") {
            upload(&mut c);
        }
        up.arrives();
        std::thread::sleep(Duration::from_millis(50));
        drop(c);
        up.ends_soon(&h, what);
        // A body that stops early is a malformed one to the inbound
        // server, and a worker that waits for the upstream does not see its
        // client go: then the time limit ends the request.
        ends(&h, what, |r, a| {
            (r.failed + r.left, a.lost + a.abandoned) == (1, 1)
        });
    }
}

/// A client that leaves while its answer is on the way is the one thing that
/// counts as `left`.
#[test]
fn test_a_client_that_leaves_a_download_is_counted_as_left() {
    let up = Upstream::start(Speaks::Endless);
    let running = up.proxy().serve("127.0.0.1:0").expect("serve");
    let h = running.handle();
    let addr = running.local_addr().expect("addr");
    let mut c = client(addr, "GET / HTTP/1.1\r\nHost: a\r\n\r\n");
    assert_eq!(answer(&mut c), "200");
    drop(c);
    up.ends_soon(&h, "left");
    ends(&h, "left", |r, a| {
        (r.started, r.left, r.failed, a.abandoned) == (1, 1, 0, 1)
    });
}

/// An observer that panics at one point.
struct Panics(&'static str);

impl Panics {
    fn at(&self, point: &str) {
        assert_ne!(self.0, point, "planted");
    }
}

impl proxy_net::Observer for Panics {
    fn endpoint_picked(&self, _: &str, _: &proxy_net::EndpointAddr, attempt: u8) {
        self.at(if attempt == 1 {
            "picked"
        } else {
            "picked again"
        });
    }

    fn response_head(&self, _: &proxy_net::EndpointAddr, _: u16, _: Duration) {
        self.at("head");
    }

    fn finished(&self, _: &proxy_net::Finished<'_>) {
        self.at("finished");
    }
}

/// The application's own observer may panic anywhere: every request and
/// attempt still has its ending, and nothing stays counted as running.
#[test]
fn test_an_observer_that_panics_leaves_nothing_without_an_ending() {
    for at in ["nowhere", "picked", "picked again", "head", "finished"] {
        for leaves in [false, true] {
            let up = Upstream::start(Speaks::Endless);
            // The first one breaks off once it has the request, so there is a
            // second attempt.
            let first = TcpListener::bind("127.0.0.1:0").expect("bind");
            let ends = first.local_addr().expect("addr");
            std::thread::spawn(move || {
                for s in first.incoming().flatten() {
                    let _ = (&s).read(&mut [0u8; 4096]);
                }
            });
            let running = ProxyBuilder::new()
                .pool(
                    "app",
                    Pool::new([ends.to_string(), up.addr.to_string()])
                        .balance(proxy_net::Balance::First)
                        .timeouts(Timeouts::default().read_idle(Duration::from_secs(1))),
                )
                .observer(Panics(at))
                .build()
                .expect("build")
                .serve("127.0.0.1:0")
                .expect("serve");
            let addr = running.local_addr().expect("addr");
            let mut c = client(addr, "GET / HTTP/1.1\r\nHost: a\r\n\r\n");
            if !leaves {
                let _ = answer(&mut c);
            }
            drop(c);
            let until = Instant::now() + LONG;
            while running.handle().stats().requests.started == 0 {
                assert!(Instant::now() < until, "{at}: it never began");
                std::thread::sleep(Duration::from_millis(2));
            }
            let (r, _) = support::settled(&running.handle(), at);
            assert_eq!(r.started, 1, "{at}");
        }
    }
}

#[test]
fn test_uploads_that_go_wrong() {
    let chunks = "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n30d40\r\n";
    for (what, more) in [
        ("a bad chunk", "zz\r\n".to_string()),
        (
            "over the limit",
            format!("{:x}\r\n{}", 1_000_000, "x".repeat(1_000_000)),
        ),
        ("a stalled upload", String::new()),
    ] {
        let up = Upstream::start(Speaks::Nothing);
        let proxy = up.proxy();
        let h = proxy.handle();
        let server = own_server(&proxy, TurnAway("nobody"));
        let mut c = client(server.local_addr().expect("addr"), chunks);
        upload(&mut c);
        let _ = c.write_all(b"\r\n");
        up.arrives();
        let _ = c.write_all(more.as_bytes());
        up.ends_soon(&h, what);
        ends(&h, what, |r, a| (r.failed, a.lost + a.abandoned) == (1, 1));
    }
}

#[test]
fn test_replies_the_server_turns_away() {
    for how in ["deny reply", "kill reply"] {
        let up = Upstream::start(Speaks::Endless);
        let proxy = up.proxy();
        let h = proxy.handle();
        let server = own_server(&proxy, TurnAway(how));
        let mut c = client(
            server.local_addr().expect("addr"),
            "GET / HTTP/1.1\r\nHost: a\r\n\r\n",
        );
        assert_ne!(answer(&mut c), "200", "{how}");
        up.ends_soon(&h, how);
        ends(&h, how, |r, a| (r.failed, a.abandoned + a.cut) == (1, 1));
    }
}

#[test]
fn test_an_upload_while_the_proxy_stops() {
    let up = Upstream::start(Speaks::Nothing);
    let running = up.proxy().serve("127.0.0.1:0").expect("serve");
    let h = running.handle();
    let mut c = client(
        running.local_addr().expect("addr"),
        "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 500000\r\n\r\n",
    );
    upload(&mut c);
    up.arrives();
    let _ = running.drain(Duration::from_millis(200));
    up.ends_soon(&h, "stopped");
    let _ = support::settled(&h, "stopped");
}
