//! The active health checker: one thread per proxy, sleeping until the next
//! check is due.

use std::boxed::Box;
use std::string::ToString;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::vec::Vec;

use http_net::{ClientConn, ClientEvent, Request};

use super::discovery::{DiscoverySlot, allowed};
use super::runtime::{Runtime, Shared};
use crate::core::{EndpointId, ErrorClass, TimeoutKind, Transition};
use crate::endpoint::EndpointAddr;
use crate::pool::CheckKind;

/// Stops the checker thread.
#[derive(Debug, Default)]
pub(crate) struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl Stop {
    pub(crate) fn stop(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_all();
    }

    /// Sleeps until `until` or a stop; `true` when stopped.
    fn sleep_until(&self, until: Instant) -> bool {
        let mut stopped = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if *stopped {
                return true;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            stopped = self
                .wake
                .wait_timeout(stopped, until - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// How often expired ejections and idle connections are looked at when no
/// active check is due sooner.
const HOUSEKEEPING: Duration = Duration::from_millis(500);

/// Starts the checker thread.
pub(crate) fn spawn(shared: Arc<Shared>, stop: Arc<Stop>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("proxy-net-health".into())
        .spawn(move || run(&shared, &stop))
}

/// An endpoint's next active check.
struct Due {
    pool: usize,
    id: EndpointId,
    at: Instant,
    /// Late checks left out in a row (see [`judge`]).
    late: u8,
}

/// How one check ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    Passed,
    /// The endpoint refused, reset, or gave the wrong answer.
    Failed,
    /// The check's time ran out; how long after its deadline this thread
    /// noticed.
    TimedOut(Duration),
}

/// How long after its deadline a check may notice that its time ran out and
/// still count: half its timeout, from 50 ms to 1 s. Every wait of a check
/// ends at its deadline, so noticing much later means this thread did not
/// get to run.
fn grace(timeout: Duration) -> Duration {
    (timeout / 2).clamp(Duration::from_millis(50), Duration::from_secs(1))
}

/// What a check says about its endpoint; `None` when it says nothing.
///
/// A check that noticed its timeout long after the deadline measured this
/// host, not the endpoint: the answer may have been waiting all along. It is
/// left out, at most `fall` times in a row, so a connector or a name lookup
/// that always overruns cannot hide an endpoint that is down (D-090).
fn judge(probe: Probe, timeout: Duration, fall: u8, late: &mut u8) -> Option<bool> {
    match probe {
        Probe::Passed | Probe::Failed => {
            *late = 0;
            Some(probe == Probe::Passed)
        }
        Probe::TimedOut(over) if over <= grace(timeout) => {
            *late = 0;
            Some(false)
        }
        Probe::TimedOut(_) if *late < fall => {
            *late += 1;
            None
        }
        Probe::TimedOut(_) => Some(false),
    }
}

/// The next due time of every endpoint with an active check, spread over one
/// interval so the first checks do not all start together.
fn schedule(rt: &Runtime) -> Vec<Due> {
    let mut due = Vec::new();
    let start = Instant::now();
    for (p, pool) in rt.config.pools().iter().enumerate() {
        if let Some(check) = pool.health() {
            let n = pool.endpoints().len() as u32;
            for i in 0..pool.endpoints().len() {
                let spread = check.interval_value() * (i as u32) / n.max(1);
                due.push(Due {
                    pool: p,
                    id: EndpointId(i as u16),
                    at: start + spread,
                    late: 0,
                });
            }
        }
    }
    due
}

fn run(shared: &Shared, stop: &Stop) {
    let mut rt = shared.runtime();
    let mut due = schedule(&rt);
    // The next refresh of each pool with a refreshing discovery source.
    let mut refresh: Vec<(Box<str>, Instant)> = Vec::new();
    let mut seq: u64 = 0;
    let mut changes: Vec<Transition> = Vec::new();
    loop {
        let current = shared.runtime();
        if !Arc::ptr_eq(&current, &rt) {
            rt = current;
            due = schedule(&rt);
        }
        let now = Instant::now();
        // Ejections whose time has come, slow-start ramps, and idle
        // connections past their time.
        for (p, pool) in rt.pools.iter().enumerate() {
            changes.clear();
            pool.health.expire(rt.tick_at(now), &mut changes);
            for t in changes.drain(..) {
                rt.changed(p, t);
            }
            if let Some(cfg) = rt.config.pool_at(p) {
                if !cfg.slow_start().is_zero() {
                    let _ = pool
                        .balancer
                        .update_ramps(rt.tick_at(now), cfg.slow_start());
                }
                for conns in pool.conns.iter() {
                    conns.sweep(cfg.limits().idle_timeout_value());
                }
            }
        }
        for slot in &mut due {
            if slot.at > now {
                continue;
            }
            let (p, id) = (slot.pool, slot.id);
            let Some(check) = rt.config.pool_at(p).and_then(|c| c.health()) else {
                continue;
            };
            let began = Instant::now();
            let ended = probe(&rt, p, id);
            let verdict = judge(
                ended,
                check.timeout_value(),
                check.fall_value(),
                &mut slot.late,
            );
            if let Some(cfg) = rt.config.pool_at(p) {
                if let Some(e) = cfg.endpoints().get(id.index()) {
                    let passed = ended == Probe::Passed;
                    rt.observer
                        .health_checked(cfg.name(), e.addr(), passed, began.elapsed());
                    if let (None, Probe::TimedOut(over)) = (verdict, ended) {
                        rt.observer
                            .health_check_discarded(cfg.name(), e.addr(), over);
                    }
                }
            }
            if let (Some(ok), Some(pool)) = (verdict, rt.pools.get(p)) {
                if let Some(t) = pool.health.check_result(id, ok, rt.tick()) {
                    rt.changed(p, t);
                }
            }
            seq = seq.wrapping_add(1);
            slot.at = Instant::now() + jittered(check.interval_value(), check.jitter_value(), seq);
        }
        refresh_discovery(shared, &mut refresh);
        let next = due
            .iter()
            .map(|d| d.at)
            .chain(refresh.iter().map(|r| r.1))
            .min()
            .unwrap_or(now + HOUSEKEEPING)
            .min(Instant::now() + HOUSEKEEPING);
        if stop.sleep_until(next) {
            return;
        }
    }
}

/// Asks the refreshing discovery sources whose time has come, and reloads a
/// pool whose endpoints changed.
fn refresh_discovery(shared: &Shared, refresh: &mut Vec<(Box<str>, Instant)>) {
    if !shared.discovers() {
        return;
    }
    let builder = shared.builder();
    let now = Instant::now();
    let mut changed: Vec<(Box<str>, DiscoverySlot, Vec<crate::Endpoint>)> = Vec::new();
    let rt = shared.runtime();
    let _ = builder.clone().map_pools(|name, pool| {
        let Some(slot) = pool.discovery_slot().cloned() else {
            return pool;
        };
        let Some(every) = slot.0.refresh_every() else {
            return pool;
        };
        let next = match refresh.iter_mut().find(|r| &*r.0 == name) {
            Some(r) => r,
            None => {
                refresh.push((name.into(), now + every));
                return pool;
            }
        };
        if next.1 > now {
            return pool;
        }
        next.1 = now + every;
        match slot.0.endpoints() {
            Ok(found) => {
                let kept = allowed(found.clone(), pool.allowlist());
                if kept.is_empty() {
                    shared
                        .observer
                        .discovery_failed(name, "no endpoint inside the allowlist");
                } else {
                    let same = rt.config.pool(name).is_some_and(|p| {
                        p.endpoints().len() == kept.len()
                            && p.endpoints()
                                .iter()
                                .zip(&kept)
                                .all(|(a, b)| a.addr() == b.addr())
                    });
                    if !same {
                        changed.push((name.into(), slot, found));
                    }
                }
            }
            Err(e) => shared.observer.discovery_failed(name, e.message()),
        }
        pool
    });
    for (name, slot, found) in changed {
        // Asking may have taken seconds. The answer counts only while the
        // pool still takes its endpoints from this source, and under the
        // allowlist it has now.
        let done = shared.change(|current| {
            let mut ours = false;
            let next = current.map_pools(|n, p| {
                if n != &*name || p.discovery_slot() != Some(&slot) {
                    return p;
                }
                let kept = allowed(found.clone(), p.allowlist());
                if kept.is_empty() {
                    return p;
                }
                ours = true;
                p.with_endpoints(&kept)
            });
            Ok(ours.then_some(next))
        });
        if let Err(e) = done {
            shared.observer.discovery_failed(&name, &e.to_string());
        }
    }
}

/// `interval` plus or minus up to `percent` of it.
fn jittered(interval: Duration, percent: u8, seq: u64) -> Duration {
    if percent == 0 {
        return interval;
    }
    let span = interval.as_nanos() as u64 * u64::from(percent) / 100;
    if span == 0 {
        return interval;
    }
    let r = crate::core::jitter(seq) % (2 * span + 1);
    let ns = (interval.as_nanos() as u64)
        .saturating_add(r)
        .saturating_sub(span);
    Duration::from_nanos(ns)
}

/// The end of a check that stopped with `class`.
fn stopped(class: ErrorClass, deadline: Instant) -> Probe {
    let over = Instant::now().saturating_duration_since(deadline);
    match class {
        ErrorClass::Timeout(_) => Probe::TimedOut(over),
        // A handshake that runs out of time ends as a TLS failure.
        ErrorClass::Tls if !over.is_zero() => Probe::TimedOut(over),
        _ => Probe::Failed,
    }
}

/// One check of endpoint `id`: a connect, and for HTTP checks a request
/// whose status is in the expected range (and whose body, when asked, holds
/// the expected text in its first 4 KiB).
fn probe(rt: &Runtime, p: usize, id: EndpointId) -> Probe {
    let Some(pool) = rt.config.pool_at(p) else {
        return Probe::Failed;
    };
    let (Some(check), Some(endpoint)) = (pool.health(), pool.endpoints().get(id.index())) else {
        return Probe::Failed;
    };
    let deadline = Instant::now() + check.timeout_value();
    let Some(connector) = rt.pools.get(p).map(|r| Arc::clone(&r.connector)) else {
        return Probe::Failed;
    };
    let prelude = super::forward::prelude(pool.proxy_protocol(), None, None, b"");
    let mut io = match connector.connect(endpoint.addr(), &prelude, deadline) {
        Ok(io) => io,
        Err(class) => return stopped(class, deadline),
    };
    let ended = match check.kind() {
        CheckKind::Http {
            path,
            host,
            expect,
            body,
        } => {
            let host: String = match host {
                Some(h) => h.to_string(),
                None => endpoint
                    .server_name_value()
                    .map(str::to_string)
                    .unwrap_or_else(|| match endpoint.addr() {
                        EndpointAddr::Unix(_) => "localhost".into(),
                        addr => addr.to_string(),
                    }),
            };
            let mut request = Request::new("GET", path).header("host", host);
            for (name, value) in check.headers_value() {
                request = request.header(name, value.as_bytes());
            }
            let request = request.close();
            let mut http = ClientConn::with_limits(http_net::Limits::default().with_max_body(4096));
            let mut out = Vec::new();
            if http.send_request(&request, &mut out).is_err() {
                Ok(false)
            } else {
                io.send(&out, deadline).and_then(|()| {
                    read_check(&mut http, io.as_mut(), deadline, expect, body.as_deref())
                })
            }
        }
        _ => Ok(true),
    };
    let ended = match ended {
        Ok(true) => Probe::Passed,
        Ok(false) => Probe::Failed,
        Err(class) => stopped(class, deadline),
    };
    io.close();
    ended
}

/// Reads the answer: whether it is the expected one.
fn read_check(
    http: &mut ClientConn,
    io: &mut dyn super::connector::UpstreamIo,
    deadline: Instant,
    expect: &core::ops::RangeInclusive<u16>,
    body: Option<&str>,
) -> Result<bool, ErrorClass> {
    let mut status_ok = false;
    let mut seen: Vec<u8> = Vec::new();
    loop {
        match http.poll() {
            Ok(ClientEvent::Response(head)) => {
                status_ok = expect.contains(&head.status());
                if !status_ok || body.is_none() {
                    return Ok(status_ok);
                }
            }
            Ok(ClientEvent::Body(b)) => {
                let room = 4096usize.saturating_sub(seen.len());
                seen.extend_from_slice(&b[..b.len().min(room)]);
            }
            Ok(ClientEvent::ResponseEnd) => break,
            Ok(ClientEvent::NeedInput) => {
                let buf = http.read_buf();
                match io.recv(buf, deadline, TimeoutKind::ResponseHead)? {
                    0 => http.feed_eof(),
                    n => http.commit(n),
                }
            }
            Ok(ClientEvent::Closed) | Err(_) => break,
            Ok(_) => {}
        }
        if seen.len() >= 4096 {
            break;
        }
    }
    Ok(status_ok
        && body.is_none_or(|text| {
            seen.windows(text.len().max(1))
                .any(|w| w == text.as_bytes())
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_millis(250);

    fn late(ms: u64) -> Probe {
        Probe::TimedOut(Duration::from_millis(ms))
    }

    #[test]
    fn test_a_timeout_noticed_in_time_is_a_failure() {
        let mut n = 0;
        for ms in [0, 1, 125] {
            assert_eq!(judge(late(ms), T, 2, &mut n), Some(false), "{ms}");
        }
        assert_eq!(judge(late(126), T, 2, &mut n), None);
        // Half the timeout, within 50 ms to 1 s.
        assert_eq!(grace(Duration::from_millis(10)), Duration::from_millis(50));
        assert_eq!(grace(Duration::from_secs(60)), Duration::from_secs(1));
    }

    #[test]
    fn test_late_checks_are_left_out_at_most_fall_times_in_a_row() {
        let mut n = 0;
        assert_eq!(judge(late(3_000), T, 2, &mut n), None);
        assert_eq!(judge(late(5_000), T, 2, &mut n), None);
        assert_eq!(judge(late(3_000), T, 2, &mut n), Some(false));
        assert_eq!(judge(late(3_000), T, 2, &mut n), Some(false));
        // Any check that says something starts the count again.
        for p in [Probe::Passed, Probe::Failed, late(0)] {
            assert_eq!(judge(p, T, 2, &mut n), Some(p == Probe::Passed));
            assert_eq!(judge(late(3_000), T, 2, &mut n), None);
        }
    }

    #[test]
    fn test_an_answer_counts_however_late_it_is_read() {
        let past = Instant::now() - Duration::from_secs(3);
        assert_eq!(stopped(ErrorClass::Connect, past), Probe::Failed);
        assert_eq!(stopped(ErrorClass::UpstreamReset, past), Probe::Failed);
        assert!(matches!(stopped(ErrorClass::Tls, past), Probe::TimedOut(_)));
        let ahead = Instant::now() + Duration::from_secs(30);
        assert_eq!(stopped(ErrorClass::Tls, ahead), Probe::Failed);
    }
}
