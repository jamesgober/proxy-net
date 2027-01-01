//! What the balancer and the adaptive limit learn from requests: the
//! endpoint's own time and answers, kept across live changes.

#![cfg(feature = "client")]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proxy_net::client::{Connector, Forward, RequestParts, UpstreamIo};
use proxy_net::core::{BodyFacts, ErrorClass, LimitKind, TimeoutKind};
use proxy_net::{
    Balance, Endpoint, EndpointAddr, EndpointHealth, Limits, Pool, PoolLimits, Proxy, ProxyBuilder,
    ProxyProtocol,
};

/// What the endpoint on port `80 + i` does: the time to its response head,
/// and its status.
#[derive(Clone, Copy)]
struct Server(Duration, u16);

/// Connects to scripted servers in memory and keeps each dial's prelude.
#[derive(Clone)]
struct Servers {
    servers: Vec<Server>,
    requests: Arc<Vec<AtomicU32>>,
    preludes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Servers {
    fn new(servers: &[Server]) -> Servers {
        Servers {
            servers: servers.to_vec(),
            requests: Arc::new(servers.iter().map(|_| AtomicU32::new(0)).collect()),
            preludes: Arc::default(),
        }
    }

    fn requests(&self, i: usize) -> u32 {
        self.requests[i].load(Ordering::SeqCst)
    }
}

struct Io {
    server: Server,
    waiting: Vec<u8>,
}

impl Connector for Servers {
    fn connect(
        &self,
        endpoint: &EndpointAddr,
        prelude: &[u8],
        _deadline: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
        let i = usize::from(endpoint.port()) - 80;
        let _ = self.requests[i].fetch_add(1, Ordering::SeqCst);
        self.preludes.lock().expect("lock").push(prelude.to_vec());
        Ok(Box::new(Io {
            server: self.servers[i],
            waiting: Vec::new(),
        }))
    }
}

impl UpstreamIo for Io {
    fn send(&mut self, _bytes: &[u8], _deadline: Instant) -> Result<(), ErrorClass> {
        self.waiting = format!(
            "HTTP/1.1 {} Status\r\nContent-Length: 2\r\n\r\nok",
            self.server.1
        )
        .into_bytes();
        Ok(())
    }

    fn recv(
        &mut self,
        buf: &mut [u8],
        _deadline: Instant,
        kind: TimeoutKind,
    ) -> Result<usize, ErrorClass> {
        if self.waiting.is_empty() {
            return Err(ErrorClass::Timeout(kind));
        }
        std::thread::sleep(self.server.0);
        let n = self.waiting.len().min(buf.len());
        buf[..n].copy_from_slice(&self.waiting[..n]);
        let _ = self.waiting.drain(..n);
        Ok(n)
    }

    fn is_reusable(&mut self) -> bool {
        self.waiting.is_empty()
    }

    fn close(&mut self) {}
}

fn endpoint(i: usize) -> Endpoint {
    Endpoint::parse(&format!("192.0.2.1:{}", 80 + i)).expect("endpoint")
}

fn pool(endpoints: usize) -> Pool {
    (0..endpoints).fold(Pool::new(Vec::<&str>::new()), |p, i| {
        p.endpoint(endpoint(i))
    })
}

fn proxy(pool: Pool, servers: &Servers) -> Proxy {
    ProxyBuilder::new()
        .pool("app", pool)
        .connector(servers.clone())
        .build()
        .expect("build")
}

fn request(proxy: &Proxy, method: &str) -> Forward {
    let parts = RequestParts {
        method: method.into(),
        target: "/".into(),
        host: b"a.test".as_slice().into(),
        ..RequestParts::default()
    };
    proxy.forward(0, parts).expect("route")
}

/// One GET; the client starts to read the body `pause` after the head.
fn get(proxy: &Proxy, pause: Duration) -> u16 {
    let mut f = request(proxy, "GET");
    f.push_body(b"", true).expect("request");
    let status = f.response().expect("response").status;
    std::thread::sleep(pause);
    let mut body = Vec::new();
    while !f.read_body(&mut body, 1024).expect("body") {}
    assert_eq!(body, b"ok");
    status
}

fn health(proxy: &Proxy, i: usize) -> EndpointHealth {
    proxy.handle().health().pools[0].endpoints[i].clone()
}

#[test]
fn test_latency_is_the_time_to_the_response_head() {
    let servers = Servers::new(&[Server(Duration::from_millis(100), 200)]);
    let p = proxy(pool(1), &servers);
    assert_eq!(get(&p, Duration::ZERO), 200);
    let latency = Duration::from_nanos(health(&p, 0).latency_ns);
    assert!(latency >= Duration::from_millis(99), "{latency:?}");

    // A client that takes its time to read says nothing about the endpoint.
    let servers = Servers::new(&[Server(Duration::ZERO, 200)]);
    let p = proxy(pool(1), &servers);
    assert_eq!(get(&p, Duration::from_secs(1)), 200);
    let latency = Duration::from_nanos(health(&p, 0).latency_ns);
    assert!(latency < Duration::from_millis(500), "{latency:?}");
}

#[test]
fn test_slow_clients_do_not_lower_the_adaptive_limit() {
    let servers = Servers::new(&[Server(Duration::from_millis(10), 200)]);
    let pool = Pool::new(Vec::<&str>::new())
        .endpoint(endpoint(0).max_connections(8))
        .limits(PoolLimits::default().adaptive_concurrency(true));
    let p = proxy(pool, &servers);
    for _ in 0..24 {
        let _ = get(&p, Duration::ZERO);
    }
    for _ in 0..40 {
        let _ = get(&p, Duration::from_millis(60));
    }
    let limit = health(&p, 0).adaptive_limit.expect("limit");
    assert!(limit >= 6, "{limit}");
}

#[test]
fn test_a_live_change_keeps_what_was_measured() {
    let servers = Servers::new(&[
        Server(Duration::from_millis(20), 200),
        Server(Duration::ZERO, 200),
    ]);
    let p = proxy(pool(1), &servers);
    let _ = get(&p, Duration::ZERO);
    let latency = health(&p, 0).latency_ns;
    let mut running = request(&p, "GET");
    running.push_body(b"", true).expect("request");
    let _ = running.response().expect("response");
    assert_eq!(health(&p, 0).active, 1);
    // The endpoint stays, at another position.
    p.handle()
        .set_endpoints("app", &[endpoint(1), endpoint(0)])
        .expect("change");
    let (new, kept) = (health(&p, 0), health(&p, 1));
    assert_eq!((new.active, new.latency_ns), (0, 0));
    assert_eq!((kept.active, kept.latency_ns), (1, latency));
    let mut body = Vec::new();
    while !running.read_body(&mut body, 1024).expect("body") {}
    drop(running);
    assert_eq!(health(&p, 1).active, 0);
}

#[test]
fn test_a_server_that_fails_fast_gets_its_share_at_most() {
    let works = Server(Duration::from_millis(10), 200);
    for policy in [Balance::LeastConnections, Balance::PowerOfTwo] {
        let servers = Servers::new(&[Server(Duration::ZERO, 500), works, works, works]);
        // A connection for each request, so dials count requests.
        let limits = PoolLimits::default().max_idle(0);
        let p = proxy(pool(4).balance(policy.clone()).limits(limits), &servers);
        std::thread::scope(|s| {
            for _ in 0..16 {
                let _ = s.spawn(|| {
                    for _ in 0..50 {
                        let _ = get(&p, Duration::ZERO);
                    }
                });
            }
        });
        let failed = servers.requests(0);
        assert!(failed * 100 < 800 * 38, "{policy:?}: {failed} of 800");
        assert!(health(&p, 0).failing);
        assert!(!health(&p, 1).failing);
    }
}

#[test]
fn test_an_exchange_that_ends_during_its_upload_gives_its_places_back() {
    let servers = Servers::new(&[Server(Duration::ZERO, 200)]);
    let pool = Pool::new(Vec::<&str>::new())
        .endpoint(endpoint(0).max_connections(2))
        .limits(PoolLimits::default().adaptive_concurrency(true));
    let p = ProxyBuilder::new()
        .pool("app", pool)
        .limits(
            Limits::default()
                .request_buffer(1024)
                .max_request_body(4096),
        )
        .connector(servers.clone())
        .build()
        .expect("build");
    // More of them than the endpoint has places.
    for _ in 0..6 {
        let parts = RequestParts {
            method: "POST".into(),
            target: "/".into(),
            host: b"a.test".as_slice().into(),
            body: BodyFacts::Chunked,
            ..RequestParts::default()
        };
        let mut f = p.forward(0, parts).expect("route");
        f.push_body(&[b'x'; 2048], false)
            .expect("the upload starts");
        assert_eq!(health(&p, 0).active, 1);
        let failure = f.push_body(&[b'x'; 4096], false).expect_err("too large");
        assert_eq!(failure.class, ErrorClass::Limit(LimitKind::RequestBody));
        drop(f);
        assert_eq!(health(&p, 0).active, 0);
    }
    assert_eq!(get(&p, Duration::ZERO), 200);
}

#[test]
fn test_connections_made_another_way_are_not_reused() {
    let servers = Servers::new(&[Server(Duration::ZERO, 200)]);
    let p = proxy(pool(1), &servers);
    let _ = get(&p, Duration::ZERO);
    let _ = get(&p, Duration::ZERO);
    assert_eq!(servers.requests(0), 1);
    let change = |pool: Pool| {
        p.handle()
            .reload(
                ProxyBuilder::new()
                    .pool("app", pool)
                    .connector(servers.clone()),
            )
            .expect("reload");
        let _ = get(&p, Duration::ZERO);
        servers.requests(0)
    };
    // The same settings: the connection is kept.
    assert_eq!(change(pool(1)), 1);
    // A pool that starts to send the PROXY protocol dials anew.
    assert_eq!(change(pool(1).proxy_protocol(ProxyProtocol::V1)), 2);
    let preludes = servers.preludes.lock().expect("lock").clone();
    assert!(preludes[0].is_empty());
    assert!(preludes[1].starts_with(b"PROXY"), "{preludes:?}");
}

#[test]
fn test_a_live_change_of_the_connection_cap_applies_to_an_endpoint_that_stays() {
    let servers = Servers::new(&[Server(Duration::ZERO, 200)]);
    let limits = PoolLimits::default().max_pending(0);
    let p = proxy(pool(1).limits(limits), &servers);
    p.handle()
        .set_endpoints("app", &[endpoint(0).max_connections(1)])
        .expect("change");
    let mut first = request(&p, "GET");
    first.push_body(b"", true).expect("request");
    let _ = first.response().expect("response");
    let mut second = request(&p, "GET");
    second.push_body(b"", true).expect("request");
    let failure = second.response().expect_err("no place");
    assert_eq!(failure.class, ErrorClass::Breaker);
}
