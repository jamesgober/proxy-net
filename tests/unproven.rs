//! A server that just came back gets only what can be sent again, one
//! request at a time until it answered one well, and every way that request
//! can end gives its place back.

#![cfg(feature = "client")]

#[path = "support/account.rs"]
mod support;

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proxy_net::client::{Connector, RequestParts, UpstreamIo};
use proxy_net::core::{BodyFacts, ErrorClass, TimeoutKind};
use proxy_net::{Endpoint, EndpointAddr, Pool, Proxy, ProxyBuilder, Retry, Timeouts};

const A: &str = "10.0.0.1:80";
const B: &str = "10.0.0.2:80";
const C: &str = "10.0.0.3:80";

/// What a server does with its next request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Does {
    Answers(u16),
    /// Says it is ready, then answers once it is let through.
    Holds,
    /// The head, then a body that does not end.
    Streams,
    Refuses(ErrorClass),
    FailsSending,
    Resets,
    Garbage,
    Silent,
    Panics,
}

#[derive(Default)]
struct State {
    does: HashMap<String, Does>,
    got: Vec<String>,
}

#[derive(Clone)]
struct Servers {
    state: Arc<Mutex<State>>,
    arrived: Sender<()>,
    go: Arc<Mutex<Receiver<()>>>,
}

struct Io {
    does: Does,
    servers: Servers,
    name: String,
    asked: bool,
}

impl Servers {
    fn does(&self, server: &str, does: Does) {
        let mut s = self.state.lock().unwrap();
        s.does.insert(server.into(), does);
    }

    /// The requests each server got since the last call.
    fn got(&self, server: &str) -> usize {
        let mut s = self.state.lock().unwrap();
        let n = s.got.iter().filter(|n| *n == server).count();
        s.got.retain(|n| n != server);
        n
    }
}

impl Connector for Servers {
    fn connect(
        &self,
        addr: &EndpointAddr,
        _: &[u8],
        _: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
        let name = addr.to_string();
        let mut s = self.state.lock().unwrap();
        s.got.push(name.clone());
        let does = s.does.get(&name).copied().unwrap_or(Does::Answers(200));
        drop(s);
        if let Does::Refuses(class) = does {
            return Err(class);
        }
        Ok(Box::new(Io {
            does,
            servers: self.clone(),
            name,
            asked: false,
        }))
    }
}

impl UpstreamIo for Io {
    fn send(&mut self, _: &[u8], _: Instant) -> Result<(), ErrorClass> {
        if self.does == Does::FailsSending {
            return Err(ErrorClass::UpstreamReset);
        }
        self.asked = true;
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8], _: Instant, k: TimeoutKind) -> Result<usize, ErrorClass> {
        if !std::mem::take(&mut self.asked) {
            return Err(ErrorClass::Timeout(k));
        }
        let status = match self.does {
            Does::Answers(status) => status,
            Does::Holds => {
                let _ = self.servers.arrived.send(());
                let go = self.servers.go.lock().unwrap();
                let _ = go.recv_timeout(Duration::from_secs(20));
                200
            }
            Does::Streams => {
                let head = b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nx";
                buf[..head.len()].copy_from_slice(head);
                return Ok(head.len());
            }
            Does::Garbage => {
                buf[..8].copy_from_slice(b"garbage\n");
                return Ok(8);
            }
            Does::Silent => return Err(ErrorClass::Timeout(k)),
            Does::Panics => panic!("planted"),
            _ => return Err(ErrorClass::UpstreamReset),
        };
        let name = &self.name;
        let reply = format!(
            "HTTP/1.1 {status} X\r\nX-Server: {name}\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok"
        );
        buf[..reply.len()].copy_from_slice(reply.as_bytes());
        Ok(reply.len())
    }

    fn is_reusable(&mut self) -> bool {
        false
    }

    fn close(&mut self) {}
}

struct Setup {
    proxy: Proxy,
    servers: Servers,
    arrived: Mutex<Receiver<()>>,
    go: Sender<()>,
}

fn setup(pool: Pool) -> Setup {
    let (arrive, arrived) = channel();
    let (go, gone) = channel();
    let servers = Servers {
        state: Arc::default(),
        arrived: arrive,
        go: Arc::new(Mutex::new(gone)),
    };
    let proxy = ProxyBuilder::new()
        .pool("app", pool.timeouts(Timeouts::default()))
        .connector(servers.clone())
        .build()
        .expect("build");
    Setup {
        proxy,
        servers,
        arrived: Mutex::new(arrived),
        go,
    }
}

fn addr(server: &str) -> EndpointAddr {
    Endpoint::parse(server).expect("endpoint").addr().clone()
}

impl Setup {
    /// `B` leaves for a restart and is back.
    fn restart(&self, server: &str) {
        let h = self.proxy.handle();
        assert!(h.drain_endpoint("app", &addr(server)));
        assert!(h.restore_endpoint("app", &addr(server)));
        assert!(self.unproven(server));
    }

    fn arrives(&self) {
        let arrived = self.arrived.lock().unwrap();
        arrived
            .recv_timeout(Duration::from_secs(20))
            .expect("arrived");
    }

    fn unproven(&self, server: &str) -> bool {
        let health = self.proxy.handle().health();
        let all = &health.pools[0].endpoints;
        let e = all.iter().find(|e| e.addr == addr(server));
        e.expect("endpoint").unproven
    }

    /// One request; the status and the server that gave it.
    fn send(&self, method: &str) -> (u16, String) {
        send(&self.proxy, method)
    }
}

fn send(proxy: &Proxy, method: &str) -> (u16, String) {
    let parts = RequestParts {
        method: method.into(),
        target: "/".into(),
        host: b"a.test".as_slice().into(),
        body: if method == "POST" {
            BodyFacts::Length(1)
        } else {
            BodyFacts::None
        },
        ..RequestParts::default()
    };
    let mut f = proxy.forward(0, parts).expect("route");
    let body: &[u8] = if method == "POST" { b"x" } else { b"" };
    f.push_body(body, true).expect("request");
    match f.response() {
        Ok(head) => {
            let server = head.fields.get("x-server").unwrap_or(b"").to_vec();
            (head.status, String::from_utf8(server).expect("text"))
        }
        Err(e) => (e.status.unwrap_or(0), String::new()),
    }
}

fn two() -> Setup {
    setup(Pool::new([A, B]))
}

#[test]
fn test_configured_servers_start_proven() {
    let s = two();
    assert!(!s.unproven(A) && !s.unproven(B));
    for _ in 0..4 {
        assert_eq!(s.send("POST").0, 200);
    }
    assert_eq!((s.servers.got(A), s.servers.got(B)), (2, 2));
}

#[test]
fn test_uploads_wait_for_five_good_answers() {
    let s = two();
    s.restart(B);
    for good in 0..5 {
        for _ in 0..3 {
            assert_eq!(s.send("POST"), (200, A.into()), "after {good}");
        }
        while s.servers.got(B) == 0 {
            assert_eq!(s.send("GET").0, 200);
        }
    }
    assert!(!s.unproven(B));
    let _ = s.servers.got(A);
    for _ in 0..4 {
        assert_eq!(s.send("POST").0, 200);
    }
    assert_eq!((s.servers.got(A), s.servers.got(B)), (2, 2));
}

#[test]
fn test_one_request_at_a_time_until_the_first_good_answer() {
    let s = two();
    s.restart(B);
    s.servers.does(B, Does::Holds);
    std::thread::scope(|scope| {
        // The first repeatable request to get there has the place.
        let held = scope.spawn(|| {
            while s.servers.got(B) == 0 {
                assert_eq!(s.send("GET").0, 200);
            }
        });
        s.arrives();
        for _ in 0..20 {
            assert_eq!(s.send("GET"), (200, A.into()));
            assert_eq!(s.send("POST"), (200, A.into()));
        }
        s.servers.does(B, Does::Answers(200));
        s.go.send(()).expect("go");
        held.join().expect("join");
    });
    // It answered well: repeatable requests go there as to any other.
    let _ = (s.servers.got(A), s.servers.got(B));
    for _ in 0..4 {
        assert_eq!(s.send("GET").0, 200);
    }
    assert_eq!((s.servers.got(A), s.servers.got(B)), (2, 2));
}

/// Every way the one request can end: the next one may try again.
#[test]
fn test_every_ending_gives_the_place_back() {
    for does in [
        Does::Answers(200),
        Does::Answers(404),
        Does::Answers(500),
        Does::Streams,
        Does::Refuses(ErrorClass::Connect),
        Does::Refuses(ErrorClass::Breaker),
        Does::FailsSending,
        Does::Resets,
        Does::Garbage,
        Does::Silent,
        Does::Panics,
    ] {
        let s = two();
        s.restart(B);
        s.servers.does(B, does);
        for round in 0..3 {
            let mut tries = 0;
            while s.servers.got(B) == 0 {
                tries += 1;
                assert!(tries < 10, "{does:?}, round {round}: the place is gone");
                let _ = catch_unwind(AssertUnwindSafe(|| s.send("GET")));
            }
        }
        let health = s.proxy.handle().health();
        for e in &health.pools[0].endpoints {
            assert_eq!(e.active, 0, "{does:?}: still counted");
        }
        let _ = support::settled(&s.proxy.handle(), "unproven");
    }
}

#[test]
fn test_a_long_answer_does_not_hold_the_place() {
    let s = two();
    s.restart(B);
    s.servers.does(B, Does::Streams);
    let mut open = Vec::new();
    for _ in 0..8 {
        let parts = RequestParts {
            method: "GET".into(),
            target: "/".into(),
            host: b"a.test".as_slice().into(),
            ..RequestParts::default()
        };
        let mut f = s.proxy.forward(0, parts).expect("route");
        f.push_body(b"", true).expect("request");
        let _ = f.response().expect("response");
        open.push(f);
    }
    assert!(s.servers.got(B) > 1);
    // It fails one while those still run, and owes five answers again. None
    // of them has the place.
    s.servers.does(B, Does::Resets);
    for _ in 0..2 {
        let mut tries = 0;
        while s.servers.got(B) == 0 {
            tries += 1;
            assert!(tries < 10, "the place is gone");
            let _ = s.send("GET");
        }
    }
}

#[test]
fn test_a_live_change_keeps_the_place_taken_and_gives_it_back() {
    let s = two();
    s.restart(B);
    s.servers.does(B, Does::Holds);
    std::thread::scope(|scope| {
        let held = scope.spawn(|| {
            while s.servers.got(B) == 0 {
                let _ = s.send("GET");
            }
        });
        s.arrives();
        s.proxy
            .handle()
            .reload(ProxyBuilder::new().pool("app", Pool::new([A, B])))
            .expect("reload");
        for _ in 0..10 {
            assert_eq!(s.send("GET"), (200, A.into()));
        }
        // It answers, and then fails one: the place is asked for again.
        s.servers.does(B, Does::Resets);
        s.go.send(()).expect("go");
        held.join().expect("join");
    });
    for _ in 0..2 {
        let mut tries = 0;
        while s.servers.got(B) == 0 {
            tries += 1;
            assert!(tries < 10, "the place is gone");
            let _ = s.send("GET");
        }
    }
}

#[test]
fn test_an_error_from_an_unproven_server_is_tried_once_on_a_proven_one() {
    let s = setup(Pool::new([A, B, C]));
    s.restart(B);
    s.servers.does(B, Does::Answers(500));
    for _ in 0..30 {
        assert_eq!(s.send("GET").0, 200);
        assert_eq!(s.send("POST").0, 200);
    }
    assert!(s.servers.got(B) >= 5, "it was tried");
    // The second one fails too: its answer is the client's, with no third.
    s.servers.does(A, Does::Answers(503));
    s.servers.does(C, Does::Answers(503));
    let _ = (s.servers.got(A), s.servers.got(C));
    while s.servers.got(B) == 0 {
        let _ = (s.servers.got(A), s.servers.got(C));
        assert_eq!(s.send("GET").0, 503);
    }
    assert_eq!(s.servers.got(A) + s.servers.got(C), 1);
    let _ = support::settled(&s.proxy.handle(), "unproven");
}

#[test]
fn test_its_own_error_reaches_the_client_when_there_is_no_second_try() {
    // No budget, and no retries at all.
    for retry in [Retry::default().budget(0, 0), Retry::default().attempts(1)] {
        let s = setup(Pool::new([A, B]).retry(retry));
        s.restart(B);
        s.servers.does(B, Does::Answers(507));
        let mut seen = Vec::new();
        for _ in 0..8 {
            seen.push(s.send("GET"));
        }
        assert!(seen.contains(&(507, B.into())), "{seen:?}");
        let health = s.proxy.handle().health();
        assert!(health.pools[0].endpoints.iter().all(|e| e.active == 0));
        let _ = support::settled(&s.proxy.handle(), "unproven");
    }
}

#[test]
fn test_an_error_from_a_proven_server_is_its_answer() {
    let s = two();
    s.servers.does(B, Does::Answers(500));
    let got: Vec<u16> = (0..10).map(|_| s.send("GET").0).collect();
    assert_eq!(got.iter().filter(|c| **c == 500).count(), 5);
    assert!(!s.unproven(B));
}

#[test]
fn test_the_rule_steps_aside_when_too_few_are_proven() {
    // Both are back: nobody is proven, so both take everything.
    let s = two();
    s.restart(A);
    s.restart(B);
    for _ in 0..4 {
        assert_eq!(s.send("POST").0, 200);
    }
    assert_eq!((s.servers.got(A), s.servers.got(B)), (2, 2));
    // Two of three: more than half.
    let s = setup(Pool::new([A, B, C]));
    s.restart(A);
    s.restart(B);
    for _ in 0..3 {
        assert_eq!(s.send("POST").0, 200);
    }
    assert_eq!(s.servers.got(C), 1);
}

#[test]
fn test_a_server_added_live_is_unproven_and_a_failure_makes_one_so() {
    let s = two();
    s.proxy
        .handle()
        .reload(ProxyBuilder::new().pool("app", Pool::new([A, B, C])))
        .expect("reload");
    assert!(s.unproven(C) && !s.unproven(A) && !s.unproven(B));
    s.servers.does(B, Does::Resets);
    let failed = AtomicUsize::new(0);
    while s.servers.got(B) == 0 {
        failed.fetch_add(usize::from(s.send("POST").0 != 200), Ordering::Relaxed);
    }
    assert_eq!(failed.into_inner(), 1);
    assert!(s.unproven(B));
}
