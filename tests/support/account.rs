//! The check of the proxy's account, for tests that end requests.

use std::time::{Duration, Instant};

use proxy_net::{Attempts, ProxyHandle, Requests};

/// Waits until nothing runs, then asserts that every request and every
/// attempt has its ending. Returns them, the attempts of the first pool.
#[allow(dead_code)]
pub fn settled(h: &ProxyHandle, what: &str) -> (Requests, Vec<Attempts>) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let requests = h.stats().requests;
        let pools = h.health().pools;
        let attempts = |p: &proxy_net::PoolHealth| -> Vec<Attempts> {
            p.endpoints.iter().map(|e| e.attempts).collect()
        };
        let all: Vec<Attempts> = pools.iter().flat_map(attempts).collect();
        assert_eq!(requests.unaccounted, 0, "{what}: {requests:?}");
        assert!(all.iter().all(|a| a.unaccounted == 0), "{what}: {all:?}");
        if requests.running() == 0 && all.iter().all(|a| a.running() == 0) {
            let over = requests.answered + requests.refused + requests.failed + requests.left;
            assert_eq!(requests.started, over, "{what}: {requests:?}");
            return (requests, attempts(&pools[0]));
        }
        assert!(Instant::now() < until, "{what}: {requests:?} {all:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}
