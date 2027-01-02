//! The running state behind a `Proxy`: per pool, its balancer, health, retry
//! budget, and connections; and the slot that swaps it on a reload.

use std::boxed::Box;
use std::net::SocketAddr;
use std::string::String;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::time::Instant;
use std::vec::Vec;

use super::connector::Connector;
use super::pool::EndpointConns;
use crate::config::{Config, ProxyBuilder};
use crate::core::adaptive::GradientLimit;
use crate::core::balance::LoadCount;
use crate::core::{
    Balancer, EndpointId, EndpointState, HealthTable, RetryBudget, Tick, Transition,
};
use crate::endpoint::EndpointAddr;
use crate::observe::{Counters, Observer};
use crate::proxy::{DrainUnknown, Drained, Listening};

/// One pool's running state.
pub(crate) struct PoolRuntime {
    pub balancer: Balancer,
    pub health: HealthTable,
    pub budget: RetryBudget,
    /// Held while the eligible endpoints are worked out from the health.
    refresh: Mutex<()>,
    pub conns: Box<[Arc<EndpointConns>]>,
    pub connector: Arc<dyn Connector>,
    /// Per endpoint, the adaptive concurrency limit when the pool has one.
    pub adaptive: Option<Box<[Arc<GradientLimit>]>>,
    /// Counts the changes of how connections are made (TLS, the PROXY
    /// protocol, the check of names). A pooled connection made another way
    /// is not reused.
    pub transport: u32,
    /// The pool's TLS settings as a connector, for the WebSocket bridge,
    /// which drives its own sockets.
    #[cfg(all(feature = "tls", feature = "ws"))]
    pub tls: Option<Arc<super::tls::TlsConnector>>,
}

/// Response size statistics of one route (idea I-4).
#[derive(Default)]
pub(crate) struct RouteSizes {
    pub mean: AtomicU64,
    pub count: AtomicU64,
}

/// Everything one configuration holds while it runs.
pub(crate) struct Runtime {
    pub config: Config,
    pub pools: Box<[PoolRuntime]>,
    pub observer: Arc<dyn Observer>,
    pub origin: Instant,
    pub counters: Arc<Counters>,
    pub routes: Box<[RouteSizes]>,
    pub listener: Option<SocketAddr>,
    /// The counts of endpoints that changes removed, while something still
    /// runs on them: one that is added back continues its count.
    removed: Vec<Removed>,
    /// Counts reloads, so a request matched under one configuration is
    /// matched again under the next.
    pub generation: u32,
}

/// The count of an endpoint a change removed.
struct Removed {
    pool: Box<str>,
    addr: EndpointAddr,
    count: Weak<LoadCount>,
}

/// A pool's TLS connector, when it has TLS settings.
#[cfg(feature = "tls")]
type TlsPart = Option<Arc<super::tls::TlsConnector>>;

/// The connector for one pool: the configured one, or TCP (with TLS when the
/// pool has it and the `tls` feature is on). With TLS, also the TLS
/// connector itself, built once for both uses.
#[cfg(feature = "tls")]
fn connector_for(
    pool: &crate::pool::PoolConfig,
    custom: Option<&Arc<dyn Connector>>,
) -> Result<(Arc<dyn Connector>, TlsPart), crate::ConfigError> {
    let tls = match pool.tls() {
        Some(t) => {
            let mut c = super::tls::TlsConnector::new(t).map_err(|reason| {
                crate::ConfigError::new(crate::ConfigItem::Pool(pool.name().into()), reason)
            })?;
            if pool.guards_names() {
                c = c.guarding_names();
            }
            Some(Arc::new(c))
        }
        None => None,
    };
    let connector: Arc<dyn Connector> = match (custom, &tls) {
        (Some(c), _) => Arc::clone(c),
        (None, Some(t)) => Arc::clone(t) as Arc<dyn Connector>,
        (None, None) => Arc::new(tcp_for(pool)),
    };
    Ok((connector, tls))
}

/// The connector for one pool: the configured one, or TCP.
#[cfg(not(feature = "tls"))]
fn connector_for(
    pool: &crate::pool::PoolConfig,
    custom: Option<&Arc<dyn Connector>>,
) -> Result<(Arc<dyn Connector>, ()), crate::ConfigError> {
    if let Some(c) = custom {
        return Ok((Arc::clone(c), ()));
    }
    if pool.tls().is_some() {
        return Err(crate::ConfigError::new(
            crate::ConfigItem::Pool(pool.name().into()),
            crate::ConfigReason::Inconsistent {
                what: "tls: build with the `tls` feature to connect with TLS",
            },
        ));
    }
    Ok((Arc::new(tcp_for(pool)), ()))
}

/// The pool's TCP connector: names checked at each dial when its endpoints
/// come from discovery with no allowlist (D-079).
fn tcp_for(pool: &crate::pool::PoolConfig) -> super::connector::TcpConnector {
    let mut tcp = super::connector::TcpConnector::new();
    if let Some(peer) = pool.unix_peer() {
        tcp = tcp.unix_peer(peer);
    }
    if pool.guards_names() {
        tcp.guarding_names()
    } else {
        tcp
    }
}

/// The least and most an endpoint's adaptive limit may be.
fn adaptive_bounds(e: &crate::Endpoint) -> (u32, u32) {
    let cap = e.max_connections_value().max(1);
    (cap.min(4), cap)
}

impl Runtime {
    /// The running state of `config`. Endpoints also in `previous` (same pool
    /// name, same address) keep their health, their counts and estimates, and
    /// their pooled connections.
    pub(crate) fn new(
        config: Config,
        custom: Option<&Arc<dyn Connector>>,
        observer: Arc<dyn Observer>,
        counters: Arc<Counters>,
        previous: Option<&Runtime>,
        listener: Option<SocketAddr>,
    ) -> Result<Runtime, crate::ConfigError> {
        let mut pools = Vec::with_capacity(config.pools().len());
        let removed = previous.map_or_else(Vec::new, |r| r.removed_by(&config));
        let origin = previous.map_or_else(Instant::now, |r| r.origin);
        let now = Tick(
            u64::try_from(Instant::now().saturating_duration_since(origin).as_nanos())
                .unwrap_or(u64::MAX),
        );
        for p in config.pools() {
            let mut balancer = Balancer::with_key(p, config.hash_key());
            let health = HealthTable::new(p);
            let old = previous.and_then(|r| {
                r.config
                    .pools()
                    .iter()
                    .position(|q| q.name() == p.name())
                    .map(|i| (r, i))
            });
            let mut budget = RetryBudget::new(p.retry());
            let mut transport = 0;
            if let Some((r, i)) = old {
                balancer.adopt_pool(&r.pools[i].balancer);
                budget.adopt(&r.pools[i].budget);
                let q = &r.config.pools()[i];
                let same = q.tls() == p.tls()
                    && q.proxy_protocol() == p.proxy_protocol()
                    && q.guards_names() == p.guards_names()
                    && q.unix_peer() == p.unix_peer();
                transport = r.pools[i].transport.wrapping_add(u32::from(!same));
            }
            let mut limits = p
                .limits()
                .adaptive_concurrency_value()
                .then(|| Vec::with_capacity(p.endpoints().len()));
            let mut conns = Vec::with_capacity(p.endpoints().len());
            for (j, e) in p.endpoints().iter().enumerate() {
                let carried = old.and_then(|(r, i)| {
                    let k = r.config.pools()[i]
                        .endpoints()
                        .iter()
                        .position(|x| x.addr() == e.addr())?;
                    health.adopt(
                        EndpointId(j as u16),
                        &r.pools[i].health,
                        EndpointId(k as u16),
                    );
                    balancer.adopt(
                        EndpointId(j as u16),
                        &r.pools[i].balancer,
                        EndpointId(k as u16),
                    );
                    let limit = r.pools[i]
                        .adaptive
                        .as_ref()
                        .and_then(|a| a.get(k))
                        .map(Arc::clone);
                    Some((Arc::clone(&r.pools[i].conns[k]), limit))
                });
                // An endpoint a live change adds to a running pool ramps up
                // like one that comes back.
                if carried.is_none() && old.is_some() {
                    balancer.distrust(EndpointId(j as u16));
                    if !p.slow_start().is_zero() {
                        balancer.start_ramp(EndpointId(j as u16), now);
                    }
                }
                let (kept, limit) = match carried {
                    Some((c, l)) => (Some(c), l),
                    None => (None, None),
                };
                if let Some(limits) = &mut limits {
                    let (min, max) = adaptive_bounds(e);
                    limits
                        .push(limit.unwrap_or_else(|| {
                            Arc::new(GradientLimit::new(max.min(32), min, max))
                        }));
                }
                conns.push(
                    kept.unwrap_or_else(|| Arc::new(EndpointConns::new(e.max_connections_value()))),
                );
            }
            let _ = balancer.refresh(&health);
            #[cfg(all(feature = "tls", feature = "ws"))]
            let (connector, tls) = connector_for(p, custom)?;
            #[cfg(not(all(feature = "tls", feature = "ws")))]
            let (connector, _) = connector_for(p, custom)?;
            pools.push(PoolRuntime {
                adaptive: limits.map(Vec::into_boxed_slice),
                transport,
                balancer,
                health,
                budget,
                refresh: Mutex::new(()),
                conns: conns.into_boxed_slice(),
                connector,
                #[cfg(all(feature = "tls", feature = "ws"))]
                tls,
            });
        }
        let routes = (0..config.routes().len())
            .map(|_| RouteSizes::default())
            .collect();
        Ok(Runtime {
            config,
            pools: pools.into_boxed_slice(),
            observer,
            origin,
            counters,
            routes,
            listener,
            removed,
            generation: previous.map_or(1, |r| r.generation.wrapping_add(1).max(1)),
        })
    }

    /// The counts to remember when `next` takes over: of the endpoints it does
    /// not have, those that something still holds.
    fn removed_by(&self, next: &Config) -> Vec<Removed> {
        let gone = |pool: &str, addr: &EndpointAddr| {
            !next
                .pool(pool)
                .is_some_and(|p| p.endpoints().iter().any(|e| e.addr() == addr))
        };
        let mut kept = Vec::new();
        for (cfg, p) in self.config.pools().iter().zip(self.pools.iter()) {
            for (i, e) in cfg.endpoints().iter().enumerate() {
                if let (true, Some(count)) = (
                    gone(cfg.name(), e.addr()),
                    p.balancer.count_of(EndpointId(i as u16)),
                ) {
                    kept.push(Removed {
                        pool: cfg.name().into(),
                        addr: e.addr().clone(),
                        count,
                    });
                }
            }
        }
        for r in &self.removed {
            if r.count.strong_count() > 0 && gone(&r.pool, &r.addr) {
                kept.push(Removed {
                    pool: r.pool.clone(),
                    addr: r.addr.clone(),
                    count: Weak::clone(&r.count),
                });
            }
        }
        kept
    }

    /// Where endpoint `addr` of `pool` is in this configuration.
    fn find(&self, pool: &str, addr: &EndpointAddr) -> Option<(usize, EndpointId)> {
        let p = self.config.pools().iter().position(|p| p.name() == pool)?;
        let i = self.config.pools()[p]
            .endpoints()
            .iter()
            .position(|e| e.addr() == addr)?;
        Some((p, EndpointId(i as u16)))
    }

    /// Continues the counts of endpoints that an earlier change removed and
    /// this configuration has again. Called once it is certain that this one
    /// takes over: it ends their drain.
    fn adopt_removed(&mut self, previous: &Runtime) {
        for r in &previous.removed {
            let Some((p, id)) = self.find(&r.pool, &r.addr) else {
                continue;
            };
            let balancer = &mut self.pools[p].balancer;
            balancer.adopt_count(id, &r.count);
            if previous.config.pool(&r.pool).is_some() {
                balancer.distrust(id);
            }
        }
    }

    /// Gives the connections and limits carried over from the runtime before
    /// this one the caps of this configuration. Called once it is certain
    /// that this one takes over.
    fn apply_caps(&self) {
        for (cfg, p) in self.config.pools().iter().zip(self.pools.iter()) {
            for (i, e) in cfg.endpoints().iter().enumerate() {
                if let Some(c) = p.conns.get(i) {
                    c.set_max(e.max_connections_value());
                }
                if let Some(l) = p.adaptive.as_ref().and_then(|a| a.get(i)) {
                    let (min, max) = adaptive_bounds(e);
                    l.set_bounds(min, max);
                }
            }
        }
    }

    /// Now as the core's time.
    pub(crate) fn tick(&self) -> Tick {
        self.tick_at(Instant::now())
    }

    pub(crate) fn tick_at(&self, at: Instant) -> Tick {
        Tick(
            u64::try_from(at.saturating_duration_since(self.origin).as_nanos()).unwrap_or(u64::MAX),
        )
    }

    /// The instant of a core deadline.
    pub(crate) fn instant(&self, t: Tick) -> Instant {
        self.origin + std::time::Duration::from_nanos(t.0)
    }

    /// Reports a health change, starts a slow-start ramp when an endpoint
    /// comes back, and refreshes the pool's eligible set.
    pub(crate) fn changed(&self, pool: usize, t: Transition) {
        self.apply(pool, t);
        self.report(pool, t);
    }

    fn apply(&self, pool: usize, t: Transition) {
        let (Some(rt), Some(cfg)) = (self.pools.get(pool), self.config.pool_at(pool)) else {
            return;
        };
        let back = t.to == EndpointState::Healthy
            && matches!(
                t.from,
                EndpointState::Ejected { .. } | EndpointState::Unhealthy
            )
            || t.from == EndpointState::Draining;
        // With active checks, traffic begins once they passed and not when
        // the drain ended or the endpoint was added.
        let begins = t.from == EndpointState::Unknown
            && t.to == EndpointState::Healthy
            && rt.balancer.is_unproven(t.endpoint);
        if back {
            rt.balancer.distrust(t.endpoint);
        }
        if (back || begins) && !cfg.slow_start().is_zero() {
            rt.balancer.start_ramp(t.endpoint, self.tick());
        }
        // One at a time: a refresh that read the health before this change
        // must not store its result after this one.
        let _one = rt.refresh.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = rt.balancer.refresh(&rt.health);
    }

    /// Tells the observer, which may change the proxy from there: never
    /// called while `Shared::changes` is held.
    fn report(&self, pool: usize, t: Transition) {
        let Some(cfg) = self.config.pool_at(pool) else {
            return;
        };
        if let Some(e) = cfg.endpoints().get(t.endpoint.index()) {
            self.observer
                .health_changed(cfg.name(), e.addr(), t.from, t.to);
        }
    }

    /// The endpoint's connections.
    pub(crate) fn conns(&self, pool: usize, id: EndpointId) -> Option<&EndpointConns> {
        self.pools.get(pool)?.conns.get(id.index()).map(|c| &**c)
    }

    /// Records a response's size for its route and reports one far above the
    /// route's mean (idea I-4).
    pub(crate) fn response_size(&self, route: usize, bytes: u64) {
        let Some(r) = self.routes.get(route) else {
            return;
        };
        let n = r.count.fetch_add(1, Ordering::Relaxed);
        let mean = r.mean.load(Ordering::Relaxed);
        // A mean over at least 100 responses, and a response over 8 times it
        // and over 64 KiB, is reported (never blocked).
        if n >= 100 && mean > 0 && bytes > mean.saturating_mul(8) && bytes > 64 * 1024 {
            self.observer.response_outlier(route, bytes, mean);
        }
        let next = if n == 0 {
            bytes
        } else {
            let delta = (i128::from(bytes) - i128::from(mean)) / 32;
            (i128::from(mean) + delta).clamp(0, i128::from(u64::MAX)) as u64
        };
        r.mean.store(next, Ordering::Relaxed);
    }
}

/// The swappable state of a proxy: the current runtime, the builder it came
/// from (for live changes), and the drained endpoints.
pub(crate) struct Shared {
    current: RwLock<Arc<Runtime>>,
    builder: Mutex<ProxyBuilder>,
    /// Held for the whole of a live change, so that each one starts from the
    /// result of the one before. Taken before the other locks here.
    changes: Mutex<()>,
    drained: Mutex<Vec<(Box<str>, EndpointAddr)>>,
    pub listener: OnceLock<SocketAddr>,
    listening: Mutex<Listening>,
    pub counters: Arc<Counters>,
    pub observer: Arc<dyn Observer>,
    pub connector: Option<Arc<dyn Connector>>,
    #[cfg_attr(not(feature = "serve"), allow(dead_code))]
    ids: AtomicU64,
    #[cfg_attr(not(feature = "serve"), allow(dead_code))]
    seed: u64,
}

impl Shared {
    /// A new request id: 32 hex digits, unique within the process and
    /// unpredictable from outside (two mixes of a counter and a start-up
    /// seed).
    #[cfg_attr(not(feature = "serve"), allow(dead_code))]
    pub(crate) fn next_request_id(&self) -> String {
        let n = self.ids.fetch_add(1, Ordering::Relaxed);
        let a = crate::core::jitter(self.seed ^ n);
        let b = crate::core::jitter(a ^ self.seed.rotate_left(17));
        format!("{a:016x}{b:016x}")
    }

    pub(crate) fn new(builder: ProxyBuilder, runtime: Runtime) -> Shared {
        let (observer, connector) = builder.parts();
        Shared {
            counters: Arc::clone(&runtime.counters),
            current: RwLock::new(Arc::new(runtime)),
            builder: Mutex::new(builder),
            changes: Mutex::new(()),
            drained: Mutex::new(Vec::new()),
            listener: OnceLock::new(),
            listening: Mutex::new(Listening::No),
            observer,
            connector,
            ids: AtomicU64::new(0),
            seed: {
                let t = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64);
                crate::core::jitter(t ^ (std::process::id() as u64).rotate_left(32))
            },
        }
    }

    /// The runtime new exchanges use (one uncontended read lock).
    pub(crate) fn runtime(&self) -> Arc<Runtime> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Builds `builder` into a new runtime that carries over the matching
    /// endpoints, and swaps it in. Exchanges in flight keep the runtime they
    /// started with.
    pub(crate) fn reload(&self, builder: ProxyBuilder) -> Result<(), crate::ConfigError> {
        let builder = super::super::proxy::discover(builder, &*self.observer);
        self.change(|_| Ok(Some(builder)))
    }

    /// One live change: `f` gets the current configuration and gives the one
    /// to run, or `None` for no change. No other change runs in between.
    pub(crate) fn change(
        &self,
        f: impl FnOnce(ProxyBuilder) -> Result<Option<ProxyBuilder>, crate::ConfigError>,
    ) -> Result<(), crate::ConfigError> {
        let held = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(builder) = f(self.builder())? else {
            return Ok(());
        };
        let (next, drained) = self.swap(builder)?;
        drop(held);
        for (pool, t) in drained {
            next.report(pool, t);
        }
        Ok(())
    }

    /// Runs `builder` in place of the current configuration; the caller holds
    /// `changes`. Returns what it runs and the drains to report.
    fn swap(&self, builder: ProxyBuilder) -> Result<(Arc<Runtime>, Drains), crate::ConfigError> {
        let config = builder.clone().config()?;
        let old = self.runtime();
        let mut next = Runtime::new(
            config,
            self.connector.as_ref(),
            Arc::clone(&self.observer),
            Arc::clone(&self.counters),
            Some(&old),
            self.listener.get().copied(),
        )?;
        next.adopt_removed(&old);
        next.apply_caps();
        let next = Arc::new(next);
        // A drain lasts while the endpoint is configured: one the new
        // configuration no longer has is forgotten, so adding it back later
        // starts it fresh (D-082).
        let mut drains = Drains::new();
        self.drained
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(pool, addr)| match mark_drained(&next, pool, addr) {
                Some(t) => {
                    drains.extend(t);
                    true
                }
                None => false,
            });
        *self.builder.lock().unwrap_or_else(PoisonError::into_inner) = builder;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&next);
        Ok((next, drains))
    }

    /// True when any pool has a discovery source, checked without copying
    /// the configuration.
    pub(crate) fn discovers(&self) -> bool {
        self.builder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .discovers()
    }

    /// A copy of the current builder.
    pub(crate) fn builder(&self) -> ProxyBuilder {
        self.builder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Marks an endpoint draining now and after later reloads.
    pub(crate) fn drain(&self, pool: &str, addr: &EndpointAddr) -> bool {
        let held = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let rt = self.runtime();
        let Some(changed) = mark_drained(&rt, pool, addr) else {
            return false;
        };
        self.drained
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((pool.into(), addr.clone()));
        drop(held);
        if let Some((pool, t)) = changed {
            rt.report(pool, t);
        }
        true
    }

    /// Ends a drain. `false` when there is no such endpoint or it was not
    /// draining.
    pub(crate) fn restore(&self, pool: &str, addr: &EndpointAddr) -> bool {
        let held = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let rt = self.runtime();
        let Some((p, id)) = rt.find(pool, addr) else {
            return false;
        };
        let Some(t) = rt.pools[p].health.restore(id) else {
            return false;
        };
        self.drained
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(name, a)| !(**name == *pool && a == addr));
        if let Some(c) = rt.pools[p].conns.get(id.index()) {
            c.restore();
        }
        rt.pools[p].balancer.restore(id);
        rt.apply(p, t);
        drop(held);
        rt.report(p, t);
        true
    }

    /// What is left on an endpoint. `last` remembers where it was found, so
    /// that one removed while a caller waits is still followed to its end.
    pub(crate) fn drained(
        &self,
        pool: &str,
        addr: &EndpointAddr,
        last: &mut Option<(Arc<Runtime>, usize, EndpointId)>,
    ) -> Drained {
        let rt = self.runtime();
        if let Some((p, id)) = rt.find(pool, addr) {
            *last = Some((rt, p, id));
        }
        let Some((rt, p, id)) = last else {
            return Drained::Unknown(DrainUnknown::NoSuchEndpoint);
        };
        match rt.pools[*p].balancer.drained(*id) {
            Some((0, 0)) => Drained::Empty {
                attempts: rt.pools[*p].balancer.attempts(*id),
            },
            Some((requests, websockets)) => Drained::Left {
                requests,
                websockets,
            },
            None => Drained::Unknown(DrainUnknown::NotDraining),
        }
    }

    pub(crate) fn listening(&self) -> Listening {
        *self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(not(feature = "serve"), allow(dead_code))]
    pub(crate) fn set_listening(&self, to: Listening) {
        *self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = to;
    }

    /// Re-applies the listener address to the current runtime (after
    /// `Proxy::serve` binds).
    #[cfg_attr(not(feature = "serve"), allow(dead_code))]
    pub(crate) fn set_listener(&self, addr: SocketAddr) {
        let _ = self.listener.set(addr);
        let _ = self.change(|current| Ok(Some(current)));
    }
}

/// Endpoints that began to drain, by pool.
type Drains = Vec<(usize, Transition)>;

/// Drains the endpoint `addr` of `pool`, without telling the observer. `None`
/// when `rt` has no such endpoint, `Some(None)` when it drained already.
fn mark_drained(
    rt: &Runtime,
    pool: &str,
    addr: &EndpointAddr,
) -> Option<Option<(usize, Transition)>> {
    let (p, id) = rt.find(pool, addr)?;
    // The gate closes before the count can be asked for.
    rt.pools[p].balancer.drain(id);
    let began = rt.pools[p].health.drain(id).map(|t| (p, t));
    if let Some((p, t)) = began {
        rt.apply(p, t);
    }
    if let Some(c) = rt.pools[p].conns.get(id.index()) {
        c.drain();
    }
    Some(began)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::observe::NoObserver;
    use crate::{HealthCheck, Pool};

    fn runtime(pool: Pool) -> Runtime {
        let config = ProxyBuilder::new().pool("app", pool).config();
        Runtime::new(
            config.expect("config"),
            None,
            Arc::new(NoObserver),
            Arc::default(),
            None,
            None,
        )
        .expect("runtime")
    }

    /// With active checks a server that came back takes traffic only once it
    /// passed them: the slow start begins then.
    #[test]
    fn test_slow_start_begins_with_the_traffic() {
        let slow = Duration::from_millis(20);
        let pool = Pool::new(["10.0.0.1:80", "10.0.0.2:80"]).slow_start(slow);
        let rt = runtime(pool.health(HealthCheck::tcp().rise(1)));
        let id = EndpointId(0);
        let p = &rt.pools[0];
        let passes = || {
            let t = p.health.check_result(id, true, rt.tick());
            rt.changed(0, t.expect("healthy"));
        };
        // Configured from the start: no slow start.
        passes();
        assert_eq!(p.balancer.ramp(id), 100);
        rt.changed(0, p.health.drain(id).expect("drains"));
        rt.changed(0, p.health.restore(id).expect("back"));
        // The checks take longer than the slow start.
        std::thread::sleep(slow);
        let _ = p.balancer.update_ramps(rt.tick(), slow);
        passes();
        assert_eq!(p.balancer.ramp(id), 10);
    }
}
