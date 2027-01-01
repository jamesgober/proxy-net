//! A deployment end to end over real sockets (D-084). proxy-net sits behind a
//! trusted front end and balances over serve-net origins set up the way an
//! application behind a proxy is: `http_behind_proxy`, trusting only the
//! proxy, refusing a request that names no client. Clients keep sending
//! while nodes fail their checks, are replaced, drain and stop; no request
//! may fail, and every origin must see the visitor the front end named.
//!
//! `PROXY_NET_E2E_SECONDS` adds that many seconds of steady traffic after the
//! changes (default 0). The `deployment` CI job runs it in release with more.

#![cfg(feature = "serve")]

#[path = "support/account.rs"]
mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use proxy_net::core::EndpointState;
use proxy_net::serve_net::{self, Ingress, ProxySource, TrustedProxies};
use proxy_net::{
    Endpoint, EndpointAddr, HealthCheck, Inbound, Observer, Pool, ProxyBuilder, Retry, Running,
};

/// Clients sending at once, each as its own visitor.
const CLIENTS: u8 = 8;

/// One origin node.
struct Node {
    addr: SocketAddr,
    sick: Arc<AtomicBool>,
    served: Arc<AtomicU64>,
    server: Option<serve_net::Running>,
}

impl Node {
    /// An origin behind a proxy on loopback, answering with its name and the
    /// client serve-net resolved; `/health` answers 503 while `sick` is set.
    /// Every check it answers goes into `watch`'s log.
    fn start(name: &'static str, watch: &Arc<Watch>) -> Node {
        let watch = Arc::clone(watch);
        let sick = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicU64::new(0));
        let (is_sick, count) = (Arc::clone(&sick), Arc::clone(&served));
        let server = serve_net::http_behind_proxy("127.0.0.1:0", "127.0.0.1", move |req, reply| {
            let client = req
                .client()
                .addr()
                .map_or_else(|| "none".to_string(), |a| a.to_string());
            if req.path() == "/health" {
                let code = if is_sick.load(Ordering::Relaxed) {
                    503
                } else {
                    200
                };
                reply.text(code, &format!("client={client}"));
                watch.note(&format!("{name} answered a check {code}"));
                return;
            }
            count.fetch_add(1, Ordering::Relaxed);
            reply.text(200, &format!("node={name} client={client}"));
        })
        .expect("origin");
        let addr = server.local_addr().expect("addr");
        Node {
            addr,
            sick,
            served,
            server: Some(server),
        }
    }

    fn served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::parse(&self.addr.to_string()).expect("endpoint")
    }

    /// Stops the node, giving requests in flight `within` to finish.
    fn stop(&mut self, within: Duration) -> serve_net::DrainReport {
        self.server.take().expect("running").drain(within)
    }
}

/// The check a deployment uses: fast, and naming the proxy as the client so
/// an origin that refuses a request naming none still answers it. Two
/// failures in a row take a node out, so one slow check on a loaded machine
/// does not.
fn check() -> HealthCheck {
    HealthCheck::http("/health")
        .header("x-forwarded-for", "127.0.0.1")
        .interval(Duration::from_millis(300))
        .timeout(Duration::from_millis(250))
        .jitter(0)
        .rise(1)
        .fall(2)
}

/// What the proxy reports through its observer: each endpoint's picks, and
/// every health change with the time it happened.
struct Watch {
    start: Instant,
    picks: Mutex<HashMap<EndpointAddr, u64>>,
    changes: AtomicU64,
    log: Mutex<Vec<String>>,
}

impl Watch {
    fn new() -> Arc<Watch> {
        Arc::new(Watch {
            start: Instant::now(),
            picks: Mutex::default(),
            changes: AtomicU64::new(0),
            log: Mutex::default(),
        })
    }

    fn picks(&self, addr: SocketAddr) -> u64 {
        let picks = self.picks.lock().expect("lock");
        picks.get(&EndpointAddr::Ip(addr)).copied().unwrap_or(0)
    }

    fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    fn note(&self, what: &str) {
        let at = self.start.elapsed().as_millis();
        self.log
            .lock()
            .expect("lock")
            .push(format!("{at} ms: {what}"));
    }

    /// The health changes and checks so far, for a failure message.
    fn log(&self) -> String {
        self.log.lock().expect("lock").join(
            "
",
        )
    }
}

struct Seen(Arc<Watch>);

impl Observer for Seen {
    fn endpoint_picked(&self, _pool: &str, endpoint: &EndpointAddr, _attempt: u8) {
        let mut picks = self.0.picks.lock().expect("lock");
        *picks.entry(endpoint.clone()).or_insert(0) += 1;
    }

    fn health_checked(&self, _pool: &str, endpoint: &EndpointAddr, passed: bool, took: Duration) {
        self.0
            .note(&format!("check of {endpoint:?}: {passed} in {took:?}"));
    }

    fn health_changed(
        &self,
        _pool: &str,
        endpoint: &EndpointAddr,
        from: EndpointState,
        to: EndpointState,
    ) {
        self.0.note(&format!("{endpoint:?} {from:?} -> {to:?}"));
        self.0.changes.fetch_add(1, Ordering::SeqCst);
    }
}

/// The front door: the client is the one the trusted front end (loopback
/// here) names in `X-Forwarded-For`.
fn front_door(pool: Pool, watch: &Arc<Watch>) -> Running {
    let inbound = Inbound::new().ingress(Ingress::Proxy(ProxySource::forwarded_for(
        TrustedProxies::loopback(),
    )));
    ProxyBuilder::new()
        .pool("app", pool)
        .observer(Seen(Arc::clone(watch)))
        .build()
        .expect("build")
        .serve_with("127.0.0.1:0", inbound)
        .expect("serve")
}

fn state(running: &Running, addr: SocketAddr) -> Option<EndpointState> {
    running.handle().health().pools[0]
        .endpoints
        .iter()
        .find(|e| e.addr == EndpointAddr::Ip(addr))
        .map(|e| e.state)
}

/// Asserts that the proxy picks `node` for no request over 500 ms in which
/// every node in `steady` was healthy throughout. A window with any health
/// change does not count: when a check fails on a loaded machine, the pool
/// can fall below its panic threshold (half the pool by default) and balance
/// over every endpoint, the failed ones included, by design.
fn takes_nothing(watch: &Watch, running: &Running, node: &Node, steady: &[&Node], what: &str) {
    for _ in 0..40 {
        // A pick decided just before the change can reach the observer just
        // after it; let those land first.
        thread::sleep(Duration::from_millis(100));
        let (picks, changes) = (watch.picks(node.addr), watch.changes());
        let healthy = steady
            .iter()
            .all(|n| state(running, n.addr) == Some(EndpointState::Healthy));
        thread::sleep(Duration::from_millis(500));
        if healthy && watch.changes() == changes {
            assert_eq!(
                watch.picks(node.addr),
                picks,
                "{what}
{}",
                watch.log()
            );
            return;
        }
    }
    panic!(
        "no 500 ms without a health change: {what}
{}",
        watch.log()
    );
}

/// Waits up to 20 s for `done`.
fn until(watch: &Watch, what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(
            Instant::now() < end,
            "timed out waiting for {what}
{}",
            watch.log()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// A keep-alive client that reads each response by its length.
struct Client {
    proxy: SocketAddr,
    visitor: String,
    conn: Option<TcpStream>,
}

impl Client {
    fn get(&mut self, path: &str) -> Result<(u16, String), String> {
        // A kept connection the proxy closed before answering is opened
        // again once, as a browser does; a fresh one is never retried.
        for _ in 0..2 {
            let reused = self.conn.is_some();
            match self.exchange(path) {
                Ok(r) => return Ok(r),
                Err((true, _)) if reused => self.conn = None,
                Err((_, e)) => {
                    self.conn = None;
                    return Err(e);
                }
            }
        }
        Err("closed twice".to_string())
    }

    /// The error's flag says no byte of a response arrived.
    fn exchange(&mut self, path: &str) -> Result<(u16, String), (bool, String)> {
        if self.conn.is_none() {
            let s = TcpStream::connect(self.proxy).map_err(|e| (false, e.to_string()))?;
            s.set_read_timeout(Some(Duration::from_secs(10)))
                .map_err(|e| (false, e.to_string()))?;
            self.conn = Some(s);
        }
        let s = self.conn.as_mut().expect("conn");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: example.com\r\nX-Forwarded-For: {}\r\n\r\n",
            self.visitor
        );
        s.write_all(req.as_bytes())
            .map_err(|e| (true, e.to_string()))?;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match s.read(&mut b) {
                Ok(1) => head.push(b[0]),
                Ok(_) => return Err((head.is_empty(), "closed".to_string())),
                Err(e) => return Err((head.is_empty(), e.to_string())),
            }
        }
        let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
        let status: u16 = text
            .get(9..12)
            .and_then(|c| c.parse().ok())
            .ok_or((false, format!("bad status line: {text}")))?;
        let len: usize = text
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .and_then(|v| v.trim().parse().ok())
            .ok_or((false, format!("no length: {text}")))?;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body)
            .map_err(|e| (false, e.to_string()))?;
        if text.contains("connection: close") {
            self.conn = None;
        }
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }
}

/// Clients sending until `stop`, each checking every answer. Returns the
/// requests sent, and any failure.
fn load(proxy: SocketAddr, stop: &Arc<AtomicBool>) -> Vec<thread::JoinHandle<(u64, Vec<String>)>> {
    (0..CLIENTS)
        .map(|i| {
            let stop = Arc::clone(stop);
            thread::spawn(move || {
                let visitor = format!("203.0.113.{}", i + 1);
                let mut client = Client {
                    proxy,
                    visitor: visitor.clone(),
                    conn: None,
                };
                let (mut sent, mut failed) = (0u64, Vec::new());
                while !stop.load(Ordering::Relaxed) {
                    sent += 1;
                    // A pause after each request leaves the machine room for
                    // the proxy's own threads. This test is about behaviour
                    // under live changes, not throughput: a debug build that
                    // saturates a 4-vCPU Windows runner starved the health
                    // checker for seconds (checks of 3.2 s and 5.2 s against a
                    // 250 ms timeout), as any overloaded host would.
                    thread::sleep(Duration::from_millis(1));
                    match client.get("/page") {
                        Ok((200, body)) if body.ends_with(&format!(" client={visitor}")) => {}
                        Ok((status, body)) => failed.push(format!("{status} {body}")),
                        Err(e) => failed.push(e),
                    }
                }
                (sent, failed)
            })
        })
        .collect()
}

#[test]
fn test_a_strict_origin_refuses_a_check_that_names_no_client() {
    // Without `HealthCheck::header`, the check names no client and an origin
    // behind a trusted-proxy ingress answers it 400: the endpoint never
    // becomes healthy and the pool has nothing to send to.
    let watch = Watch::new();
    let node = Node::start("a", &watch);
    let bare = HealthCheck::http("/health")
        .interval(Duration::from_millis(100))
        .timeout(Duration::from_millis(80))
        .rise(1)
        .fall(1);
    let running = front_door(Pool::new([node.addr.to_string()]).health(bare), &watch);
    thread::sleep(Duration::from_millis(600));
    assert_ne!(state(&running, node.addr), Some(EndpointState::Healthy));
    // With the header, the same origin passes.
    let running = front_door(Pool::new([node.addr.to_string()]).health(check()), &watch);
    until(&watch, "a healthy node", || {
        state(&running, node.addr) == Some(EndpointState::Healthy)
    });
    // The observer saw the checks that failed and the one that passed.
    let log = watch.log();
    assert!(
        log.contains(": false in") && log.contains(": true in"),
        "{log}"
    );
}

#[test]
fn test_a_deployment_keeps_serving_while_its_nodes_change() {
    let extra = std::env::var("PROXY_NET_E2E_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let watch = Watch::new();
    let mut a = Node::start("a", &watch);
    let mut b = Node::start("b", &watch);
    let mut c = Node::start("c", &watch);
    // The default retry budget lets max(3, 20% of the requests in flight)
    // retry at once; when a node stops, every client with a request on it
    // retries together, so the budget is sized to the clients.
    let pool = Pool::new([&a, &b, &c].map(|n| n.addr.to_string()))
        .health(check())
        .retry(Retry::default().budget(20, u16::from(CLIENTS)));
    let running = front_door(pool, &watch);
    let proxy = running.local_addr().expect("addr");
    for n in [&a, &b, &c] {
        until(&watch, "every node healthy", || {
            state(&running, n.addr) == Some(EndpointState::Healthy)
        });
    }
    let stop = Arc::new(AtomicBool::new(false));
    let clients = load(proxy, &stop);
    let h = running.handle();

    // Traffic spreads over every node.
    until(&watch, "traffic on every node", || {
        [&a, &b, &c].iter().all(|n| n.served() > 20)
    });

    // A node that fails its checks takes nothing until it passes again.
    b.sick.store(true, Ordering::Relaxed);
    until(&watch, "b unhealthy", || {
        state(&running, b.addr) == Some(EndpointState::Unhealthy)
    });
    takes_nothing(
        &watch,
        &running,
        &b,
        &[&a, &c],
        "an unhealthy node took traffic",
    );
    let before = b.served();
    b.sick.store(false, Ordering::Relaxed);
    until(&watch, "b back", || b.served() > before);

    // A rolling replacement: the new node joins, the old one leaves the pool
    // and then drains, with nothing in flight lost.
    let a2 = Node::start("a2", &watch);
    h.set_endpoints("app", &[a2.endpoint(), b.endpoint(), c.endpoint()])
        .expect("set");
    until(&watch, "traffic on a2", || a2.served() > 20);
    let report = a.stop(Duration::from_secs(5));
    assert_eq!(report.killed, 0, "{report:?}");

    // A drained node takes nothing new, then leaves and stops.
    assert!(h.drain_endpoint("app", &EndpointAddr::Ip(c.addr)));
    takes_nothing(
        &watch,
        &running,
        &c,
        &[&a2, &b],
        "a drained node took traffic",
    );
    h.set_endpoints("app", &[a2.endpoint(), b.endpoint()])
        .expect("set");
    let report = c.stop(Duration::from_secs(5));
    assert_eq!(report.killed, 0, "{report:?}");

    // A node that stops without leaving the pool: its requests go to the
    // others, and its checks take it out.
    let c2 = Node::start("c2", &watch);
    h.set_endpoints("app", &[a2.endpoint(), b.endpoint(), c2.endpoint()])
        .expect("set");
    until(&watch, "traffic on c2", || c2.served() > 20);
    let _ = b.stop(Duration::ZERO);
    until(&watch, "b out of the pool", || {
        matches!(
            state(&running, b.addr),
            Some(EndpointState::Unhealthy | EndpointState::Ejected { .. })
        )
    });
    // Requests that picked b before its check failed retry elsewhere once
    // their connect is refused (at once on Linux; Windows takes about 2 s to
    // refuse a closed loopback port), so traffic carries on over a2 and c2.
    let (a2_before, c2_before) = (a2.served(), c2.served());
    until(&watch, "traffic after b stopped", || {
        a2.served() > a2_before + 20 && c2.served() > c2_before + 20
    });
    thread::sleep(Duration::from_secs(extra));

    stop.store(true, Ordering::Relaxed);
    let mut total = 0;
    let mut failures = Vec::new();
    for t in clients {
        let (sent, failed) = t.join().expect("client");
        total += sent;
        failures.extend(failed);
    }
    assert!(
        failures.is_empty(),
        "{} of {total} failed: {:?}",
        failures.len(),
        &failures[..failures.len().min(10)]
    );
    assert!(total > 200, "{total}");
    let stats = h.stats();
    assert_eq!(stats.active, 0, "{stats:?}");
    let (requests, _) = support::settled(&h, "deployment");
    eprintln!("deployment: the account: {requests:?}");
    assert_eq!(requests.answered, requests.started);
    assert_eq!(stats.desyncs, 0, "{stats:?}");
    assert_eq!(stats.refused, 0, "{stats:?}");
    eprintln!("deployment: {total} requests, {} retries", stats.retries);
}
