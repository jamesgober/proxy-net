//! A kept upstream connection that the server closes, or writes to, while it
//! is idle is never given to the next request. A POST shows it: once sent it
//! is not retried, so on a dead connection it would fail.

#![cfg(feature = "serve")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use proxy_net::{EndpointAddr, Observer, Pool, ProxyBuilder};

/// What the server does to a connection that has been idle for a moment.
#[derive(Clone, Copy)]
enum Idle {
    Close,
    Write,
}

/// Counts the connections used: kept ones, and new ones.
#[derive(Clone, Default)]
struct Used(Arc<(AtomicU64, AtomicU64)>);

impl Observer for Used {
    fn connected(&self, _: &EndpointAddr, _: Duration, reused: bool) {
        let count = if reused { &self.0.0 } else { &self.0.1 };
        let _ = count.fetch_add(1, Ordering::SeqCst);
    }
}

/// Answers one request, leaves the connection idle, and then does `idle`.
fn one_request<S: Read + Write>(mut s: S, idle: Idle, done: &AtomicU64) {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut b) {
            Ok(1) => head.push(b[0]),
            _ => return,
        }
    }
    if head.starts_with(b"POST") && s.read_exact(&mut [0u8; 2]).is_err() {
        return;
    }
    let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    if s.write_all(answer).and_then(|()| s.flush()).is_err() {
        return;
    }
    // The proxy has read the answer by then and keeps the connection.
    std::thread::sleep(Duration::from_millis(50));
    match idle {
        Idle::Close => {
            drop(s);
            let _ = done.fetch_add(1, Ordering::SeqCst);
        }
        Idle::Write => {
            let _ = s.write_all(answer).and_then(|()| s.flush());
            let _ = done.fetch_add(1, Ordering::SeqCst);
            // Open until the proxy closes it.
            let _ = s.read(&mut b);
        }
    }
}

/// Starts a server that hands each accepted connection to `each`.
fn server(each: impl Fn(TcpStream) + Send + Sync + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let each = Arc::new(each);
    let _ = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(s) = stream else { continue };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let each = Arc::clone(&each);
            let _ = std::thread::spawn(move || each(s));
        }
    });
    addr
}

fn status_of(addr: SocketAddr, request: &[u8]) -> String {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    s.write_all(request).expect("write");
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).chars().take(12).collect()
}

/// Sends requests to `pool`, each after the server has dealt with the
/// connection of the one before.
fn no_request_gets_an_ended_connection(pool: Pool, done: &AtomicU64) {
    let used = Used::default();
    let running = ProxyBuilder::new()
        .pool("app", pool)
        .observer(used.clone())
        .build()
        .expect("build")
        .serve("127.0.0.1:0")
        .expect("serve");
    let addr = running.local_addr().expect("addr");
    let get = b"GET / HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n".as_slice();
    let post = b"POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";
    for i in 1..=6 {
        let request = if i % 3 == 1 { get } else { post.as_slice() };
        assert_eq!(status_of(addr, request), "HTTP/1.1 200", "request {i}");
        let until = Instant::now() + Duration::from_secs(10);
        while done.load(Ordering::SeqCst) < i {
            assert!(Instant::now() < until, "the server never got to {i}");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Time for it to arrive here.
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(used.0.0.load(Ordering::SeqCst), 0, "kept connections used");
    assert_eq!(used.0.1.load(Ordering::SeqCst), 6, "new connections");
}

fn plain(idle: Idle) {
    let done = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&done);
    let up = server(move |s| one_request(s, idle, &count));
    no_request_gets_an_ended_connection(Pool::new([up.to_string()]), &done);
}

#[test]
fn test_a_connection_closed_while_idle_is_not_used() {
    plain(Idle::Close);
}

#[test]
fn test_a_connection_written_to_while_idle_is_not_used() {
    plain(Idle::Write);
}

#[cfg(feature = "tls")]
mod tls {
    use super::*;
    use proxy_net::UpstreamTls;

    fn over_tls(idle: Idle) {
        let (chain, key) = (
            include_bytes!("data/upstream.pem"),
            include_bytes!("data/upstream.key"),
        );
        let tls = tls_net::server_from_pem(chain, key).expect("server");
        let done = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&done);
        let up = server(move |s| {
            if let Ok(s) = tls.accept_stream(s) {
                one_request(s, idle, &count);
            }
        });
        let roots = UpstreamTls::new().roots_pem(include_bytes!("data/ca.pem"));
        no_request_gets_an_ended_connection(Pool::new([up.to_string()]).tls(roots), &done);
    }

    #[test]
    fn test_a_tls_connection_closed_while_idle_is_not_used() {
        over_tls(Idle::Close);
    }

    #[test]
    fn test_a_tls_connection_written_to_while_idle_is_not_used() {
        over_tls(Idle::Write);
    }
}
