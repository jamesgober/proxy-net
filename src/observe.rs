//! Observation: an observer trait with a method per event, and counters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::core::{EndpointState, ErrorClass};
use crate::endpoint::EndpointAddr;

/// Receives the proxy's events. Every method has an empty default, so an
/// observer implements only what it needs, and [`NoObserver`] costs nothing.
/// Methods are called on the thread that runs the exchange: keep them short
/// (count, enqueue), never block.
///
/// ```
/// use std::sync::atomic::{AtomicU64, Ordering};
/// use proxy_net::{Observer, Finished};
///
/// #[derive(Default)]
/// struct Count(AtomicU64);
/// impl Observer for Count {
///     fn finished(&self, _exchange: &Finished) {
///         self.0.fetch_add(1, Ordering::Relaxed);
///     }
/// }
/// let _builder = proxy_net::ProxyBuilder::new().observer(Count::default());
/// ```
pub trait Observer: Send + Sync + 'static {
    /// A request matched route `route`, which goes to `pool`.
    fn route_matched(&self, route: usize, pool: &str) {
        let _ = (route, pool);
    }

    /// The balancer picked `endpoint` for attempt `attempt` (from 1).
    fn endpoint_picked(&self, pool: &str, endpoint: &EndpointAddr, attempt: u8) {
        let _ = (pool, endpoint, attempt);
    }

    /// A connection to `endpoint` is ready: `reused` from the pool, or new
    /// after `took`.
    fn connected(&self, endpoint: &EndpointAddr, took: Duration, reused: bool) {
        let _ = (endpoint, took, reused);
    }

    /// An attempt on `endpoint` failed with `class` and the exchange retries.
    fn retry(&self, endpoint: &EndpointAddr, class: ErrorClass, attempt: u8) {
        let _ = (endpoint, class, attempt);
    }

    /// The response head from `endpoint` arrived `waited` after the request
    /// was sent.
    fn response_head(&self, endpoint: &EndpointAddr, status: u16, waited: Duration) {
        let _ = (endpoint, status, waited);
    }

    /// An exchange ended (each one exactly once).
    fn finished(&self, exchange: &Finished<'_>) {
        let _ = exchange;
    }

    /// An active health check of `endpoint` ended: whether it passed, and
    /// how long it took, connect included (0.8). Called on the health
    /// checker's thread, which runs every check in turn.
    fn health_checked(&self, pool: &str, endpoint: &EndpointAddr, passed: bool, took: Duration) {
        let _ = (pool, endpoint, passed, took);
    }

    /// An active check of `endpoint` timed out but noticed only `late` after
    /// its deadline, so it does not count against the endpoint (0.9). Called
    /// after `health_checked` for the same check. It means this host is too
    /// busy to run its checks, or a name lookup or a custom connector ran
    /// past the deadline. At most the check's `fall` of them in a row are
    /// left out; the next ones count as failures.
    fn health_check_discarded(&self, pool: &str, endpoint: &EndpointAddr, late: Duration) {
        let _ = (pool, endpoint, late);
    }

    /// An endpoint's health changed.
    fn health_changed(
        &self,
        pool: &str,
        endpoint: &EndpointAddr,
        from: EndpointState,
        to: EndpointState,
    ) {
        let _ = (pool, endpoint, from, to);
    }

    /// The proxy refused a request before forwarding it (a route, a check, or
    /// a loop).
    fn refused(&self, class: ErrorClass) {
        let _ = class;
    }

    /// `endpoint` left `leftover` bytes after a complete response: it is out
    /// of step with the proxy, and its connection was closed.
    fn desync(&self, endpoint: &EndpointAddr, leftover: usize) {
        let _ = (endpoint, leftover);
    }

    /// A response on `route` of `bytes` is far above the route's usual
    /// `mean` (over 8 times it, after 100 responses): a sign of a confused
    /// upstream or of data leaving that should not. Reported, never blocked.
    fn response_outlier(&self, route: usize, bytes: u64, mean: u64) {
        let _ = (route, bytes, mean);
    }

    /// Discovery for `pool` failed or gave nothing usable; the pool keeps the
    /// endpoints it had.
    fn discovery_failed(&self, pool: &str, why: &str) {
        let _ = (pool, why);
    }
}

/// The observer that observes nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoObserver;

impl Observer for NoObserver {}

/// What [`Observer::finished`] reports about one exchange.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished<'a> {
    /// The route that matched.
    pub route: usize,
    /// The pool's name.
    pub pool: &'a str,
    /// The endpoint of the last attempt, if one was picked.
    pub endpoint: Option<&'a EndpointAddr>,
    /// The status the client got, if any.
    pub status: Option<u16>,
    /// What ended it, when it failed.
    pub failure: Option<ErrorClass>,
    /// Attempts made.
    pub attempts: u8,
    /// Request body bytes sent upstream.
    pub bytes_up: u64,
    /// Response body bytes relayed to the client.
    pub bytes_down: u64,
    /// From the start of the exchange to its end.
    pub took: Duration,
}

/// Proxy-wide counters, read without locks.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub exchanges: AtomicU64,
    /// Exchanges in flight, held to `Limits::max_exchanges`.
    pub active: AtomicU64,
    pub succeeded: AtomicU64,
    pub failed: AtomicU64,
    pub retries: AtomicU64,
    pub refused: AtomicU64,
    pub desyncs: AtomicU64,
    pub requests: RequestCounts,
}

/// The counters behind [`Requests`].
#[derive(Debug, Default)]
pub(crate) struct RequestCounts {
    pub started: AtomicU64,
    answered: AtomicU64,
    refused: AtomicU64,
    failed: AtomicU64,
    left: AtomicU64,
    unaccounted: AtomicU64,
}

/// How a request ended, as the proxy saw it.
#[cfg(feature = "serve")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Answered,
    Refused,
    Failed,
    Left,
    /// It went past the proxy's `head` and no further.
    Passed,
    /// The proxy forwarded it and did not say how that ended.
    Missing,
}

#[cfg(feature = "serve")]
impl RequestCounts {
    /// Ends one request: what the proxy made of it against what serve-net
    /// did with the connection.
    pub(crate) fn end(&self, verdict: Verdict, end: serve_net::RequestEnd) {
        use serve_net::RequestEnd as End;
        let which = match (verdict, end) {
            (_, End::ServicePanic) => &self.failed,
            (Verdict::Missing, _) => &self.unaccounted,
            (_, End::PeerGone) => &self.left,
            (Verdict::Answered, End::Replied | End::Upgraded) => &self.answered,
            (Verdict::Refused, End::Replied | End::Refused(_)) => &self.refused,
            (Verdict::Failed, End::Replied | End::Refused(_))
            | (Verdict::Answered, End::Refused(_)) => &self.failed,
            // serve-net turned it away by itself: nothing was sent.
            (Verdict::Passed, End::Refused(_) | End::Shed | End::Denied) => &self.refused,
            // The reply was there, or on its way, and serve-net ended it.
            (_, End::TimedOut | End::Denied | End::Shed | End::Drained | End::Killed)
            | (_, End::Dropped) => &self.failed,
            (Verdict::Left, End::Refused(_)) => &self.left,
            _ => &self.unaccounted,
        };
        let _ = which.fetch_add(1, Ordering::Release);
    }
}

/// How the requests that reached the proxy's service ended, since it was
/// built (0.10). Every request that is over is in exactly one of these. Not
/// among them: what the inbound server refuses by itself before the proxy is
/// shown the request (a malformed head, a declared length over the limit),
/// and exchanges made with [`Proxy::forward`](crate::Proxy::forward).
///
/// This is the proxy's half of the story. Whether a server worked on a
/// request it did not answer, only that server knows.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    /// Requests begun.
    pub started: u64,
    /// The whole answer went out, whatever its status; a WebSocket opened.
    pub answered: u64,
    /// Turned away by the proxy or the inbound server; no endpoint was asked.
    /// Not the same as [`ProxyStats::refused`], which has only what the proxy
    /// refused by itself.
    pub refused: u64,
    /// The client got an error from the proxy or the inbound server, or an
    /// answer cut short with its connection closed. A request body that is
    /// malformed or stops early counts here too.
    pub failed: u64,
    /// The client left before its answer was complete.
    pub left: u64,
    /// The proxy cannot say how it ended. Always 0, or its account has a
    /// fault.
    pub unaccounted: u64,
}

impl Requests {
    /// Requests that are not over.
    pub fn running(&self) -> u64 {
        self.started.saturating_sub(self.over())
    }

    fn over(&self) -> u64 {
        [
            self.answered,
            self.refused,
            self.failed,
            self.left,
            self.unaccounted,
        ]
        .iter()
        .sum()
    }
}

impl Counters {
    pub(crate) fn add(counter: &AtomicU64) {
        let _ = counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// A snapshot of the proxy's counters.
///
/// ```no_run
/// let proxy = proxy_net::ProxyBuilder::new()
///     .pool("app", proxy_net::Pool::new(["127.0.0.1:3000"]))
///     .build()?;
/// let stats = proxy.handle().stats();
/// println!("{} exchanges, {} retried", stats.exchanges, stats.retries);
/// # Ok::<(), proxy_net::ProxyError>(())
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProxyStats {
    /// Exchanges started.
    pub exchanges: u64,
    /// Exchanges in flight now, at most `Limits::max_exchanges` (0.8).
    pub active: u64,
    /// Exchanges that relayed a whole response.
    pub succeeded: u64,
    /// Exchanges that failed (an error answer, or a response cut short).
    pub failed: u64,
    /// Retries granted.
    pub retries: u64,
    /// Requests refused before forwarding.
    pub refused: u64,
    /// Upstream responses followed by leftover bytes.
    pub desyncs: u64,
    /// How the requests that reached the proxy's service ended (0.10).
    pub requests: Requests,
}

impl Counters {
    pub(crate) fn snapshot(&self) -> ProxyStats {
        let r = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let q = &self.requests;
        let e = |c: &AtomicU64| c.load(Ordering::Acquire);
        let requests = Requests {
            started: 0,
            answered: e(&q.answered),
            refused: e(&q.refused),
            failed: e(&q.failed),
            left: e(&q.left),
            unaccounted: e(&q.unaccounted),
        };
        // `started` last, so it is never behind the endings: more endings
        // than starts are a fault.
        let started = e(&q.started);
        let requests = Requests {
            started,
            unaccounted: requests.unaccounted + requests.over().saturating_sub(started),
            ..requests
        };
        ProxyStats {
            exchanges: r(&self.exchanges),
            active: r(&self.active),
            succeeded: r(&self.succeeded),
            failed: r(&self.failed),
            retries: r(&self.retries),
            refused: r(&self.refused),
            desyncs: r(&self.desyncs),
            requests,
        }
    }
}

/// The parts of a builder that are not configuration: the observer and the
/// connector. Compared by identity.
#[derive(Clone, Default)]
pub(crate) struct Extras {
    pub observer: Option<std::sync::Arc<dyn Observer>>,
    pub connector: Option<std::sync::Arc<dyn crate::client::Connector>>,
}

impl std::fmt::Debug for Extras {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extras")
            .field("observer", &self.observer.is_some())
            .field("connector", &self.connector.is_some())
            .finish()
    }
}

impl PartialEq for Extras {
    fn eq(&self, other: &Extras) -> bool {
        let same_observer = match (&self.observer, &other.observer) {
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        let same_connector = match (&self.connector, &other.connector) {
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        same_observer && same_connector
    }
}

impl Eq for Extras {}

impl crate::config::ProxyBuilder {
    /// Receives the proxy's events (route matched, endpoint picked, retries,
    /// health changes, each exchange's end). Default: none.
    pub fn observer(mut self, observer: impl Observer) -> crate::config::ProxyBuilder {
        self.extras_mut().observer = Some(std::sync::Arc::new(observer));
        self
    }

    /// How the proxy reaches endpoints. Default
    /// [`TcpConnector`](crate::client::TcpConnector).
    pub fn connector(
        mut self,
        connector: impl crate::client::Connector,
    ) -> crate::config::ProxyBuilder {
        self.extras_mut().connector = Some(std::sync::Arc::new(connector));
        self
    }
}

#[cfg(all(test, feature = "serve"))]
mod tests {
    use serve_net::RequestEnd as End;

    use super::*;

    #[test]
    fn test_every_verdict_and_end_have_one_counter() {
        use Verdict::{Answered, Failed, Left, Missing, Passed, Refused};
        let all = [
            (Answered, End::Replied, "answered"),
            (Answered, End::Upgraded, "answered"),
            (Answered, End::PeerGone, "left"),
            (Answered, End::TimedOut, "failed"),
            (Answered, End::Killed, "failed"),
            (Answered, End::ServicePanic, "failed"),
            (Refused, End::Replied, "refused"),
            (Refused, End::PeerGone, "left"),
            (Refused, End::Drained, "failed"),
            (Refused, End::Upgraded, "unaccounted"),
            (Failed, End::Replied, "failed"),
            (Failed, End::Dropped, "failed"),
            (Failed, End::PeerGone, "left"),
            (Failed, End::Upgraded, "unaccounted"),
            (Left, End::PeerGone, "left"),
            (Left, End::Replied, "unaccounted"),
            (Passed, End::Shed, "refused"),
            (Passed, End::Denied, "refused"),
            (Passed, End::Drained, "failed"),
            (Passed, End::PeerGone, "left"),
            (Passed, End::Replied, "unaccounted"),
            (Missing, End::Replied, "unaccounted"),
            (Missing, End::PeerGone, "unaccounted"),
            (Missing, End::ServicePanic, "failed"),
        ];
        for (verdict, end, name) in all {
            let what = format!("{verdict:?} {end:?}");
            let c = RequestCounts::default();
            c.end(verdict, end);
            let counts = [
                (&c.answered, "answered"),
                (&c.refused, "refused"),
                (&c.failed, "failed"),
                (&c.left, "left"),
                (&c.unaccounted, "unaccounted"),
            ];
            for (counter, of) in counts {
                let n = counter.load(Ordering::Relaxed);
                assert_eq!(n, u64::from(of == name), "{what}: {of}");
            }
        }
    }
}
