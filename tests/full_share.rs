//! How long a healthy server needs, after a restart, to get as many requests
//! as the others: reads and uploads apart, with and without a slow start, and
//! with the rule for unproven servers off. Prints what it measured
//! (`--nocapture`); `docs/OPERATIONS.md` has the numbers from CI.

#![cfg(feature = "serve")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use proxy_net::{Drained, EndpointAddr, Outlier, Pool, ProxyBuilder, serve_net};

const SERVERS: usize = 4;
const CLIENTS: u64 = 8;
/// The share is taken over this many requests of a kind. The full one is a
/// quarter of them; nine tenths of that count as full.
const WINDOW: usize = 800;
const FULL: usize = WINDOW / SERVERS * 9 / 10;

/// What arrived where: when, at which server, and whether it was an upload.
type Log = Arc<Mutex<Vec<(Instant, usize, bool)>>>;

fn origin(me: usize, log: &Log) -> serve_net::Running {
    let log = Arc::clone(log);
    serve_net::http_behind_proxy("127.0.0.1:0", "127.0.0.1", move |req, reply| {
        let upload = req.method() == serve_net::Method::Post;
        log.lock().expect("lock").push((Instant::now(), me, upload));
        reply.text(200, "ok");
    })
    .expect("origin")
}

/// Sends until `stop`: a read or an upload by chance, three uploads in ten.
fn client(proxy: SocketAddr, seed: u64, stop: &AtomicBool) {
    let connect = || {
        let s = TcpStream::connect(proxy).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        s
    };
    let mut s = connect();
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut buf = [0u8; 4096];
    while !stop.load(Ordering::Relaxed) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let request = if x % 10 < 3 {
            "POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: 1\r\n\r\nx"
        } else {
            "GET / HTTP/1.1\r\nHost: a.test\r\n\r\n"
        };
        s.write_all(request.as_bytes()).expect("send");
        let mut got = Vec::new();
        while !got.ends_with(b"\r\n\r\nok") {
            let n = s.read(&mut buf).expect("answer");
            assert_ne!(n, 0, "closed");
            got.extend_from_slice(&buf[..n]);
        }
        let head = String::from_utf8_lossy(&got).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200 "), "{head}");
        // The proxy ends a connection after its number of requests.
        if head.contains("connection: close") {
            s = connect();
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// When server 0 first got its full share of one kind: the time since `back`
/// and the requests of that kind that had arrived. `None` while it has not.
fn full(log: &Log, back: Instant, upload: bool) -> Option<(Duration, usize)> {
    let log = log.lock().expect("lock");
    let kind: Vec<_> = log
        .iter()
        .filter(|e| e.0 >= back && e.2 == upload)
        .collect();
    let at = kind
        .windows(WINDOW)
        .position(|w| w[0].1 == 0 && w.iter().filter(|e| e.1 == 0).count() >= FULL)?;
    Some((kind[at].0 - back, at))
}

/// Restarts server 0 `rounds` times under load. The median time for reads
/// and for uploads.
fn measure(name: &str, pool: impl Fn(Pool) -> Pool, rounds: usize) -> [Duration; 2] {
    let log = Log::default();
    let servers: Vec<_> = (0..SERVERS).map(|i| origin(i, &log)).collect();
    let addrs = servers.iter().map(|s| s.local_addr().expect("addr"));
    let addrs: Vec<String> = addrs.map(|a| a.to_string()).collect();
    let back = EndpointAddr::Ip(addrs[0].parse().expect("addr"));
    let running = ProxyBuilder::new()
        .pool("app", pool(Pool::new(addrs)))
        .build()
        .expect("build")
        .serve("127.0.0.1:0")
        .expect("serve");
    let proxy = running.local_addr().expect("addr");
    let h = running.handle();
    let stop = AtomicBool::new(false);
    let mut all = [Vec::new(), Vec::new()];
    thread::scope(|scope| {
        // A failure below must still end the clients.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&stop);
        for i in 0..CLIENTS {
            let stop = &stop;
            let _ = scope.spawn(move || client(proxy, i + 1, stop));
        }
        for _ in 0..rounds {
            assert!(h.drain_endpoint("app", &back));
            let left = h.wait_drained("app", &back, Duration::from_secs(10));
            assert!(matches!(left, Drained::Empty { .. }));
            log.lock().expect("lock").clear();
            let at = Instant::now();
            assert!(h.restore_endpoint("app", &back));
            let end = at + Duration::from_secs(30);
            let both = loop {
                thread::sleep(Duration::from_millis(50));
                if let (Some(r), Some(u)) = (full(&log, at, false), full(&log, at, true)) {
                    break [r, u];
                }
                assert!(Instant::now() < end, "{name}: no full share in 30 s");
            };
            for (all, one) in all.iter_mut().zip(both) {
                all.push(one);
            }
        }
    });
    let mut medians = [Duration::ZERO; 2];
    for ((kind, what), median) in all.iter_mut().zip(["reads", "uploads"]).zip(&mut medians) {
        kind.sort_unstable();
        let (time, after) = kind[kind.len() / 2];
        let (least, most) = (kind[0].0, kind[kind.len() - 1].0);
        eprintln!(
            "full share, {name}: {what} after {time:.1?} ({least:.1?} to {most:.1?}) and {after} {what}"
        );
        *median = time;
    }
    medians
}

#[test]
fn test_a_restarted_server_gets_its_full_share() {
    let off = Outlier::default().max_unproven(0);
    let _ = measure("rule off", |p| p.outlier(off.clone()), 15);
    let _ = measure("rule on", |p| p, 15);
    let ramp = Duration::from_secs(4);
    let [reads, _] = measure("rule on, slow start 4 s", |p| p.slow_start(ramp), 3);
    assert!(reads > ramp / 4, "the ramp had no effect: {reads:?}");
}
