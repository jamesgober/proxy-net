//! Every request and every attempt at an endpoint has one ending in the
//! proxy's account, and it is the right one.

#![cfg(feature = "client")]

#[path = "support/account.rs"]
mod support;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use proxy_net::client::{Connector, RequestParts, UpstreamIo};
use proxy_net::core::{BodyFacts, ErrorClass, TimeoutKind};
use proxy_net::{Attempts, Endpoint, EndpointAddr, Limits, Pool, Proxy, ProxyBuilder, Retry};

/// What the next connection does.
#[derive(Clone, Copy, Debug)]
enum Does {
    Refuses,
    FailsSending,
    Resets,
    Silent,
    Garbage,
    Answers(u16),
    /// The head and part of the body, then an end.
    BreaksOff,
    /// A body that goes on.
    Endless,
}

/// Connections in the order of the script, whichever server they go to.
#[derive(Clone)]
struct Script(Arc<Mutex<VecDeque<Does>>>);

struct Io(Does, bool);

impl Connector for Script {
    fn connect(
        &self,
        _: &EndpointAddr,
        _: &[u8],
        _: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
        match self.0.lock().unwrap().pop_front().expect("in the script") {
            Does::Refuses => Err(ErrorClass::Connect),
            does => Ok(Box::new(Io(does, false))),
        }
    }
}

impl UpstreamIo for Io {
    fn send(&mut self, _: &[u8], _: Instant) -> Result<(), ErrorClass> {
        match self.0 {
            Does::FailsSending => Err(ErrorClass::UpstreamReset),
            _ => Ok(()),
        }
    }

    fn recv(&mut self, buf: &mut [u8], _: Instant, k: TimeoutKind) -> Result<usize, ErrorClass> {
        let first = !std::mem::replace(&mut self.1, true);
        let text = match self.0 {
            Does::Answers(s) => format!("HTTP/1.1 {s} X\r\nContent-Length: 2\r\n\r\nok"),
            Does::BreaksOff | Does::Endless if first => {
                "HTTP/1.1 200 OK\r\nContent-Length: 90000\r\n\r\nx".into()
            }
            Does::Endless => "x".into(),
            Does::BreaksOff => return Ok(0),
            Does::Garbage => "garbage\r\n\r\n".into(),
            Does::Silent => return Err(ErrorClass::Timeout(k)),
            _ => return Err(ErrorClass::UpstreamReset),
        };
        buf[..text.len()].copy_from_slice(text.as_bytes());
        Ok(text.len())
    }

    fn is_reusable(&mut self) -> bool {
        false
    }

    fn close(&mut self) {}
}

fn proxy(script: &[Does]) -> (Proxy, Script) {
    let script = Script(Arc::new(Mutex::new(script.iter().copied().collect())));
    let retry = Retry::default()
        .attempts(3)
        .on_status(&[503])
        .budget(100, 100);
    let proxy = ProxyBuilder::new()
        .pool(
            "app",
            Pool::new(["10.0.0.1:80", "10.0.0.2:80"]).retry(retry),
        )
        .limits(
            Limits::default()
                .max_request_body(1024)
                .request_buffer(1024),
        )
        .connector(script.clone())
        .build()
        .expect("build");
    (proxy, script)
}

/// Who ends the request, and when.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Client {
    Stays,
    LeavesBeforeTheAnswer,
    LeavesDuringIt,
    SendsTooMuch,
    /// Less than it declared.
    SendsTooLittle,
}

/// One request on `script`. The sum over both servers: started, answered,
/// cut, repeated, lost, unsent, abandoned.
fn ends(method: &str, client: Client, script: &[Does]) -> [u64; 7] {
    let (proxy, rest) = proxy(script);
    let post = method == "POST";
    let parts = RequestParts {
        method: method.into(),
        target: "/".into(),
        host: b"a.test".as_slice().into(),
        body: if client == Client::SendsTooLittle {
            BodyFacts::Length(5)
        } else if post {
            BodyFacts::Chunked
        } else {
            BodyFacts::None
        },
        ..RequestParts::default()
    };
    let mut f = proxy.forward(0, parts).expect("route");
    let body: &[u8] = if post { b"x" } else { b"" };
    let pushed = match client {
        Client::SendsTooMuch => f.push_body(&[b'x'; 2000], true),
        _ => f.push_body(body, true),
    };
    if pushed.is_ok() && client != Client::LeavesBeforeTheAnswer && f.response().is_ok() {
        let mut out = Vec::new();
        while let Ok(false) = f.read_body(&mut out, 1) {
            if client == Client::LeavesDuringIt {
                break;
            }
            out.clear();
        }
    }
    drop(f);
    assert!(rest.0.lock().unwrap().is_empty(), "the script was played");
    let (_, attempts) = support::settled(&proxy.handle(), &format!("{method} {script:?}"));
    // Every try goes to the other server, so both have their share.
    let (one, two) = (attempts[0].started, attempts[1].started);
    assert!(
        one.abs_diff(two) <= 1,
        "{method} {script:?}: {one} and {two}"
    );
    let sum = |of: fn(&Attempts) -> u64| attempts.iter().map(of).sum();
    [
        sum(|a| a.started),
        sum(|a| a.answered),
        sum(|a| a.cut),
        sum(|a| a.repeated),
        sum(|a| a.lost),
        sum(|a| a.unsent),
        sum(|a| a.abandoned),
    ]
}

#[test]
fn test_every_attempt_has_its_ending() {
    use Client::{LeavesBeforeTheAnswer, LeavesDuringIt, SendsTooLittle, SendsTooMuch, Stays};
    use Does::{Answers, BreaksOff, Endless, FailsSending, Garbage, Refuses, Resets, Silent};
    #[rustfmt::skip]
    let cases: &[(&str, Client, &[Does], [u64; 7])] = &[
        //                                                  st an cu re lo un ab
        ("GET", Stays, &[Answers(200)],                    [1, 1, 0, 0, 0, 0, 0]),
        ("GET", Stays, &[Answers(500)],                    [1, 1, 0, 0, 0, 0, 0]),
        // A status that is tried again: the server did answer.
        ("GET", Stays, &[Answers(503), Answers(200)],      [2, 2, 0, 0, 0, 0, 0]),
        ("GET", Stays, &[Answers(503); 3],                 [3, 3, 0, 0, 0, 0, 0]),
        // Nothing was sent.
        ("POST", Stays, &[Refuses, Answers(200)],          [2, 1, 0, 0, 0, 1, 0]),
        ("GET", Stays, &[Refuses; 3],                      [3, 0, 0, 0, 0, 3, 0]),
        ("POST", SendsTooLittle, &[Answers(200)],          [1, 0, 0, 0, 0, 1, 0]),
        // Sent without an answer: repeated when it is sent again, not when
        // the next server could not be reached either.
        ("GET", Stays, &[Resets, Answers(200)],            [2, 1, 0, 1, 0, 0, 0]),
        ("GET", Stays, &[FailsSending, Answers(200)],      [2, 1, 0, 1, 0, 0, 0]),
        ("GET", Stays, &[Resets, Refuses, Answers(200)],   [3, 1, 0, 1, 0, 1, 0]),
        ("GET", Stays, &[Resets, Refuses, Refuses],        [3, 0, 0, 0, 1, 2, 0]),
        ("GET", Stays, &[Resets; 3],                       [3, 0, 0, 2, 1, 0, 0]),
        ("POST", Stays, &[Resets],                         [1, 0, 0, 0, 1, 0, 0]),
        ("POST", Stays, &[FailsSending],                   [1, 0, 0, 0, 1, 0, 0]),
        ("GET", Stays, &[Silent],                          [1, 0, 0, 0, 1, 0, 0]),
        ("GET", Stays, &[Garbage],                         [1, 0, 0, 0, 1, 0, 0]),
        ("GET", Stays, &[BreaksOff],                       [1, 0, 1, 0, 0, 0, 0]),
        ("GET", Stays, &[Resets, BreaksOff],               [2, 0, 1, 1, 0, 0, 0]),
        ("GET", LeavesDuringIt, &[Endless],                [1, 0, 0, 0, 0, 0, 1]),
        // Before an attempt began.
        ("GET", LeavesBeforeTheAnswer, &[],                [0, 0, 0, 0, 0, 0, 0]),
        ("POST", SendsTooMuch, &[],                        [0, 0, 0, 0, 0, 0, 0]),
    ];
    for (method, client, script, expected) in cases {
        let got = ends(method, *client, script);
        assert_eq!(got, *expected, "{method} {client:?} {script:?}");
    }
}

#[test]
fn test_a_live_change_keeps_the_account() {
    let (proxy, _) = proxy(&[Does::Answers(200), Does::Resets]);
    let parts = |method: &str| RequestParts {
        method: method.into(),
        target: "/".into(),
        host: b"a.test".as_slice().into(),
        ..RequestParts::default()
    };
    let run = |method: &str| {
        let mut f = proxy.forward(0, parts(method)).expect("route");
        let _ = f.push_body(b"", true);
        if f.response().is_ok() {
            while let Ok(false) = f.read_body(&mut Vec::new(), 1) {}
        }
    };
    let h = proxy.handle();
    run("GET");
    for more in ["10.0.0.3:80", "10.0.0.4:80"] {
        let now: Vec<Endpoint> = ["10.0.0.1:80", "10.0.0.2:80", more]
            .iter()
            .map(|a| a.parse().expect("address"))
            .collect();
        h.set_endpoints("app", &now).expect("change");
    }
    run("POST");
    let (_, attempts) = support::settled(&h, "changed");
    assert_eq!(attempts.iter().map(|a| a.answered).sum::<u64>(), 1);
    assert_eq!(attempts.iter().map(|a| a.lost).sum::<u64>(), 1);
}

/// Requests over real sockets.
#[cfg(feature = "serve")]
mod requests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use proxy_net::client::{Connector, UpstreamIo};
    use proxy_net::core::ErrorClass;
    use proxy_net::serve_net::{KeepAlive, ListenerSpec, Server, Workers};
    use proxy_net::{
        Attempts, EndpointAddr, Limits, Outlier, Pool, ProxyBuilder, Retry, Route, Timeouts,
    };

    use super::{Does, Io, support};

    /// An upstream that answers every connection with `text` and ends it.
    fn upstream(text: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { continue };
                let _ = s.read(&mut [0u8; 4096]);
                let _ = s.write_all(text.as_bytes());
                let _ = s.shutdown(std::net::Shutdown::Write);
                let _ = s.read(&mut [0u8; 4096]);
            }
        });
        addr
    }

    /// The status (0 when the connection closed without one), and answered,
    /// refused, failed.
    fn ends(up: SocketAddr, request: &str) -> (u16, [u64; 3]) {
        let running = ProxyBuilder::new()
            .pool(
                "app",
                Pool::new([up.to_string()])
                    .retry(Retry::default().attempts(1))
                    .timeouts(Timeouts::default().connect(Duration::from_secs(1))),
            )
            .route(Route::any().path("/app").to("app"))
            .limits(
                Limits::default()
                    .max_request_body(2048)
                    .request_buffer(1024),
            )
            .build()
            .expect("build")
            .serve("127.0.0.1:0")
            .expect("serve");
        let mut c = TcpStream::connect(running.local_addr().expect("addr")).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        c.write_all(request.as_bytes()).expect("write");
        let mut text = Vec::new();
        let _ = c.read_to_end(&mut text);
        let text = String::from_utf8_lossy(&text);
        let status = text.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0);
        let (r, _) = support::settled(&running.handle(), request);
        assert_eq!((r.started, r.left), (1, 0), "{request}: {r:?}");
        (status, [r.answered, r.refused, r.failed])
    }

    #[test]
    fn test_every_request_has_its_ending() {
        let ok = upstream("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let missing = upstream("HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n");
        let cut = upstream("HTTP/1.1 200 OK\r\nContent-Length: 90\r\n\r\nok");
        let garbage = upstream("garbage\r\n\r\n");
        let nobody = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("addr")
        };
        let get = "GET /app HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n";
        let post = |length: usize, body: &str| {
            format!(
                "POST /app HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\
                 Content-Length: {length}\r\n\r\n{body}"
            )
        };
        let elsewhere = get.replace("/app", "/else");
        let bad_chunk = "POST /app HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\
                         Transfer-Encoding: chunked\r\n\r\nzz\r\n";
        for (up, request, status, expected) in [
            (ok, get.to_string(), 200, [1, 0, 0]),
            (ok, post(2, "ab"), 200, [1, 0, 0]),
            // What the server says is its answer, whatever the status.
            (missing, get.to_string(), 404, [1, 0, 0]),
            (ok, elsewhere, 404, [0, 1, 0]),
            (ok, bad_chunk.to_string(), 400, [0, 1, 0]),
            (nobody, get.to_string(), 502, [0, 0, 1]),
            (garbage, get.to_string(), 502, [0, 0, 1]),
            (cut, get.to_string(), 200, [0, 0, 1]),
        ] {
            let got = ends(up, &request);
            assert_eq!(got, (status, expected), "{request}");
        }
    }

    #[test]
    fn test_an_upload_over_a_limit_that_just_shrank_is_refused() {
        let up = upstream("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let config = |most: u64| {
            ProxyBuilder::new()
                .pool("app", Pool::new([up.to_string()]))
                .limits(
                    Limits::default()
                        .max_request_body(most)
                        .request_buffer(1024),
                )
        };
        let running = config(1 << 20)
            .build()
            .expect("build")
            .serve("127.0.0.1:0")
            .expect("serve");
        running.handle().reload(config(1024)).expect("reload");
        let mut c = TcpStream::connect(running.local_addr().expect("addr")).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let body = "x".repeat(1500);
        let request = format!(
            "POST / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\
             Transfer-Encoding: chunked\r\n\r\n5dc\r\n{body}\r\n0\r\n\r\n"
        );
        c.write_all(request.as_bytes()).expect("write");
        let mut head = [0u8; 12];
        c.read_exact(&mut head).expect("an answer");
        assert_eq!(&head[9..], b"413");
        let (r, attempts) = support::settled(&running.handle(), "a smaller limit");
        assert_eq!((r.started, r.refused), (1, 1), "{r:?}");
        assert_eq!(attempts[0].started, 0);
    }

    #[cfg(feature = "ws")]
    #[test]
    fn test_an_upgrade_the_server_declines() {
        let up = upstream("HTTP/1.1 403 No\r\nContent-Length: 0\r\n\r\n");
        let running = ProxyBuilder::new()
            .pool("app", Pool::new([up.to_string()]))
            .route(Route::any().to("app").websocket(true))
            .build()
            .expect("build")
            .serve("127.0.0.1:0")
            .expect("serve");
        let mut c = TcpStream::connect(running.local_addr().expect("addr")).expect("connect");
        c.write_all(
            b"GET / HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .expect("write");
        let mut head = [0u8; 12];
        c.read_exact(&mut head).expect("an answer");
        assert_eq!(&head[9..], b"502");
        drop(c);
        let (r, attempts) = support::settled(&running.handle(), "declined");
        assert_eq!((r.started, r.failed), (1, 1), "{r:?}");
        assert_eq!((attempts[0].started, attempts[0].cut), (1, 1));
    }

    /// A server that does the next thing each time, out of step with the
    /// requests. What ends the client's connection is rare, so that the
    /// system does not run out of ports.
    struct Varied(AtomicU64);

    impl Connector for Varied {
        fn connect(
            &self,
            _: &EndpointAddr,
            _: &[u8],
            _: Instant,
        ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
            let n = self.0.fetch_add(1, Ordering::Relaxed);
            let n = n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52;
            let does = match (n, n >> 8) {
                (0, _) => Does::BreaksOff,
                (1, _) => Does::Endless,
                (_, 0) => return Err(ErrorClass::Connect),
                (_, 1) => Does::Resets,
                (_, 2) => Does::Silent,
                (_, 3) => Does::Garbage,
                (_, 4 | 5) => Does::Answers(503),
                (_, 6) => Does::Answers(500),
                _ => Does::Answers(200),
            };
            Ok(Box::new(Io(does, false)))
        }
    }

    /// Where the whole answer that begins at `at` ends.
    fn take(got: &[u8], at: usize) -> Option<usize> {
        let head = got[at..].windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        let text = String::from_utf8_lossy(&got[at..at + head]).to_ascii_lowercase();
        let (_, length) = text.split_once("content-length: ")?;
        let length: usize = length.split('\r').next()?.parse().ok()?;
        let end = at + head + length;
        (got.len() >= end).then_some(end)
    }

    /// Ten million requests through the server that end in every way there
    /// is: each request and each attempt has one ending, and none is
    /// unaccounted. Run in release:
    /// `cargo test --release --test account -- --ignored --nocapture`.
    #[test]
    #[ignore = "long"]
    fn test_ten_million_requests_have_their_endings() {
        const ALL: u64 = 10_000_000;
        const AT_ONCE: usize = 50;
        let retry = Retry::default()
            .attempts(3)
            .on_status(&[503])
            .budget(100, 1000);
        let proxy = ProxyBuilder::new()
            .pool(
                "app",
                Pool::new(["10.0.0.1:80", "10.0.0.2:80", "10.0.0.3:80"])
                    .retry(retry)
                    .outlier(Outlier::default().consecutive_failures(0)),
            )
            .route(Route::any().path("/app").to("app"))
            .connector(Varied(AtomicU64::new(0)))
            .build()
            .expect("build");
        // A server of its own, for connections that last: every one that ends
        // keeps a port for a while, and Windows has 16,384.
        let server = Server::builder()
            .listener(ListenerSpec::tcp("long", "127.0.0.1:0"))
            .workers(Workers::blocking(64))
            .keep_alive(KeepAlive::new().max_requests(u32::MAX))
            .serve(proxy.service())
            .expect("serve");
        let addr = server.local_addr().expect("addr");
        let h = proxy.handle();
        // Every eleventh is an upload.
        let mut batch = Vec::new();
        for i in 1..AT_ONCE {
            let text = if i % 11 == 0 {
                "POST /app HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\n\r\nx"
            } else {
                "GET /app HTTP/1.1\r\nHost: a\r\n\r\n"
            };
            batch.extend_from_slice(text.as_bytes());
        }
        // The last one has no route in one batch of 200: serve-net ends the
        // connection after a refusal.
        let with_last = |path: &str| {
            let last = format!("GET {path} HTTP/1.1\r\nHost: a\r\n\r\n");
            [&batch[..], last.as_bytes()].concat()
        };
        let (batch, refused) = (with_last("/app"), with_last("/else"));
        let sent = AtomicU64::new(0);
        let connections = AtomicU64::new(0);
        let begun = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..12 {
                let _ = s.spawn(|| {
                    while h.stats().requests.started < ALL {
                        let mut c = TcpStream::connect(addr).expect("connect");
                        let _ = connections.fetch_add(1, Ordering::Relaxed);
                        let long = Some(Duration::from_secs(20));
                        c.set_read_timeout(long).expect("timeout");
                        // Until the proxy ends the connection, or an answer
                        // that does not end comes: then the client leaves.
                        'connection: while h.stats().requests.started < ALL {
                            let n = sent.fetch_add(1, Ordering::Relaxed);
                            let batch = if n % 200 == 0 { &refused } else { &batch };
                            if c.write_all(batch).is_err() {
                                break;
                            }
                            let (mut got, mut buf) = (Vec::new(), [0u8; 16 * 1024]);
                            let (mut at, mut answers) = (0, 0);
                            while answers < AT_ONCE {
                                match c.read(&mut buf) {
                                    Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                                    _ => break 'connection,
                                }
                                while let Some(end) = take(&got, at) {
                                    (at, answers) = (end, answers + 1);
                                }
                                if got.len() - at > 20_000 {
                                    break 'connection;
                                }
                            }
                        }
                    }
                });
            }
        });
        let took = begun.elapsed();
        let (r, attempts) = support::settled(&h, "ten million");
        let sum = |of: fn(&Attempts) -> u64| attempts.iter().map(of).sum::<u64>();
        let (started, n) = (sum(|a| a.started), r.started);
        eprintln!("account: {n} requests, {started} attempts, none unaccounted, {took:.1?}");
        let connections = connections.into_inner();
        eprintln!("{connections} connections, {r:?}\n{attempts:?}");
        assert!(connections < 12_000, "{connections}: short of ports");
        assert!(r.started >= ALL && r.answered > ALL / 2);
        for (n, what) in [
            (r.refused, "refused"),
            (r.failed, "failed"),
            (r.left, "left"),
            (sum(|a| a.cut), "cut"),
            (sum(|a| a.repeated), "repeated"),
            (sum(|a| a.lost), "lost"),
            (sum(|a| a.unsent), "unsent"),
            (sum(|a| a.abandoned), "abandoned"),
        ] {
            assert!(n > 0, "{what}: {r:?} {attempts:?}");
        }
    }
}
