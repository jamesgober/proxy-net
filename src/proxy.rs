//! The running proxy: `Proxy`, its handle, live changes, and the health
//! snapshot.

use std::boxed::Box;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::vec::Vec;

use crate::client::checker::{self, Stop};
use crate::client::discovery::allowed;
use crate::client::forward::{Forward, RequestParts};
use crate::client::runtime::{Runtime, Shared};
use crate::config::{Config, ProxyBuilder};
use crate::core::account::Attempts;
use crate::core::{EndpointId, EndpointState};
use crate::endpoint::{Endpoint, EndpointAddr};
use crate::error::ConfigError;
use crate::observe::{Counters, Observer, ProxyStats};

/// Why a proxy could not start.
#[non_exhaustive]
#[derive(Debug)]
pub enum ProxyError {
    /// The configuration was refused.
    Config(ConfigError),
    /// serve-net could not start (the listener could not be bound, or its
    /// configuration was refused).
    #[cfg(feature = "serve")]
    Serve(serve_net::ServeError),
    /// The health checker thread could not be started.
    Io(std::io::Error),
    /// An [`Inbound`](crate::Inbound) setting was refused; the text names it.
    #[cfg(feature = "serve")]
    Inbound(&'static str),
}

impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProxyError::Config(e) => write!(f, "configuration: {e}"),
            #[cfg(feature = "serve")]
            ProxyError::Serve(e) => write!(f, "server: {e}"),
            ProxyError::Io(e) => write!(f, "health checker: {e}"),
            #[cfg(feature = "serve")]
            ProxyError::Inbound(what) => write!(f, "inbound: {what}"),
        }
    }
}

impl std::error::Error for ProxyError {}

impl From<ConfigError> for ProxyError {
    fn from(e: ConfigError) -> ProxyError {
        ProxyError::Config(e)
    }
}

/// Asks every pool's discovery source for its endpoints and puts them in the
/// builder; a source that fails or gives nothing inside its allowlist leaves
/// the pool as it was, and the observer hears about it.
pub(crate) fn discover(builder: ProxyBuilder, observer: &dyn Observer) -> ProxyBuilder {
    builder.map_pools(|name, pool| {
        let Some(slot) = pool.discovery_slot().cloned() else {
            return pool;
        };
        match slot.0.endpoints() {
            Ok(found) => {
                let kept = allowed(found, pool.allowlist());
                if kept.is_empty() {
                    observer.discovery_failed(name, "no endpoint inside the allowlist");
                    pool
                } else {
                    pool.with_endpoints(&kept)
                }
            }
            Err(e) => {
                observer.discovery_failed(name, e.message());
                pool
            }
        }
    })
}

impl ProxyBuilder {
    /// Builds the proxy: asks discovery sources for their endpoints, checks
    /// the configuration as [`config`](ProxyBuilder::config) does, then
    /// starts its running state (balancers, health, connection pools, and
    /// the health checker thread).
    ///
    /// ```no_run
    /// let proxy = proxy_net::ProxyBuilder::new()
    ///     .pool("app", proxy_net::Pool::new(["127.0.0.1:3000"]))
    ///     .build()?;
    /// # let _ = proxy;
    /// # Ok::<(), proxy_net::ProxyError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// `Config` as `config` does (and for TLS settings that cannot be
    /// loaded); `Io` when the health checker thread cannot start.
    pub fn build(self) -> Result<Proxy, ProxyError> {
        let (observer, connector) = self.parts();
        let builder = discover(self, &*observer);
        let config = builder.clone().config()?;
        let counters = Arc::new(Counters::default());
        let rt = Runtime::new(config, connector.as_ref(), observer, counters, None, None)?;
        let shared = Arc::new(Shared::new(builder, rt));
        let stop = Arc::new(Stop::default());
        let checker =
            checker::spawn(Arc::clone(&shared), Arc::clone(&stop)).map_err(ProxyError::Io)?;
        Ok(Proxy {
            shared,
            stop,
            checker: Some(checker),
        })
    }
}

/// A proxy: the validated configuration and the running state behind it
/// (balancers, health, retry budgets, connection pools, and the health
/// checker thread). Built by [`ProxyBuilder::build`](crate::ProxyBuilder::build).
///
/// ```no_run
/// let proxy = proxy_net::ProxyBuilder::new()
///     .pool("app", proxy_net::Pool::new(["127.0.0.1:3000", "127.0.0.1:3001"]))
///     .build()?;
/// // With the `serve` feature: `let running = proxy.serve("127.0.0.1:8080")?;`
/// assert_eq!(proxy.handle().health().pools[0].endpoints.len(), 2);
/// # Ok::<(), proxy_net::ProxyError>(())
/// ```
pub struct Proxy {
    pub(crate) shared: Arc<Shared>,
    pub(crate) stop: Arc<Stop>,
    pub(crate) checker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy").finish_non_exhaustive()
    }
}

impl Proxy {
    /// A handle for snapshots and live changes, cheap to clone.
    pub fn handle(&self) -> ProxyHandle {
        ProxyHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// The current configuration.
    pub fn config(&self) -> Config {
        self.shared.runtime().config.clone()
    }

    /// Starts forwarding one request that matched route `route` of the
    /// current configuration: the transport-neutral entry the serve-net
    /// service uses, for other inbound engines. `None` when the route does
    /// not exist.
    pub fn forward(&self, route: usize, parts: RequestParts) -> Option<Forward> {
        let rt = self.shared.runtime();
        let pool = rt.config.routes().get(route)?.pool_index();
        Some(Forward::new(rt, route, pool, parts))
    }

    /// The hash key of `bytes` for pool `pool`'s consistent hashing.
    pub fn hash(&self, pool: usize, bytes: &[u8]) -> Option<u64> {
        self.shared
            .runtime()
            .pools
            .get(pool)
            .map(|p| p.balancer.hash(bytes))
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shared.set_listening(Listening::No);
        self.stop.stop();
        if let Some(t) = self.checker.take() {
            let _ = t.join();
        }
        for pool in self.shared.runtime().pools.iter() {
            for conns in pool.conns.iter() {
                conns.close_idle();
            }
        }
    }
}

/// A handle to a running proxy: snapshots of health and counters, and live
/// changes.
#[derive(Clone)]
pub struct ProxyHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ProxyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyHandle").finish_non_exhaustive()
    }
}

impl ProxyHandle {
    /// The health of every endpoint, read without locks.
    pub fn health(&self) -> HealthSnapshot {
        let rt = self.shared.runtime();
        let pools = rt
            .config
            .pools()
            .iter()
            .zip(rt.pools.iter())
            .map(|(cfg, p)| PoolHealth {
                name: cfg.name().into(),
                endpoints: cfg
                    .endpoints()
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let id = EndpointId(i as u16);
                        let (open, idle) = p.conns.get(i).map_or((0, 0), |c| c.counts());
                        EndpointHealth {
                            addr: e.addr().clone(),
                            state: p.health.state(id),
                            eligible: p.balancer.is_eligible(id),
                            active: p.balancer.active(id),
                            websockets: p.balancer.websockets(id),
                            open,
                            idle,
                            latency_ns: p.balancer.latency(id),
                            ramp: p.balancer.ramp(id),
                            adaptive_limit: p
                                .adaptive
                                .as_ref()
                                .and_then(|a| a.get(i))
                                .map(|l| l.limit()),
                            failing: p.balancer.is_failing(id),
                            unproven: p.balancer.is_unproven(id),
                            attempts: p.balancer.attempts(id),
                        }
                    })
                    .collect(),
            })
            .collect();
        HealthSnapshot { pools }
    }

    /// The proxy's counters (they run across reloads).
    pub fn stats(&self) -> ProxyStats {
        self.shared.counters.snapshot()
    }

    /// Whether endpoint `id` of pool `pool` may be picked now.
    pub fn is_eligible(&self, pool: usize, id: EndpointId) -> bool {
        self.shared
            .runtime()
            .pools
            .get(pool)
            .is_some_and(|p| p.balancer.is_eligible(id))
    }

    /// Replaces the whole configuration while traffic flows. Exchanges in
    /// flight finish on the configuration they started with; an endpoint in
    /// both (same pool name and address) keeps its health, its counts and
    /// estimates, and its pooled connections; one that is gone takes nothing new.
    ///
    #[cfg_attr(feature = "serve", doc = "```no_run")]
    #[cfg_attr(not(feature = "serve"), doc = "```ignore")]
    /// let running = proxy_net::proxy("127.0.0.1:8080", ["127.0.0.1:3000"])?;
    /// running.handle().reload(
    ///     proxy_net::ProxyBuilder::new().pool("default", proxy_net::Pool::new(["127.0.0.1:3001"])),
    /// )?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The new configuration's `ConfigError`; the running one is unchanged.
    pub fn reload(&self, builder: ProxyBuilder) -> Result<(), ConfigError> {
        self.shared.reload(builder)
    }

    /// Replaces the endpoints of pool `pool` (what discovery does).
    ///
    /// # Errors
    ///
    /// `UnknownPool` when there is no such pool, or the new configuration's
    /// `ConfigError`.
    pub fn set_endpoints(&self, pool: &str, endpoints: &[Endpoint]) -> Result<(), ConfigError> {
        self.shared.change(|current| {
            if !current.has_pool(pool) {
                return Err(ConfigError::new(
                    crate::ConfigItem::Pool(pool.into()),
                    crate::ConfigReason::UnknownPool,
                ));
            }
            Ok(Some(current.map_pools(|name, p| {
                if name == pool {
                    p.with_endpoints(endpoints)
                } else {
                    p
                }
            })))
        })
    }

    /// Drains one endpoint: it takes no new exchanges, finishes the ones in
    /// flight, and its idle connections close; it stays draining across
    /// reloads while it is in the configuration. Once a change removes it,
    /// the drain is over: added back later, it starts fresh (0.8). `false`
    /// when there is no such endpoint.
    pub fn drain_endpoint(&self, pool: &str, endpoint: &EndpointAddr) -> bool {
        self.shared.drain(pool, endpoint)
    }

    /// What this proxy still has on a draining endpoint, without waiting
    /// (0.10). [`wait_drained`](Self::wait_drained) is the same answer,
    /// waited for.
    pub fn drained(&self, pool: &str, endpoint: &EndpointAddr) -> Drained {
        self.shared.drained(pool, endpoint, &mut None)
    }

    /// Waits until nothing of this proxy runs on a draining endpoint, for at
    /// most `within` (0.10). Requests count until their connection is free
    /// or closed, WebSockets until their socket is closed, and those that
    /// began before a live change count as well.
    ///
    /// Each proxy knows only its own: with two in front of a server, wait on
    /// both. An endpoint listed in two pools is counted in each of them.
    ///
    #[cfg_attr(feature = "serve", doc = "```no_run")]
    #[cfg_attr(not(feature = "serve"), doc = "```ignore")]
    /// # fn replace() {}
    /// use std::time::Duration;
    /// use proxy_net::{Drained, Endpoint};
    /// let running = proxy_net::proxy("127.0.0.1:8080", ["127.0.0.1:3000", "127.0.0.1:3001"])?;
    /// let handle = running.handle();
    /// let server = Endpoint::parse("127.0.0.1:3000")?.addr().clone();
    /// handle.drain_endpoint("default", &server);
    /// match handle.wait_drained("default", &server, Duration::from_secs(30)) {
    ///     Drained::Empty { attempts, .. } => {
    ///         println!("{} sent and not answered", attempts.lost);
    ///         replace();
    ///     }
    ///     Drained::Left { requests, websockets, .. } => {
    ///         println!("still {requests} requests and {websockets} WebSockets");
    ///     }
    ///     other => println!("cannot tell: {other:?}"),
    /// }
    /// handle.restore_endpoint("default", &server);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn wait_drained(&self, pool: &str, endpoint: &EndpointAddr, within: Duration) -> Drained {
        let begun = Instant::now();
        let (mut last, mut empty) = (None, None);
        loop {
            let now = self.shared.drained(pool, endpoint, &mut last);
            let left = within.saturating_sub(begun.elapsed());
            let wait = match now {
                Drained::Left { .. } => true,
                // The last one may be between two attempts, where it is not
                // settled yet how the first ended.
                Drained::Empty { attempts } => {
                    let since = *empty.get_or_insert_with(Instant::now);
                    attempts.running() > 0 && since.elapsed() < SETTLE
                }
                Drained::Unknown(_) => false,
            };
            if !wait || left.is_zero() {
                return now;
            }
            std::thread::sleep(left.min(LOOK_EVERY));
        }
    }

    /// Ends a drain (0.10): the endpoint may take requests again. It starts
    /// without history, so a pool with active checks sends it traffic once it
    /// passed them, and a pool with a slow start ramps it up. `false` when
    /// there is no such endpoint or it was not draining.
    pub fn restore_endpoint(&self, pool: &str, endpoint: &EndpointAddr) -> bool {
        self.shared.restore(pool, endpoint)
    }

    /// Whether this proxy can serve now: what it listens on, and for each
    /// pool how many endpoints can take a request (0.10).
    ///
    /// ```
    /// let proxy = proxy_net::ProxyBuilder::new()
    ///     .pool("app", proxy_net::Pool::new(["127.0.0.1:3000"]))
    ///     .build()?;
    /// let ready = proxy.handle().ready();
    /// assert_eq!(ready.pools[0].healthy, 1);
    /// assert!(!ready.is_ready()); // Nothing listens yet.
    /// # Ok::<(), proxy_net::ProxyError>(())
    /// ```
    pub fn ready(&self) -> Readiness {
        let rt = self.shared.runtime();
        Readiness {
            listening: self.shared.listening(),
            pools: rt
                .config
                .pools()
                .iter()
                .zip(rt.pools.iter())
                .map(|(cfg, p)| PoolReadiness {
                    name: cfg.name().into(),
                    healthy: p.health.healthy_count(),
                })
                .collect(),
        }
    }
}

/// How often `wait_drained` looks. Nothing on the way of a request wakes it,
/// so requests pay nothing for it.
const LOOK_EVERY: Duration = Duration::from_millis(5);

/// How long `wait_drained` waits for the account of an empty endpoint.
const SETTLE: Duration = Duration::from_secs(1);

/// What is left on an endpoint, from [`ProxyHandle::drained`] and
/// [`ProxyHandle::wait_drained`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drained {
    /// Nothing of this proxy runs on it, and nothing will until the drain
    /// ends.
    #[non_exhaustive]
    Empty {
        /// How the attempts at it ended since it joined the configuration.
        attempts: Attempts,
    },
    /// These are still running on it.
    #[non_exhaustive]
    Left {
        /// Requests, upgrades being opened not among them.
        requests: u32,
        /// WebSockets, open or being opened.
        websockets: u32,
    },
    /// It cannot be told.
    Unknown(DrainUnknown),
}

/// Why a [`Drained`] cannot be told.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainUnknown {
    /// The pool or the endpoint is not in the configuration.
    NoSuchEndpoint,
    /// The endpoint is not draining, so its count can rise at any moment.
    NotDraining,
}

/// What a proxy listens on, in [`Readiness`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listening {
    /// Nothing: not served yet, or stopped.
    No,
    /// Its own listener.
    Yes,
    /// A server the application runs, with `Proxy::service` mounted. The
    /// proxy does not see whether that server listens or drains.
    Elsewhere,
    /// Its own listener is closed and the last requests finish.
    Stopping,
}

/// Whether a proxy can serve, from [`ProxyHandle::ready`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Readiness {
    /// What it listens on.
    pub listening: Listening,
    /// The pools, in configuration order.
    pub pools: Vec<PoolReadiness>,
}

impl Readiness {
    /// True when the proxy listens (or an application's server does, as far
    /// as the proxy knows) and every pool has an endpoint that can take a
    /// request.
    pub fn is_ready(&self) -> bool {
        matches!(self.listening, Listening::Yes | Listening::Elsewhere)
            && self.pools.iter().all(|p| p.healthy > 0)
    }
}

/// One pool in [`Readiness`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolReadiness {
    /// The pool's name.
    pub name: Box<str>,
    /// Endpoints that can take a request: not draining, not ejected, and
    /// past their active checks when the pool has some.
    pub healthy: usize,
}

/// The health of every pool.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthSnapshot {
    /// The pools, in configuration order.
    pub pools: Vec<PoolHealth>,
}

/// The health of one pool.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolHealth {
    /// The pool's name.
    pub name: Box<str>,
    /// Its endpoints, in configuration order.
    pub endpoints: Vec<EndpointHealth>,
}

/// The health of one endpoint.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointHealth {
    /// Its address.
    pub addr: EndpointAddr,
    /// Its health state.
    pub state: EndpointState,
    /// Whether the balancer may pick it now.
    pub eligible: bool,
    /// Exchanges in flight on it, open WebSockets included (0.10).
    pub active: u32,
    /// The open WebSockets among them (0.10).
    pub websockets: u32,
    /// Open connections (in use and idle).
    pub open: u32,
    /// Idle pooled connections.
    pub idle: u32,
    /// Its latency estimate, in nanoseconds.
    pub latency_ns: u64,
    /// Its slow-start share, in percent (100 when it is not ramping).
    pub ramp: u32,
    /// Its adaptive concurrency limit, when the pool has one (0.7).
    pub adaptive_limit: Option<u32>,
    /// Whether it answers far more server errors than the best endpoint of
    /// the pool, so that least connections and power of two choices give it
    /// at most its weight's share (0.9.1).
    pub failing: bool,
    /// It was added, came back, or failed, and has not given five answers
    /// below 500 since. While the pool has proven endpoints, this one gets
    /// repeatable requests only, and one at a time until its first good
    /// answer (0.10).
    pub unproven: bool,
    /// How the attempts at it ended since it joined the configuration (0.10).
    pub attempts: Attempts,
}
