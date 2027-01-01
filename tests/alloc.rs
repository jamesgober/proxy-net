//! Heap allocations per proxied request, counted with a global allocator.
//!
//! The origin and the client in this test allocate nothing per request, so
//! every allocation counted in the measured window is the proxy's (serve-net,
//! http-net, and proxy-net together). The bound is checked on every platform
//! so a change that adds allocations to the request path fails here.

#![cfg(feature = "serve")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
    // Const-initialised with no destructor, so the allocator can use them.
    static MINE_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MINE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The tests here measure in windows; one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn count_mine() {
    if MINE_ON.with(std::cell::Cell::get) {
        MINE.with(|m| m.set(m.get() + 1));
    }
}

// SAFETY: forwards to the system allocator unchanged; the counters are
// relaxed atomics, which allocate nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ON.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        count_mine();
        // SAFETY: the caller's layout, as given.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` above with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ON.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        count_mine();
        // SAFETY: as for `dealloc`; `new_size` is the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nhello, world\n";

/// A keep-alive origin that answers every request head with `REPLY`, using
/// fixed buffers only.
fn origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            std::thread::spawn(move || {
                let _ = s.set_nodelay(true);
                let mut buf = [0u8; 8192];
                let mut filled = 0;
                loop {
                    let n = match s.read(&mut buf[filled..]) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    filled += n;
                    while let Some(end) = find_head_end(&buf[..filled]) {
                        if s.write_all(REPLY).is_err() {
                            return;
                        }
                        buf.copy_within(end..filled, 0);
                        filled -= end;
                    }
                    if filled == buf.len() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

fn find_head_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Sends `count` keep-alive requests on `s` and reads each response.
fn exchange(s: &mut TcpStream, count: usize) {
    const REQUEST: &[u8] = b"GET /a HTTP/1.1\r\nHost: example.test\r\n\r\n";
    let mut buf = [0u8; 4096];
    for _ in 0..count {
        s.write_all(REQUEST).expect("write");
        let mut filled = 0;
        loop {
            let n = s.read(&mut buf[filled..]).expect("read");
            assert!(n > 0, "closed");
            filled += n;
            // The origin's length goes to the client as a length (D-077).
            if let Some(end) = find_head_end(&buf[..filled]) {
                if filled >= end + 13 {
                    break;
                }
            }
        }
        assert!(buf.starts_with(b"HTTP/1.1 200"));
    }
}

/// The most heap allocations one proxied keep-alive GET may make in steady
/// state, across serve-net, http-net, and proxy-net. Measured at 10 in 0.6:
/// 7 build http-net's `Request` (it cannot be reused, gap G-17), and 3 are
/// the method, target, and `Host` copies in `RequestParts`. serve-net and
/// http-net's response parsing make none.
const MAX_PER_REQUEST: u64 = 12;

#[test]
fn test_route_matching_allocates_nothing() {
    let mut b = proxy_net::ProxyBuilder::new().pool("p", proxy_net::Pool::new(["10.0.0.1:80"]));
    for h in 0..8 {
        for path in ["/api", "/static", "/v1/users", "/"] {
            b = b.route(
                proxy_net::Route::host(&format!("h{h}.example.com"))
                    .path(path)
                    .to("p"),
            );
        }
    }
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let config = b.config().expect("config");
    let routes = config.routes();
    MINE.with(|m| m.set(0));
    MINE_ON.with(|m| m.set(true));
    let mut found = 0;
    for _ in 0..10_000 {
        if matches!(
            routes.find(b"H7.Example.com:443", b"/v1/users/42?x=1", b"GET"),
            proxy_net::core::RouteMatch::Route { .. }
        ) {
            found += 1;
        }
    }
    MINE_ON.with(|m| m.set(false));
    assert_eq!(found, 10_000);
    assert_eq!(
        MINE.with(std::cell::Cell::get),
        0,
        "route matching allocated"
    );
}

#[test]
fn test_rewriting_a_head_allocates_nothing() {
    use proxy_net::core::{FieldList, ForwardFacts, request_fields, response_fields};
    use proxy_net::{ByNode, Endpoint, Forwarded, HostHeader, Pool, ProxyBuilder, Route};

    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let config = ProxyBuilder::new()
        .pool("p", Pool::new(["[2001:db8::5]:8080"]))
        .route(Route::any().to("p").host_header(HostHeader::Endpoint))
        .forwarded(Forwarded::both().by(ByNode::Listener))
        .frame_facts(true)
        .config()
        .expect("config");
    let route = config.routes().get(0).expect("route");
    let endpoint: &Endpoint = &config.pools()[0].endpoints()[0];
    let request: [(&str, &[u8]); 7] = [
        ("Host", b"example.com:8443"),
        ("Accept", b"*/*"),
        ("Connection", b"keep-alive, x-a, x-b"),
        ("X-A", b"1"),
        ("Via", b"1.1 cdn, 1.0 other"),
        ("X-Forwarded-For", b"203.0.113.9"),
        ("Cookie", b"session=0123456789abcdef"),
    ];
    let response: [(&str, &[u8]); 3] = [
        ("Content-Type", b"text/plain"),
        ("Content-Length", b"5"),
        ("Connection", b"close"),
    ];
    let facts = ForwardFacts::new(b"GET", b"/a?b=c", b"example.com:8443", endpoint)
        .client("[2001:db8::7]:5000".parse().ok())
        .listener("192.0.2.1:443".parse().ok())
        .https(true);
    let (mut out, mut target) = (FieldList::new(), Vec::new());
    for round in 0..2 {
        // The first round grows the buffers.
        MINE.with(|m| m.set(0));
        MINE_ON.with(|m| m.set(true));
        for _ in 0..1_000 {
            request_fields(&request, &facts, route, &config, &mut out, &mut target)
                .expect("request");
            response_fields(&response, route, &config, &mut out).expect("response");
        }
        MINE_ON.with(|m| m.set(false));
        let count = MINE.with(std::cell::Cell::get);
        assert!(round == 0 || count == 0, "{count} allocations");
    }
}

#[test]
fn test_allocations_per_proxied_request_are_bounded() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let up = origin();
    let running = proxy_net::proxy("127.0.0.1:0", [up.to_string()]).expect("proxy");
    let addr = running.local_addr().expect("addr");
    ALLOCATIONS.store(0, Ordering::SeqCst);
    BYTES.store(0, Ordering::SeqCst);
    // serve-net ends a connection after 1000 requests: measure 800 on each
    // of four, after a warm-up that fills the upstream pool and grows the
    // buffers to their working size.
    let (connections, each) = (4u64, 800u64);
    for _ in 0..connections {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_nodelay(true).expect("nodelay");
        s.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        exchange(&mut s, 50);
        ON.store(true, Ordering::SeqCst);
        exchange(&mut s, each as usize);
        ON.store(false, Ordering::SeqCst);
    }
    let requests = connections * each;
    let count = ALLOCATIONS.load(Ordering::SeqCst);
    let bytes = BYTES.load(Ordering::SeqCst);
    let per = count as f64 / requests as f64;
    println!(
        "allocations per request: {per:.2} ({count} in {requests}); bytes per request: {:.0}",
        bytes as f64 / requests as f64
    );
    assert!(
        count <= MAX_PER_REQUEST * requests,
        "{per:.2} allocations per request, bound {MAX_PER_REQUEST}"
    );
}
