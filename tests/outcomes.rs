//! Which endings count for a server's health, over real sockets: what it
//! did, and not what it was asked for.

#![cfg(feature = "ws")]

#[path = "support/account.rs"]
mod support;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use proxy_net::core::EndpointState;
use proxy_net::{EndpointHealth, Limits, Outlier, Pool, ProxyBuilder, Route, Running};

/// A server that answers every connection with `text` and ends it.
fn server(text: String) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let _ = s.read(&mut [0u8; 4096]);
            let _ = s.write_all(text.as_bytes());
            let _ = s.shutdown(std::net::Shutdown::Write);
            while matches!(s.read(&mut [0u8; 4096]), Ok(n) if n > 0) {}
        }
    });
    addr
}

fn proxy(up: SocketAddr) -> Running {
    ProxyBuilder::new()
        .pool(
            "app",
            Pool::new([up.to_string()]).outlier(
                Outlier::default()
                    .consecutive_failures(3)
                    .max_ejected(100)
                    .panic_below(0),
            ),
        )
        .route(Route::any().to("app").websocket(true))
        .limits(
            Limits::default()
                .max_response_head(4096)
                .max_response_body(5000),
        )
        .build()
        .expect("build")
        .serve("127.0.0.1:0")
        .expect("serve")
}

/// Sends `request` four times. The status (0 without one) and the server.
fn four(up: SocketAddr, request: &str) -> (u16, EndpointHealth) {
    let running = proxy(up);
    let mut status = 0;
    for _ in 0..4 {
        let mut c = TcpStream::connect(running.local_addr().expect("addr")).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        c.write_all(request.as_bytes()).expect("write");
        let mut head = [0u8; 12];
        status = match c.read_exact(&mut head) {
            Ok(()) => String::from_utf8_lossy(&head[9..]).parse().expect("status"),
            Err(_) => 0,
        };
        if status != 101 {
            let _ = c.read_to_end(&mut Vec::new());
        }
    }
    let h = running.handle();
    let _ = support::settled(&h, request);
    let e = h.health().pools[0].endpoints[0].clone();
    (status, e)
}

const GET: &str = "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n";

fn upgrade(more: &str) -> String {
    format!(
        "GET / HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{more}\r\n"
    )
}

fn answers(status: &str, fields: &str, body: usize) -> String {
    let text = "x".repeat(body);
    format!("HTTP/1.1 {status}\r\nContent-Length: {body}\r\n{fields}\r\n{text}")
}

#[test]
fn test_an_answer_that_is_no_failure_does_not_count() {
    let wide = format!("X-Wide: {}\r\n", "x".repeat(6000));
    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1f40\r\n{}\r\n0\r\n\r\n",
        "x".repeat(8000)
    );
    for (what, text, request, status) in [
        ("an error page", answers("500 X", "", 2), GET.into(), 500),
        (
            "over max_response_body",
            answers("200 OK", "", 8000),
            GET.into(),
            502,
        ),
        ("the same, in chunks", chunked, GET.into(), 200),
        (
            "over max_response_head",
            answers("200 OK", &wide, 2),
            GET.into(),
            502,
        ),
        (
            "an upgrade, 401",
            answers("401 No", "", 0),
            upgrade(""),
            502,
        ),
        (
            "an upgrade, 403",
            answers("403 No", "", 0),
            upgrade(""),
            502,
        ),
        (
            "an upgrade, 200",
            answers("200 OK", "", 2),
            upgrade(""),
            502,
        ),
        ("an upgrade, 500", answers("500 X", "", 2), upgrade(""), 502),
        (
            "an upgrade, wide",
            answers("403 No", &"X: y\r\n".repeat(4000), 0),
            upgrade(""),
            502,
        ),
    ] {
        let (got, e) = four(server(text), &request);
        assert_eq!(e.attempts.started, 4, "{what}");
        assert!(!e.unproven, "{what}: {e:?}");
        assert!(!matches!(e.state, EndpointState::Ejected { .. }), "{what}");
        assert_eq!(got, status, "{what}");
    }
}

#[test]
fn test_a_failure_counts() {
    let accepts = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                   Connection: Upgrade\r\nSec-WebSocket-Accept: AAAAAAAAAAAAAAAAAAAAAAAAAAA=\r\n\r\n";
    let nobody = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("addr")
    };
    for (what, up, request) in [
        ("garbage", server("garbage\r\n\r\n".into()), GET.to_string()),
        ("no answer", server(String::new()), GET.to_string()),
        (
            "cut short",
            server("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nx".into()),
            GET.into(),
        ),
        (
            "an upgrade, garbage",
            server("garbage\r\n\r\n".into()),
            upgrade(""),
        ),
        ("an upgrade, no answer", server(String::new()), upgrade("")),
        (
            "an upgrade, a wrong 101",
            server(accepts.into()),
            upgrade(""),
        ),
        ("an upgrade, nobody there", nobody, upgrade("")),
    ] {
        let (_, e) = four(up, &request);
        assert!(e.unproven, "{what}: {e:?}");
        // Every head that arrives starts the count of failures again.
        let ejected = matches!(e.state, EndpointState::Ejected { .. });
        assert_eq!(ejected, what != "cut short", "{what}: {e:?}");
    }
}
