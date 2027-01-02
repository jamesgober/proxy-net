//! Model checks of the lock-free core (every interleaving loom can find).
//! Run with `RUSTFLAGS="--cfg proxy_net_loom" cargo test --release --test loom`.

#![cfg(proxy_net_loom)]

use loom::sync::atomic::{AtomicU32, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;
use proxy_net::core::{Balancer, EndpointId, HealthTable, Outcome, RetryBudget, Tick};
use proxy_net::{Balance, Outlier, Pool, PoolConfig, ProxyBuilder, Retry};

fn pool(o: Outlier) -> PoolConfig {
    config(Pool::new(["10.0.0.1:80", "10.0.0.2:80"]).outlier(o))
}

fn config(p: Pool) -> PoolConfig {
    ProxyBuilder::new()
        .pool("p", p)
        .config()
        .expect("config")
        .pool("p")
        .expect("pool")
        .clone()
}

/// Two threads fail the same endpoint at once: it is ejected exactly once,
/// and the ejection count is exact.
#[test]
fn loom_concurrent_failures_eject_once() {
    loom::model(|| {
        let p = pool(Outlier::default().consecutive_failures(2).max_ejected(100));
        let h = Arc::new(HealthTable::new(&p));
        let a = {
            let h = Arc::clone(&h);
            thread::spawn(move || h.record(EndpointId(0), Outcome::Failure, Tick(0)).is_some())
        };
        let b = {
            let h = Arc::clone(&h);
            thread::spawn(move || h.record(EndpointId(0), Outcome::Failure, Tick(0)).is_some())
        };
        let ejected = usize::from(a.join().expect("a")) + usize::from(b.join().expect("b"));
        assert_eq!(ejected, 1);
        assert_eq!(h.ejected_count(), 1);
    });
}

/// Two endpoints failing at once in a pool that may eject one of two: never
/// both.
#[test]
fn loom_ejection_cap_holds_under_races() {
    loom::model(|| {
        let p = pool(Outlier::default().consecutive_failures(1).max_ejected(50));
        let h = Arc::new(HealthTable::new(&p));
        let handles: Vec<_> = (0..2)
            .map(|i| {
                let h = Arc::clone(&h);
                thread::spawn(move || {
                    let _ = h.record(EndpointId(i), Outcome::Failure, Tick(0));
                })
            })
            .collect();
        for t in handles {
            t.join().expect("join");
        }
        assert_eq!(h.ejected_count(), 1);
    });
}

/// Two threads take retries from a budget of one: exactly one wins.
#[test]
fn loom_retry_budget_is_never_exceeded() {
    loom::model(|| {
        let b = Arc::new(RetryBudget::new(&Retry::default().budget(0, 1)));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let b = Arc::clone(&b);
                thread::spawn(move || b.try_retry())
            })
            .collect();
        let granted = handles
            .into_iter()
            .map(|t| usize::from(t.join().expect("join")))
            .sum::<usize>();
        assert_eq!(granted, 1);
        assert_eq!(b.retries(), 1);
    });
}

/// A drain and a request at once: when the endpoint is seen empty, the
/// request was not let in; when it was let in, it is seen.
#[test]
fn loom_an_empty_endpoint_stays_empty() {
    loom::model(|| {
        let b = Arc::new(Balancer::new(&pool(Outlier::default())));
        let id = EndpointId(0);
        let request = {
            let b = Arc::clone(&b);
            thread::spawn(move || b.try_start(id))
        };
        b.drain(id);
        let seen = b.drained(id);
        let entered = request.join().expect("join");
        if seen == Some((0, 0)) {
            assert!(!entered, "a request started after the endpoint was empty");
        }
        assert_eq!(b.drained(id), Some((u32::from(entered), 0)));
    });
}

/// An endpoint comes back while another one is ejected, as the runtime does
/// it: each changes the health and then works out the eligible endpoints,
/// one at a time. Whoever is last has seen both changes.
#[test]
fn loom_a_restore_and_an_ejection_are_both_seen() {
    loom::model(|| {
        let three = Pool::new(["10.0.0.1:80", "10.0.0.2:80", "10.0.0.3:80"]);
        let p = config(three.outlier(Outlier::default().consecutive_failures(1)));
        let b = Arc::new(Balancer::new(&p));
        let h = Arc::new(HealthTable::new(&p));
        let one = Arc::new(Mutex::new(()));
        let _ = h.drain(EndpointId(0));
        let _ = b.refresh(&h);
        let ejects = {
            let (b, h, one) = (Arc::clone(&b), Arc::clone(&h), Arc::clone(&one));
            thread::spawn(move || {
                let _ = h.record(EndpointId(1), Outcome::Failure, Tick(0));
                let _held = one.lock().expect("lock");
                let _ = b.refresh(&h);
            })
        };
        let _ = h.restore(EndpointId(0));
        {
            let _held = one.lock().expect("lock");
            let _ = b.refresh(&h);
        }
        ejects.join().expect("join");
        let eligible = [0, 1, 2].map(|i| b.is_eligible(EndpointId(i)));
        assert_eq!(eligible, [true, false, true]);
    });
}

/// Two requests and an endpoint that came back: one of them at most is there
/// at a time, and the place is free when both are over. Every interleaving
/// with up to three preemptions; without that bound it takes too long.
#[test]
fn loom_one_request_at_a_time_on_an_unproven_endpoint() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        // Both want the first one.
        let two = Pool::new(["10.0.0.1:80", "10.0.0.2:80"]);
        let p = config(two.balance(Balance::First));
        let b = Arc::new(Balancer::new(&p));
        let _ = b.refresh(&HealthTable::new(&p));
        b.distrust(EndpointId(0));
        let there = Arc::new(AtomicU32::new(0));
        let other = {
            let (b, there) = (Arc::clone(&b), Arc::clone(&there));
            thread::spawn(move || one_request(&b, &there))
        };
        one_request(&b, &there);
        other.join().expect("join");
        for _ in 0..2 {
            let c = b.choose(None, &[], true, || Tick(1)).expect("choice");
            assert!(c.trial.is_some(), "the place is given back");
        }
    });
}

fn one_request(b: &Balancer, there: &AtomicU32) {
    let c = b.choose(None, &[], true, || Tick(1)).expect("choice");
    if c.trial.is_some() {
        assert_eq!(there.fetch_add(1, Ordering::SeqCst), 0, "two at once");
        let _ = there.fetch_sub(1, Ordering::SeqCst);
    } else {
        assert_eq!(c.endpoint, EndpointId(1));
    }
    drop(c.trial);
    b.finished(c.endpoint, 0);
}
