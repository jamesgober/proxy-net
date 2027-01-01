//! Active checks on a host too busy to run them: a check that notices its
//! timeout long after the deadline does not count against the endpoint, and
//! an endpoint that is down is still found.

#![cfg(feature = "client")]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proxy_net::client::{Connector, UpstreamIo};
use proxy_net::core::{EndpointState, ErrorClass, TimeoutKind};
use proxy_net::{EndpointAddr, HealthCheck, Observer, Pool, ProxyBuilder};

const TIMEOUT: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Check {
    /// The endpoint answers at once.
    Answers,
    /// It answers, but the checker's thread does not run again until long
    /// after the deadline.
    Starved,
    /// It never answers, and the checker notices at the deadline.
    Silent,
}

/// Runs check `n` (from 0) as `script(n)` says.
struct Scripted {
    checks: AtomicU32,
    script: fn(u32) -> Check,
}

struct Io(Check);

impl Connector for Scripted {
    fn connect(
        &self,
        _endpoint: &EndpointAddr,
        _prelude: &[u8],
        _deadline: Instant,
    ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
        let n = self.checks.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Io((self.script)(n))))
    }
}

impl UpstreamIo for Io {
    fn send(&mut self, _bytes: &[u8], _deadline: Instant) -> Result<(), ErrorClass> {
        Ok(())
    }

    fn recv(
        &mut self,
        buf: &mut [u8],
        deadline: Instant,
        kind: TimeoutKind,
    ) -> Result<usize, ErrorClass> {
        let wait = match self.0 {
            Check::Answers => {
                let reply = b"HTTP/1.1 204 No Content\r\n\r\n";
                buf[..reply.len()].copy_from_slice(reply);
                return Ok(reply.len());
            }
            Check::Starved => Duration::from_millis(300),
            Check::Silent => Duration::ZERO,
        };
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()) + wait);
        Err(ErrorClass::Timeout(kind))
    }

    fn is_reusable(&mut self) -> bool {
        false
    }

    fn close(&mut self) {}
}

#[derive(Default)]
struct Log {
    checks: u32,
    discarded: Vec<Duration>,
    /// The checks done when the endpoint went unhealthy.
    down_after: Option<u32>,
}

#[derive(Clone, Default)]
struct Watch(Arc<Mutex<Log>>);

impl Observer for Watch {
    fn health_checked(&self, _: &str, _: &EndpointAddr, _: bool, _: Duration) {
        self.0.lock().expect("log").checks += 1;
    }

    fn health_check_discarded(&self, _: &str, _: &EndpointAddr, late: Duration) {
        self.0.lock().expect("log").discarded.push(late);
    }

    fn health_changed(&self, _: &str, _: &EndpointAddr, _: EndpointState, to: EndpointState) {
        if to == EndpointState::Unhealthy {
            let mut log = self.0.lock().expect("log");
            log.down_after = log.down_after.or(Some(log.checks));
        }
    }
}

/// Runs checks (`rise` 1, `fall` 2) until `done` says so.
fn run(script: fn(u32) -> Check, done: fn(&Log) -> bool) -> Watch {
    let watch = Watch::default();
    let _proxy = ProxyBuilder::new()
        .pool(
            "app",
            Pool::new(["192.0.2.1:80"]).health(
                HealthCheck::http("/")
                    .interval(Duration::from_millis(100))
                    .timeout(TIMEOUT)
                    .rise(1)
                    .fall(2),
            ),
        )
        .connector(Scripted {
            checks: AtomicU32::new(0),
            script,
        })
        .observer(watch.clone())
        .build()
        .expect("build");
    let until = Instant::now() + Duration::from_secs(20);
    while !done(&watch.0.lock().expect("log")) {
        assert!(Instant::now() < until, "the checks did not run");
        std::thread::sleep(Duration::from_millis(5));
    }
    watch
}

#[test]
fn test_a_starved_checker_does_not_take_an_endpoint_out() {
    // Two checks in a row (`fall`) come back long after their deadline.
    let script = |n| match n {
        1 | 2 => Check::Starved,
        _ => Check::Answers,
    };
    let watch = run(script, |log| log.checks >= 6);
    let log = watch.0.lock().expect("log");
    assert_eq!(log.down_after, None);
    assert_eq!(log.discarded.len(), 2, "{:?}", log.discarded);
    assert!(
        log.discarded
            .iter()
            .all(|d| *d >= Duration::from_millis(300))
    );
}

#[test]
fn test_checks_that_are_always_late_still_find_an_endpoint_down() {
    let script = |n| match n {
        0 => Check::Answers,
        _ => Check::Starved,
    };
    let watch = run(script, |log| log.down_after.is_some());
    let log = watch.0.lock().expect("log");
    // One answer, `fall` left out, `fall` counted.
    assert_eq!(log.down_after, Some(5));
    assert_eq!(log.discarded.len(), 2);
}

#[test]
fn test_an_endpoint_that_does_not_answer_goes_out() {
    let script = |n| match n {
        0 => Check::Answers,
        _ => Check::Silent,
    };
    let watch = run(script, |log| log.down_after.is_some());
    let log = watch.0.lock().expect("log");
    // `fall` checks, and one more for each this machine itself was late for.
    let late = log.discarded.len() as u32;
    assert_eq!(log.down_after, Some(3 + late));
}
