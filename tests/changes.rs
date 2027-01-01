//! Live changes made at the same moment: none of them is lost.

#![cfg(feature = "client")]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use proxy_net::client::{Discovery, DiscoveryError};
use proxy_net::core::EndpointState;
use proxy_net::{
    Endpoint, EndpointAddr, EndpointHealth, Observer, Pool, Proxy, ProxyBuilder, ProxyHandle,
};

fn endpoint(text: &str) -> Endpoint {
    Endpoint::parse(text).expect("endpoint")
}

fn endpoints(handle: &ProxyHandle, pool: usize) -> Vec<EndpointHealth> {
    handle.health().pools[pool].endpoints.clone()
}

fn two_pools() -> Proxy {
    ProxyBuilder::new()
        .pool("a", Pool::new(["192.0.2.1:80"]))
        .pool("b", Pool::new(["192.0.2.2:80"]))
        .route(proxy_net::Route::any().to("a"))
        .build()
        .expect("build")
}

#[test]
fn test_changes_of_two_pools_at_once_both_hold() {
    let p = two_pools();
    std::thread::scope(|s| {
        for (i, name) in ["a", "b"].into_iter().enumerate() {
            let handle = p.handle();
            let _ = s.spawn(move || {
                for n in 1..400u16 {
                    let e = endpoint(&format!("192.0.2.{}:{n}", i + 1));
                    handle
                        .set_endpoints(name, std::slice::from_ref(&e))
                        .expect("change");
                    // Only this thread changes this pool.
                    assert_eq!(endpoints(&handle, i)[0].addr, *e.addr());
                }
            });
        }
    });
}

#[test]
fn test_a_drain_during_another_change_holds() {
    let p = two_pools();
    let handle = p.handle();
    let (x, y) = (endpoint("192.0.2.1:80"), endpoint("192.0.2.3:80"));
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let other = p.handle();
        let stop = &stop;
        let _ = s.spawn(move || {
            let mut n = 1u16;
            while !stop.load(Ordering::Acquire) {
                let e = endpoint(&format!("192.0.2.2:{n}"));
                other.set_endpoints("b", &[e]).expect("change");
                n = n % 1000 + 1;
            }
        });
        let mut lost = 0;
        for _ in 0..200 {
            handle
                .set_endpoints("a", &[x.clone(), y.clone()])
                .expect("both");
            assert!(handle.drain_endpoint("a", x.addr()));
            for _ in 0..20 {
                let found = endpoints(&handle, 0);
                let drained = found
                    .iter()
                    .any(|e| e.addr == *x.addr() && e.state == EndpointState::Draining);
                if !drained {
                    lost += 1;
                    break;
                }
                std::thread::yield_now();
            }
            // Removing it ends the drain.
            handle
                .set_endpoints("a", std::slice::from_ref(&y))
                .expect("one");
        }
        stop.store(true, Ordering::Release);
        assert_eq!(lost, 0, "of 200");
    });
}

/// Answers at once the first time, and then only when it is let through.
struct Slow {
    calls: Arc<AtomicU32>,
    go: Arc<AtomicBool>,
}

impl Discovery for Slow {
    fn endpoints(&self) -> Result<Vec<Endpoint>, DiscoveryError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(vec![endpoint("192.0.2.1:80")]);
        }
        let until = Instant::now() + Duration::from_secs(20);
        while !self.go.load(Ordering::Acquire) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(vec![endpoint("192.0.2.66:80")])
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_millis(50))
    }
}

#[test]
fn test_a_discovery_answer_from_before_a_reload_does_not_replace_it() {
    let (calls, go) = (
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let source = Slow {
        calls: Arc::clone(&calls),
        go: Arc::clone(&go),
    };
    let p = ProxyBuilder::new()
        .pool("a", Pool::new(Vec::<&str>::new()).discovery(source))
        .build()
        .expect("build");
    let handle = p.handle();
    let until = Instant::now() + Duration::from_secs(20);
    while calls.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < until, "no refresh began");
        std::thread::sleep(Duration::from_millis(5));
    }
    // The refresh is asking; the operator moves the pool to a fixed list.
    handle
        .reload(ProxyBuilder::new().pool("a", Pool::new(["192.0.2.9:80"])))
        .expect("reload");
    go.store(true, Ordering::Release);
    std::thread::sleep(Duration::from_millis(500));
    let found = endpoints(&handle, 0);
    assert_eq!(found[0].addr, *endpoint("192.0.2.9:80").addr());
}

/// Takes an endpoint out of the configuration when it starts to drain.
#[derive(Clone, Default)]
struct Remover(Arc<OnceLock<ProxyHandle>>);

impl Observer for Remover {
    fn health_changed(&self, pool: &str, _: &EndpointAddr, _: EndpointState, to: EndpointState) {
        if let (EndpointState::Draining, Some(handle)) = (to, self.0.get()) {
            handle
                .set_endpoints(pool, &[endpoint("192.0.2.3:80")])
                .expect("change");
        }
    }
}

#[test]
fn test_an_observer_may_change_the_proxy_from_an_event() {
    let remover = Remover::default();
    let p = ProxyBuilder::new()
        .pool("a", Pool::new(["192.0.2.1:80", "192.0.2.3:80"]))
        .observer(remover.clone())
        .build()
        .expect("build");
    let handle = p.handle();
    assert!(remover.0.set(p.handle()).is_ok());
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::spawn(move || {
        let drained = handle.drain_endpoint("a", endpoint("192.0.2.1:80").addr());
        let _ = tx.send((drained, endpoints(&handle, 0).len()));
    });
    let got = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("no deadlock");
    assert_eq!(got, (true, 1));
}
