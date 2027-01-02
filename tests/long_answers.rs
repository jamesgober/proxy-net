//! Answers and uploads that take longer than one idle time: each piece
//! starts the time again, a slow client does not use up the server's, and
//! `Timeouts::total` ends an exchange while bytes flow.

#![cfg(feature = "client")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use proxy_net::client::{Failure, Forward, RequestParts};
use proxy_net::core::{BodyFacts, ErrorClass, TimeoutKind};
use proxy_net::{EndpointHealth, Limits, Pool, Proxy, ProxyBuilder, Timeouts};

const IDLE: Duration = Duration::from_millis(400);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A server that reads a request head and then does `then`.
fn server(then: impl Fn(&mut TcpStream) + Send + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let _ = s.set_nodelay(true);
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && matches!(s.read(&mut b), Ok(1)) {
                head.push(b[0]);
            }
            then(&mut s);
        }
    });
    addr
}

fn proxy(server: SocketAddr, total: Option<Duration>) -> Proxy {
    let mut times = Timeouts::default()
        .connect(ms(500))
        .response_head(IDLE)
        .read_idle(IDLE)
        .write_idle(IDLE);
    if let Some(t) = total {
        times = times.total(t);
    }
    ProxyBuilder::new()
        .pool("app", Pool::new([server.to_string()]).timeouts(times))
        .limits(Limits::default().request_buffer(1024))
        .build()
        .expect("build")
}

fn begin(proxy: &Proxy, method: &str, body: BodyFacts) -> Forward {
    let parts = RequestParts {
        method: method.into(),
        target: "/".into(),
        host: b"a.test".as_slice().into(),
        body,
        ..RequestParts::default()
    };
    proxy.forward(0, parts).expect("route")
}

/// Reads the whole body, `pause` between two pieces. Its length.
fn body(f: &mut Forward, pause: Duration) -> Result<usize, Failure> {
    let (mut all, mut out) = (0, Vec::new());
    loop {
        out.clear();
        let ended = f.read_body(&mut out, 16 * 1024)?;
        all += out.len();
        if ended {
            return Ok(all);
        }
        std::thread::sleep(pause);
    }
}

fn get(proxy: &Proxy, pause: Duration) -> Result<usize, Failure> {
    let mut f = begin(proxy, "GET", BodyFacts::None);
    f.push_body(b"", true)?;
    let head = f.response()?;
    assert_eq!(head.status, 200);
    body(&mut f, pause)
}

fn endpoint(proxy: &Proxy) -> EndpointHealth {
    proxy.handle().health().pools[0].endpoints[0].clone()
}

/// `n` bytes, one each `every`.
fn trickles(n: usize, every: Duration) -> SocketAddr {
    server(move |s| {
        let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n");
        for _ in 0..n {
            std::thread::sleep(every);
            if s.write_all(b"x").is_err() {
                return;
            }
        }
    })
}

#[test]
fn test_an_answer_longer_than_the_idle_time_arrives_whole() {
    let p = proxy(trickles(40, ms(50)), None);
    assert_eq!(get(&p, Duration::ZERO).expect("whole"), 40);
    let e = endpoint(&p);
    assert!(!e.unproven, "{e:?}");
    assert_eq!((e.attempts.answered, e.attempts.cut), (1, 0));
}

#[test]
fn test_a_client_that_reads_slowly_does_not_use_up_the_servers_time() {
    let big = server(|s| {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 200000\r\n\r\n");
        let _ = s.write_all(&[b'x'; 200_000]);
    });
    let p = proxy(big, None);
    let mut f = begin(&p, "GET", BodyFacts::None);
    f.push_body(b"", true).expect("request");
    let _ = f.response().expect("head");
    let mut out = Vec::new();
    assert!(!f.read_body(&mut out, 16 * 1024).expect("first piece"));
    std::thread::sleep(IDLE + ms(200));
    assert_eq!(
        out.len() + body(&mut f, Duration::ZERO).expect("rest"),
        200_000
    );
    drop(f);
    assert!(!endpoint(&p).unproven);
}

#[test]
fn test_a_server_that_stops_in_the_middle_is_noticed() {
    let stops = server(|s| {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nx");
        let _ = s.read(&mut [0u8; 1]);
    });
    let p = proxy(stops, None);
    let begun = Instant::now();
    let class = get(&p, Duration::ZERO).expect_err("cut").class;
    assert_eq!(class, ErrorClass::Timeout(TimeoutKind::ReadIdle));
    assert!(begun.elapsed() < IDLE * 4, "{:?}", begun.elapsed());
    let e = endpoint(&p);
    assert!(e.unproven);
    assert_eq!((e.attempts.answered, e.attempts.cut), (0, 1));
}

#[test]
fn test_the_total_time_ends_an_answer_while_bytes_flow() {
    let p = proxy(trickles(60, ms(50)), Some(ms(800)));
    let begun = Instant::now();
    let class = get(&p, Duration::ZERO).expect_err("over").class;
    assert_eq!(class, ErrorClass::Timeout(TimeoutKind::Total));
    let took = begun.elapsed();
    assert!(took >= ms(750) && took < ms(2000), "{took:?}");
    let e = endpoint(&p);
    assert_eq!((e.attempts.answered, e.attempts.cut), (0, 1));
    // The server did its part until then.
    assert!(!e.unproven, "{e:?}");
}

#[test]
fn test_the_total_time_ends_a_wait_that_may_be_longer() {
    for (what, begins) in [
        ("no answer", ""),
        ("a stop", "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nx"),
    ] {
        let stops = server(move |s| {
            let _ = s.write_all(begins.as_bytes());
            let _ = s.read(&mut [0u8; 1]);
        });
        let times = Timeouts::default().connect(ms(500)).total(ms(600));
        let p = ProxyBuilder::new()
            .pool("app", Pool::new([stops.to_string()]).timeouts(times))
            .build()
            .expect("build");
        // The other times are a minute: a wait must not take that long.
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || tell.send(get(&p, Duration::ZERO).map_err(|f| f.class)));
        let got = told.recv_timeout(ms(5000)).expect(what);
        assert_eq!(got, Err(ErrorClass::Timeout(TimeoutKind::Total)), "{what}");
    }
}

/// Reads `n` bytes, then answers.
fn reads(n: usize) -> SocketAddr {
    server(move |s| {
        let mut left = n;
        let mut buf = [0u8; 4096];
        while left > 0 {
            match s.read(&mut buf) {
                Ok(got) if got > 0 => left = left.saturating_sub(got),
                _ => return,
            }
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    })
}

#[test]
fn test_an_upload_from_a_slow_client_arrives_whole() {
    const PIECE: usize = 2000;
    let p = proxy(reads(4 * PIECE), None);
    let mut f = begin(&p, "POST", BodyFacts::Length(4 * PIECE as u64));
    for i in 0..4 {
        if i > 0 {
            std::thread::sleep(IDLE + ms(200));
        }
        f.push_body(&[b'x'; PIECE], i == 3).expect("piece");
    }
    assert_eq!(f.response().expect("head").status, 200);
    assert_eq!(body(&mut f, Duration::ZERO).expect("body"), 2);
    drop(f);
    assert!(!endpoint(&p).unproven);
}

#[test]
fn test_many_pieces_do_not_give_a_silent_server_more_time() {
    let p = proxy(reads(usize::MAX), None);
    let mut f = begin(&p, "POST", BodyFacts::Chunked);
    for i in 0..30 {
        f.push_body(&[b'x'; 2000], i == 29).expect("piece");
    }
    let begun = Instant::now();
    let class = f.response().expect_err("silent").class;
    assert_eq!(class, ErrorClass::Timeout(TimeoutKind::ResponseHead));
    assert!(begun.elapsed() < IDLE * 4, "{:?}", begun.elapsed());
    drop(f);
    assert!(endpoint(&p).unproven);
}

/// Uploads until the server has answered or the exchange failed.
fn upload(p: &Proxy) -> Result<u16, Failure> {
    let mut f = begin(p, "POST", BodyFacts::Chunked);
    let piece = vec![b'x'; 256 * 1024];
    for _ in 0..200 {
        f.push_body(&piece, false)?;
    }
    f.push_body(b"", true)?;
    let status = f.response()?.status;
    let _ = body(&mut f, Duration::ZERO)?;
    Ok(status)
}

/// It may have refused the upload: what it said is not readable any more.
#[test]
fn test_a_server_that_breaks_off_an_upload_does_not_count() {
    let refuses = server(|s| {
        let _ = s.write_all(b"HTTP/1.1 413 Too Large\r\nContent-Length: 2\r\n\r\nno");
    });
    let p = proxy(refuses, None);
    let f = upload(&p).expect_err("broken off");
    assert_eq!((f.class, f.status), (ErrorClass::UpstreamReset, Some(502)));
    let e = endpoint(&p);
    assert!(!e.unproven, "{e:?}");
    assert_eq!((e.attempts.lost, e.attempts.unaccounted), (1, 0));
}

#[test]
fn test_a_server_that_stops_reading_an_upload_is_noticed() {
    let p = proxy(server(|_| std::thread::sleep(ms(3000))), None);
    let class = upload(&p).expect_err("stuck").class;
    assert_eq!(class, ErrorClass::Timeout(TimeoutKind::WriteIdle));
    let e = endpoint(&p);
    assert!(e.unproven, "{e:?}");
    assert_eq!((e.attempts.lost, e.attempts.unaccounted), (1, 0));
}
