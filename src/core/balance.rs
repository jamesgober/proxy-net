//! Balancing: which endpoint of a pool takes the next request.
//!
//! Picks read atomics only. The eligible set (healthy endpoints of the lowest
//! tier that has one, or every endpoint under the panic threshold) is
//! recomputed by [`Balancer::refresh`] after a health change, not per pick.

use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::sync::Arc;
#[cfg(feature = "client")]
use alloc::sync::Weak;
use alloc::vec::Vec;

use super::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, update_u32, update_u64};
use super::hash::{hash_key, mix};
use super::health::{EndpointId, HealthTable};
use super::tick::Tick;
use crate::pool::{Balance, PoolConfig};

/// The longest round-robin schedule; larger weight sums are scaled down.
const MAX_SCHEDULE: u64 = 65_536;
/// The smallest Maglev table.
const MIN_TABLE: usize = 65_537;
/// Keys of the Maglev permutation: fixed, so every node builds the same table.
const OFFSET_KEY: [u64; 2] = [0x7072_6f78_792d_6e65, 0x742d_6f66_6673_6574];
const SKIP_KEY: [u64; 2] = [0x7072_6f78_792d_6e65, 0x742d_736b_6970_2d31];
/// The key for request hash keys (header, cookie, path, client address).
const REQUEST_KEY: [u64; 2] = [0, 0];

/// What is measured on an endpoint. Shared with the balancer that replaces
/// this one in a live change, so the requests still running on the old
/// configuration stay counted.
#[derive(Default)]
pub(crate) struct Load {
    /// Requests and open WebSockets in the low half; above them `CLOSED`
    /// while the endpoint drains. One word, so a request is counted and the
    /// drain seen in one step. Shared, so a request on an older configuration
    /// sees the drain too.
    word: AtomicU64,
    /// The WebSockets among them.
    websockets: AtomicU32,
    /// Time to the response head in nanoseconds (EWMA with a weight of 1/8).
    ewma: AtomicU64,
    /// The share of answers that are server errors, out of `ERROR_ONE` (EWMA
    /// with a weight of 1/32).
    errors: AtomicU32,
    /// The share is far above the best endpoint's.
    failing: AtomicBool,
    /// Good answers still owed (`OWED`), 0 when proven; `BUSY` while one
    /// request has the single place; above them a count of the marks.
    proof: AtomicU32,
    /// When a pick first saw it unproven with the place free (`Tick`
    /// nanoseconds), 0 for not yet.
    unproven_since: AtomicU64,
    /// How the attempts on it ended.
    #[cfg(feature = "client")]
    pub(crate) attempts: crate::core::account::AttemptCounts,
}

/// The name under which the running state keeps a count.
#[cfg(feature = "client")]
pub(crate) type LoadCount = Load;

/// Set in `Load::word` while the endpoint drains.
const CLOSED: u64 = 1 << 32;

/// The good answers an unproven endpoint owes, in the low bits of
/// `Load::proof`.
const OWED: u32 = 5;
const OWED_MASK: u32 = 0xff;
/// Set in `Load::proof` while a request has the single place.
const BUSY: u32 = 1 << 8;
/// One mark in `Load::proof`.
const MARK: u32 = 1 << 9;
/// An endpoint that got no repeatable request for this long counts as proven:
/// a pool of uploads only would never prove it.
const PROOF_WAIT: core::time::Duration = core::time::Duration::from_secs(10);

impl Load {
    /// Requests and open WebSockets.
    fn active(&self) -> u32 {
        self.word.load(Ordering::Acquire) as u32
    }

    fn closed(&self) -> bool {
        self.word.load(Ordering::Acquire) & CLOSED != 0
    }

    /// Counts one more, or refuses when the endpoint drains.
    fn enter(&self) -> bool {
        if self.word.fetch_add(1, Ordering::AcqRel) & CLOSED == 0 {
            return true;
        }
        self.leave();
        false
    }

    fn leave(&self) {
        let _ = update_u64(&self.word, |w| (w as u32 > 0).then(|| w - 1));
    }

    fn open(&self) {
        let _ = self.word.fetch_and(!CLOSED, Ordering::AcqRel);
    }

    fn proven(&self) -> bool {
        self.proof.load(Ordering::Acquire) & OWED_MASK == 0
    }

    /// It owes `OWED` good answers from now on.
    fn distrust(&self) {
        self.unproven_since.store(0, Ordering::Release);
        let _ = update_u32(&self.proof, |p| {
            Some((p & !OWED_MASK).wrapping_add(MARK) | OWED)
        });
    }

    /// One good answer.
    fn proved(&self) {
        if self.proven() {
            return;
        }
        let _ = update_u32(&self.proof, |p| (p & OWED_MASK > 0).then(|| p - 1));
    }

    /// Unproven at `now`; ends it when nothing came for `PROOF_WAIT`.
    fn unproven_at(&self, now: &dyn Fn() -> Tick) -> bool {
        let p = self.proof.load(Ordering::Acquire);
        if p & OWED_MASK == 0 {
            return false;
        }
        if p & BUSY != 0 {
            return true;
        }
        let now = now();
        match self.unproven_since.load(Ordering::Acquire) {
            0 => self.unproven_since.store(now.0.max(1), Ordering::Release),
            since if now.since(Tick(since)) >= PROOF_WAIT => {
                // Any change since `p` was read keeps it unproven.
                return self
                    .proof
                    .compare_exchange(p, p & !OWED_MASK, Ordering::AcqRel, Ordering::Acquire)
                    .is_err();
            }
            _ => {}
        }
        true
    }

    /// It has not given a good answer yet, and the single place is taken.
    fn full(&self) -> bool {
        let p = self.proof.load(Ordering::Acquire);
        p & OWED_MASK == OWED && p & BUSY != 0
    }

    /// Requests and WebSockets while the endpoint drains.
    fn left(&self) -> Option<(u32, u32)> {
        let word = self.word.load(Ordering::Acquire);
        let active = word as u32;
        let websockets = self.websockets.load(Ordering::Acquire).min(active);
        (word & CLOSED != 0).then_some((active - websockets, websockets))
    }
}

/// The single place on an endpoint that has not given a good answer yet;
/// dropping it gives the place back.
pub struct Trial {
    load: Arc<Load>,
}

impl core::fmt::Debug for Trial {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Trial").finish_non_exhaustive()
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        // In this order: whoever sees the place free starts the wait anew.
        self.load.unproven_since.store(0, Ordering::Release);
        let _ = self.load.proof.fetch_and(!BUSY, Ordering::AcqRel);
    }
}

/// An endpoint chosen and counted by [`Balancer::choose`].
#[non_exhaustive]
#[derive(Debug)]
pub struct Choice {
    /// The endpoint. Call [`Balancer::finished`] when the attempt ends.
    pub endpoint: EndpointId,
    /// The endpoint is unproven and others are not: when it answers 500 to
    /// 599, a repeatable request may go to one of those instead
    /// ([`Balancer::choose_proven`]).
    pub unproven: bool,
    /// The place on an endpoint that takes one request at a time. Drop it
    /// when the response head arrived or the attempt ended.
    pub trial: Option<Trial>,
}

/// One WebSocket in an endpoint's count; dropping it gives the place back.
#[cfg(feature = "ws")]
pub(crate) struct WebSocketHold {
    load: Arc<Load>,
    total: Arc<AtomicU64>,
}

#[cfg(feature = "ws")]
impl Drop for WebSocketHold {
    fn drop(&mut self) {
        let _ = update_u32(&self.load.websockets, |n| n.checked_sub(1));
        self.load.leave();
        let _ = update_u64(&self.total, |n| n.checked_sub(1));
    }
}

/// A share of server errors of one.
const ERROR_ONE: u32 = 1 << 20;
/// How far above the best endpoint's share counts as failing: a quarter of
/// all answers.
const ERROR_GAP: u32 = ERROR_ONE / 4;

struct Member {
    weight: u64,
    tier: u8,
    load: Arc<Load>,
    eligible: AtomicBool,
    /// Share of the weight in percent (slow start), 100 when ramped up.
    ramp: AtomicU32,
    /// When the ramp started (`Tick` nanoseconds), 0 when none runs.
    ramp_since: AtomicU64,
}

enum Policy {
    RoundRobin {
        schedule: Box<[u16]>,
    },
    LeastConnections,
    PowerOfTwo {
        prefix: Box<[u64]>,
    },
    ConsistentHash {
        table: Box<[u16]>,
        load_percent: u16,
    },
    Random {
        prefix: Box<[u64]>,
    },
    First,
}

/// Balancing state for one pool.
///
/// ```
/// use proxy_net::core::{Balancer, HealthTable};
/// use proxy_net::{Pool, ProxyBuilder};
///
/// let config = ProxyBuilder::new()
///     .pool("app", Pool::new(["10.0.0.1:80", "10.0.0.2:80", "10.0.0.3:80"]))
///     .config()?;
/// let pool = config.pool("app").expect("pool");
/// let health = HealthTable::new(pool);
/// let balancer = Balancer::new(pool);
/// balancer.refresh(&health);
/// let picks: Vec<u16> = (0..6).map(|_| balancer.pick(None, &[]).expect("pick").0).collect();
/// assert_eq!(picks, [0, 1, 2, 0, 1, 2]);
/// # Ok::<(), proxy_net::ConfigError>(())
/// ```
pub struct Balancer {
    members: Box<[Member]>,
    policy: Policy,
    counter: AtomicU64,
    seed: u64,
    /// Shared as `Load` is; it counts endpoints a live change removed until
    /// their last request ends.
    total_active: Arc<AtomicU64>,
    eligible_count: AtomicU32,
    panic_below: u32,
    request_key: [u64; 2],
    /// Counts marks and changes of the eligible set. Shared as `Load` is.
    marks: Arc<AtomicU64>,
    /// The value of `marks` at which no eligible endpoint was unproven.
    settled: AtomicU64,
    /// The unproven share of the pool, in percent, above which the rule for
    /// unproven endpoints steps aside.
    max_unproven: u32,
}

impl core::fmt::Debug for Balancer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Balancer")
            .field("endpoints", &self.members.len())
            .field("eligible", &self.eligible_count.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Weights divided by their greatest common divisor and, when their sum is
/// larger than `cap`, scaled down (each at least 1).
fn reduced_weights(weights: &[u64], cap: u64) -> Vec<u64> {
    let g = weights.iter().copied().fold(0, gcd).max(1);
    let mut w: Vec<u64> = weights.iter().map(|x| x / g).collect();
    let sum: u64 = w.iter().sum();
    if sum > cap {
        for x in &mut w {
            *x = (*x * cap / sum).max(1);
        }
    }
    w
}

/// A smooth weighted round-robin schedule: endpoint `i` appears `w[i]` times
/// per cycle, its appearances spread evenly (stride scheduling: the k-th
/// appearance of `i` is at virtual time (2k + 1) / (2 w[i]); ties go to the
/// lower index).
fn schedule(weights: &[u64]) -> Box<[u16]> {
    let w = reduced_weights(weights, MAX_SCHEDULE);
    let mut events: Vec<(u64, u64, u16)> = Vec::new();
    for (i, &wi) in w.iter().enumerate() {
        for k in 0..wi {
            events.push((2 * k + 1, wi, i as u16));
        }
    }
    // Compare (2a + 1) / w_a with (2b + 1) / w_b by cross-multiplying.
    events.sort_by(|a, b| (a.0 * b.1).cmp(&(b.0 * a.1)).then(a.2.cmp(&b.2)));
    events.into_iter().map(|e| e.2).collect()
}

fn prefix_sums(weights: &[u64]) -> Box<[u64]> {
    let mut sum = 0;
    weights
        .iter()
        .map(|w| {
            sum += w;
            sum
        })
        .collect()
}

fn is_prime(n: usize) -> bool {
    if n < 2 {
        return false;
    }
    let mut d = 2;
    while d * d <= n {
        if n % d == 0 {
            return false;
        }
        d += 1;
    }
    true
}

/// The Maglev lookup table (Eisenbud et al., NSDI 2016) for endpoints named
/// `names` with weights `weights`: each endpoint fills the slots of its own
/// permutation in turn, `weight` slots per round, until the table is full.
/// The turns go by name, so every node builds the same table whatever order
/// it lists the endpoints in.
fn maglev(names: &[Vec<u8>], weights: &[u64]) -> Box<[u16]> {
    let n = names.len();
    if n == 0 {
        return Box::new([]);
    }
    let mut m = (n * 100).max(MIN_TABLE);
    while !is_prime(m) {
        m += 1;
    }
    let w = reduced_weights(weights, (m / 2) as u64);
    let perms: Vec<(usize, usize)> = names
        .iter()
        .map(|name| {
            let offset = (hash_key(OFFSET_KEY, name) % m as u64) as usize;
            let skip = (hash_key(SKIP_KEY, name) % (m as u64 - 1)) as usize + 1;
            (offset, skip)
        })
        .collect();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|a, b| names[*a].cmp(&names[*b]));
    let mut next = alloc::vec![0usize; n];
    let mut table = alloc::vec![u16::MAX; m];
    let mut filled = 0;
    'fill: loop {
        for &i in &order {
            for _ in 0..w[i] {
                let (offset, skip) = perms[i];
                let mut c = (offset + next[i] * skip) % m;
                while table[c] != u16::MAX {
                    next[i] += 1;
                    c = (offset + next[i] * skip) % m;
                }
                table[c] = i as u16;
                next[i] += 1;
                filled += 1;
                if filled == m {
                    break 'fill;
                }
            }
        }
    }
    table.into_boxed_slice()
}

impl Balancer {
    /// Balancing state for `pool`, with nothing eligible until the first
    /// [`refresh`](Balancer::refresh). Request keys hash with the all-zero
    /// key; see [`with_key`](Balancer::with_key).
    pub fn new(pool: &PoolConfig) -> Balancer {
        Balancer::with_key(pool, [0; 16])
    }

    /// As [`new`](Balancer::new), hashing request keys with `key` (the
    /// configuration's `hash_key`). Every node must use the same key to send
    /// a request key to the same endpoint.
    pub fn with_key(pool: &PoolConfig, key: [u8; 16]) -> Balancer {
        let endpoints = pool.endpoints();
        let weights: Vec<u64> = endpoints
            .iter()
            .map(|e| u64::from(e.weight_value()))
            .collect();
        let members = endpoints
            .iter()
            .map(|e| Member {
                weight: u64::from(e.weight_value()),
                tier: e.tier_value(),
                load: Arc::default(),
                eligible: AtomicBool::new(false),
                ramp: AtomicU32::new(100),
                ramp_since: AtomicU64::new(0),
            })
            .collect();
        let policy = match pool.balance() {
            Balance::LeastConnections => Policy::LeastConnections,
            Balance::PowerOfTwo => Policy::PowerOfTwo {
                prefix: prefix_sums(&weights),
            },
            Balance::ConsistentHash { load_percent, .. } => {
                let names: Vec<Vec<u8>> = endpoints
                    .iter()
                    .map(|e| e.addr().to_string().into_bytes())
                    .collect();
                Policy::ConsistentHash {
                    table: maglev(&names, &weights),
                    load_percent: *load_percent,
                }
            }
            Balance::Random => Policy::Random {
                prefix: prefix_sums(&weights),
            },
            Balance::First => Policy::First,
            _ => Policy::RoundRobin {
                schedule: schedule(&weights),
            },
        };
        Balancer {
            members,
            policy,
            counter: AtomicU64::new(0),
            seed: hash_key([1, 2], pool.name().as_bytes()),
            total_active: Arc::default(),
            eligible_count: AtomicU32::new(0),
            panic_below: u32::from(pool.outlier().panic_below_value()),
            marks: Arc::new(AtomicU64::new(1)),
            settled: AtomicU64::new(0),
            max_unproven: u32::from(pool.outlier().max_unproven_value()),
            request_key: [
                u64::from_le_bytes([
                    key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7],
                ]),
                u64::from_le_bytes([
                    key[8], key[9], key[10], key[11], key[12], key[13], key[14], key[15],
                ]),
            ],
        }
    }

    /// The hash of a request key (a header value, a cookie, the path, or the
    /// client address as text), for [`pick`](Balancer::pick).
    ///
    /// ```
    /// use proxy_net::core::Balancer;
    /// assert_eq!(Balancer::key(b"session-1"), Balancer::key(b"session-1"));
    /// assert_ne!(Balancer::key(b"session-1"), Balancer::key(b"session-2"));
    /// ```
    pub fn key(bytes: &[u8]) -> u64 {
        hash_key(REQUEST_KEY, bytes)
    }

    /// The hash of a request key with this balancer's key (equal to
    /// [`key`](Balancer::key) under the default all-zero key).
    ///
    /// ```
    /// use proxy_net::core::Balancer;
    /// use proxy_net::{Pool, ProxyBuilder};
    /// let config = ProxyBuilder::new().pool("p", Pool::new(["10.0.0.1:80"])).config()?;
    /// let pool = config.pool("p").expect("pool");
    /// assert_eq!(Balancer::new(pool).hash(b"k"), Balancer::key(b"k"));
    /// assert_ne!(Balancer::with_key(pool, [7; 16]).hash(b"k"), Balancer::key(b"k"));
    /// # Ok::<(), proxy_net::ConfigError>(())
    /// ```
    pub fn hash(&self, bytes: &[u8]) -> u64 {
        hash_key(self.request_key, bytes)
    }

    /// Recomputes the eligible set from `health`: the healthy endpoints of the
    /// lowest tier that has one. When the healthy share of the pool is below
    /// the panic threshold, every endpoint that is not draining in the lowest
    /// tier present is eligible instead, so a mostly failed pool degrades
    /// rather than refusing everything. Returns the number eligible.
    pub fn refresh(&self, health: &HealthTable) -> usize {
        let n = self.members.len();
        let id = |i: usize| EndpointId(i as u16);
        let healthy: Vec<bool> = (0..n).map(|i| health.is_healthy(id(i))).collect();
        let live = (0..n).filter(|&i| !health.is_draining(id(i))).count();
        let healthy_count = healthy.iter().filter(|h| **h).count();
        let panic =
            live > 0 && (healthy_count as u64) * 100 < u64::from(self.panic_below) * live as u64;
        let mut eligible = alloc::vec![false; n];
        if panic {
            let tier = (0..n)
                .filter(|&i| !health.is_draining(id(i)))
                .map(|i| self.members[i].tier)
                .min();
            for (i, (e, m)) in eligible.iter_mut().zip(self.members.iter()).enumerate() {
                *e = Some(m.tier) == tier && !health.is_draining(id(i));
            }
        } else if let Some(tier) = (0..n)
            .filter(|&i| healthy[i])
            .map(|i| self.members[i].tier)
            .min()
        {
            for ((e, m), h) in eligible.iter_mut().zip(self.members.iter()).zip(&healthy) {
                *e = *h && m.tier == tier;
            }
        }
        let mut count = 0;
        for (m, e) in self.members.iter().zip(&eligible) {
            m.eligible.store(*e, Ordering::Release);
            count += usize::from(*e);
        }
        self.eligible_count
            .store(u32::try_from(count).unwrap_or(u32::MAX), Ordering::Release);
        let _ = self.marks.fetch_add(1, Ordering::AcqRel);
        count
    }

    /// True when endpoint `id` may be picked now.
    pub fn is_eligible(&self, id: EndpointId) -> bool {
        self.members
            .get(id.index())
            .is_some_and(|m| m.eligible.load(Ordering::Acquire))
    }

    /// Picks an endpoint, avoiding those in `exclude` (the ones a retry
    /// already tried) when another is eligible. `key` is the request's hash
    /// key for consistent hashing ([`key`](Balancer::key)); without one, a
    /// consistent-hash pool balances round robin. `None` when nothing is
    /// eligible.
    pub fn pick(&self, key: Option<u64>, exclude: &[EndpointId]) -> Option<EndpointId> {
        if self.eligible_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.pick_with(key, &|i| self.usable(i, exclude))
            .or_else(|| self.pick_with(key, &|i| self.usable(i, &[])))
    }

    /// Picks an endpoint for a request and counts it, as
    /// [`pick`](Balancer::pick) and [`try_start`](Balancer::try_start) do,
    /// and spares unproven endpoints what cannot be sent again.
    ///
    /// An endpoint is unproven from a [`distrust`](Balancer::distrust) until
    /// it gave five answers below 500 ([`answered`](Balancer::answered)).
    /// A request that is not `repeatable` (idempotent, with its whole body
    /// held), and a retry, go to proven endpoints. Until its first good
    /// answer an unproven endpoint gets one request at a time. The rule steps
    /// aside when no proven endpoint is left, when more of the pool than
    /// `Outlier::max_unproven` is unproven, and for an endpoint that got no
    /// repeatable request for 10 seconds. `now` is called only while an
    /// endpoint is unproven.
    ///
    /// ```
    /// use proxy_net::core::{Balancer, EndpointId, HealthTable, Tick};
    /// use proxy_net::{Pool, ProxyBuilder};
    /// let pool = Pool::new(["10.0.0.1:80", "10.0.0.2:80"]);
    /// let config = ProxyBuilder::new().pool("app", pool).config()?;
    /// let pool = config.pool("app").expect("pool");
    /// let balancer = Balancer::new(pool);
    /// balancer.refresh(&HealthTable::new(pool));
    /// balancer.distrust(EndpointId(0));
    /// // Uploads go to the other one.
    /// for _ in 0..4 {
    ///     let c = balancer.choose(None, &[], false, || Tick(1)).expect("choice");
    ///     assert_eq!(c.endpoint, EndpointId(1));
    /// }
    /// // One repeatable request at a time tries it.
    /// let tries: Vec<_> = (0..4)
    ///     .filter_map(|_| balancer.choose(None, &[], true, || Tick(1)))
    ///     .filter(|c| c.trial.is_some())
    ///     .collect();
    /// assert_eq!(tries.len(), 1);
    /// # Ok::<(), proxy_net::ConfigError>(())
    /// ```
    pub fn choose(
        &self,
        key: Option<u64>,
        tried: &[EndpointId],
        repeatable: bool,
        now: impl Fn() -> Tick,
    ) -> Option<Choice> {
        let start = |id| self.try_start(id).then_some(());
        self.choose_with(key, tried, repeatable, &now, &start)
            .map(|(choice, ())| choice)
    }

    /// As [`choose`](Self::choose) for a WebSocket, which cannot be repeated.
    #[cfg(feature = "ws")]
    pub(crate) fn choose_websocket(
        &self,
        now: impl Fn() -> Tick,
    ) -> Option<(EndpointId, WebSocketHold)> {
        self.choose_with(None, &[], false, &now, &|id| self.hold_websocket(id))
            .map(|(choice, hold)| (choice.endpoint, hold))
    }

    fn choose_with<T>(
        &self,
        key: Option<u64>,
        tried: &[EndpointId],
        repeatable: bool,
        now: &dyn Fn() -> Tick,
        start: &dyn Fn(EndpointId) -> Option<T>,
    ) -> Option<(Choice, T)> {
        loop {
            let ruled = self.spares_unproven(now);
            let id = if ruled {
                let proven = |i: usize| self.members[i].load.proven();
                let open = |i: usize| proven(i) || repeatable && !self.members[i].load.full();
                let first: &dyn Fn(usize) -> bool = if tried.is_empty() { &open } else { &proven };
                self.pick_with(key, &|i| self.usable(i, tried) && first(i))
                    .or_else(|| self.pick_with(key, &|i| self.usable(i, tried) && open(i)))
                    .or_else(|| self.pick_with(key, &|i| self.usable(i, &[]) && proven(i)))
            } else {
                None
            }
            .or_else(|| self.pick(key, tried))?;
            let load = &self.members[id.index()].load;
            let mut trial = None;
            let unproven = ruled && !load.proven();
            if unproven {
                match update_u32(&load.proof, |p| {
                    (p & OWED_MASK == OWED && p & BUSY == 0).then_some(p | BUSY)
                }) {
                    Ok(_) => {
                        trial = Some(Trial {
                            load: Arc::clone(load),
                        });
                    }
                    // Another request took the place: pick again.
                    Err(p) if p & OWED_MASK == OWED => continue,
                    Err(_) => {}
                }
            }
            // A pick that lost against a drain is made again.
            if let Some(started) = start(id) {
                let choice = Choice {
                    endpoint: id,
                    unproven,
                    trial,
                };
                return Some((choice, started));
            }
        }
    }

    /// Picks a proven endpoint not in `tried` and counts it; `None` when
    /// there is none.
    pub fn choose_proven(&self, key: Option<u64>, tried: &[EndpointId]) -> Option<EndpointId> {
        loop {
            let ok = |i: usize| self.usable(i, tried) && self.members[i].load.proven();
            let id = self.pick_with(key, &ok)?;
            if self.try_start(id) {
                return Some(id);
            }
        }
    }

    /// True while some eligible endpoint is unproven and the rule for those
    /// applies. Two loads when none is.
    fn spares_unproven(&self, now: &dyn Fn() -> Tick) -> bool {
        // Read before the endpoints: a mark made meanwhile is seen next time.
        let marks = self.marks.load(Ordering::Acquire);
        if self.settled.load(Ordering::Acquire) == marks {
            return false;
        }
        let (mut eligible, mut unproven, mut left) = (0u64, 0u64, false);
        for m in &self.members {
            if !m.eligible.load(Ordering::Acquire) {
                continue;
            }
            eligible += 1;
            if m.load.unproven_at(now) {
                unproven += 1;
            } else {
                left |= !m.load.closed();
            }
        }
        if unproven == 0 {
            self.settled.store(marks, Ordering::Release);
        }
        unproven > 0 && left && unproven * 100 <= u64::from(self.max_unproven) * eligible
    }

    /// Makes `id` unproven: it was added or came back, or it failed. See
    /// [`choose`](Balancer::choose).
    pub fn distrust(&self, id: EndpointId) {
        if let Some(m) = self.members.get(id.index()) {
            m.load.distrust();
            let _ = self.marks.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// True until `id` gave the good answers it owes since a
    /// [`distrust`](Balancer::distrust).
    pub fn is_unproven(&self, id: EndpointId) -> bool {
        self.members
            .get(id.index())
            .is_some_and(|m| !m.load.proven())
    }

    fn usable(&self, i: usize, exclude: &[EndpointId]) -> bool {
        self.members[i].eligible.load(Ordering::Acquire)
            && !self.members[i].load.closed()
            && !exclude.iter().any(|e| e.index() == i)
    }

    /// True when a ramping endpoint takes this turn (it takes `ramp` percent
    /// of them).
    fn ramp_admits(&self, i: usize) -> bool {
        let ramp = self.members[i].ramp.load(Ordering::Relaxed);
        ramp >= 100 || (mix(self.seed ^ self.next()) % 100) < u64::from(ramp)
    }

    /// Starts a slow-start ramp for `id` at `now`: it takes a tenth of its
    /// share, growing as [`update_ramps`](Balancer::update_ramps) runs.
    pub fn start_ramp(&self, id: EndpointId, now: Tick) {
        if let Some(m) = self.members.get(id.index()) {
            m.ramp.store(10, Ordering::Release);
            m.ramp_since.store(now.0.max(1), Ordering::Release);
        }
    }

    /// Moves every running ramp forward to `now` over `over`: from 10 to 100
    /// percent, linearly. Returns true while any ramp is still running.
    pub fn update_ramps(&self, now: Tick, over: core::time::Duration) -> bool {
        let span = u64::try_from(over.as_nanos()).unwrap_or(u64::MAX).max(1);
        let mut running = false;
        for m in self.members.iter() {
            let since = m.ramp_since.load(Ordering::Acquire);
            if since == 0 {
                continue;
            }
            let elapsed = now.0.saturating_sub(since);
            if elapsed >= span {
                m.ramp.store(100, Ordering::Release);
                m.ramp_since.store(0, Ordering::Release);
            } else {
                let pct = 10 + (90 * u128::from(elapsed) / u128::from(span)) as u32;
                m.ramp.store(pct.min(100), Ordering::Release);
                running = true;
            }
        }
        running
    }

    /// Continues the pool of `old` in a live change: its total of active
    /// requests, and its place in the rotation.
    #[cfg(feature = "client")]
    pub(crate) fn adopt_pool(&mut self, old: &Balancer) {
        self.total_active = Arc::clone(&old.total_active);
        self.marks = Arc::clone(&old.marks);
        self.counter
            .store(old.counter.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Continues endpoint `from` of `old` as endpoint `id` in a live change:
    /// its active requests, its latency, and its ramp.
    #[cfg(feature = "client")]
    pub(crate) fn adopt(&mut self, id: EndpointId, old: &Balancer, from: EndpointId) {
        if let (Some(m), Some(o)) = (
            self.members.get_mut(id.index()),
            old.members.get(from.index()),
        ) {
            m.load = Arc::clone(&o.load);
            m.ramp
                .store(o.ramp.load(Ordering::Acquire), Ordering::Release);
            m.ramp_since
                .store(o.ramp_since.load(Ordering::Acquire), Ordering::Release);
        }
    }

    /// Begins an attempt at `id`.
    #[cfg(feature = "client")]
    pub(crate) fn attempt(&self, id: EndpointId) -> Option<crate::core::account::Attempt> {
        let m = self.members.get(id.index())?;
        Some(crate::core::account::Attempt::start(Arc::clone(&m.load)))
    }

    /// How the attempts at `id` ended.
    #[cfg(feature = "client")]
    pub(crate) fn attempts(&self, id: EndpointId) -> crate::core::account::Attempts {
        self.members
            .get(id.index())
            .map_or_else(Default::default, |m| m.load.attempts.snapshot())
    }

    /// The count of endpoint `id`, for [`adopt_count`](Self::adopt_count).
    #[cfg(feature = "client")]
    pub(crate) fn count_of(&self, id: EndpointId) -> Option<Weak<LoadCount>> {
        let m = self.members.get(id.index())?;
        Some(Arc::downgrade(&m.load))
    }

    /// Continues a count for endpoint `id`, which a change removed and this
    /// one adds again: requests from before the removal may still run there.
    /// Everything else about it starts fresh.
    #[cfg(feature = "client")]
    pub(crate) fn adopt_count(&mut self, id: EndpointId, count: &Weak<LoadCount>) {
        let (Some(m), Some(load)) = (self.members.get_mut(id.index()), count.upgrade()) else {
            return;
        };
        load.ewma.store(0, Ordering::Relaxed);
        load.errors.store(0, Ordering::Relaxed);
        load.failing.store(false, Ordering::Relaxed);
        load.open();
        m.load = load;
    }

    /// The slow-start share of `id`, in percent.
    pub fn ramp(&self, id: EndpointId) -> u32 {
        self.members
            .get(id.index())
            .map_or(100, |m| m.ramp.load(Ordering::Acquire))
    }

    fn next(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::Relaxed)
    }

    fn pick_with(&self, key: Option<u64>, ok: &dyn Fn(usize) -> bool) -> Option<EndpointId> {
        let n = self.members.len();
        let id = |i: usize| Some(EndpointId(i as u16));
        match &self.policy {
            Policy::RoundRobin { schedule } => self.round_robin(schedule, ok),
            Policy::LeastConnections => {
                let start = (self.next() % n as u64) as usize;
                let least = |ok: &dyn Fn(usize) -> bool| {
                    let mut best: Option<usize> = None;
                    for k in 0..n {
                        let i = (start + k) % n;
                        if !ok(i) {
                            continue;
                        }
                        best = match best {
                            Some(b) if !self.fewer(i, b) => Some(b),
                            _ => Some(i),
                        };
                    }
                    best
                };
                least(&|i| ok(i) && self.fair_turn(i))
                    .or_else(|| least(ok))
                    .and_then(id)
            }
            Policy::PowerOfTwo { prefix } => {
                let r = mix(self.seed ^ self.next());
                let a = weighted(prefix, r);
                let b = weighted(prefix, mix(r));
                match (ok(a), ok(b)) {
                    (true, true) => {
                        let ma = &self.members[a];
                        let mb = &self.members[b];
                        // Sampled in two places, a failing endpoint would
                        // take twice its share: half of the mixed pairs go
                        // to the other one.
                        let failing = ma.load.failing.load(Ordering::Relaxed);
                        if failing != mb.load.failing.load(Ordering::Relaxed)
                            && mix(self.seed ^ self.next()) & 1 == 0
                        {
                            return id(if failing { b } else { a });
                        }
                        let (aa, ab) = (ma.load.active(), mb.load.active());
                        let pick_b = ab < aa
                            || (ab == aa
                                && mb.load.ewma.load(Ordering::Relaxed)
                                    < ma.load.ewma.load(Ordering::Relaxed));
                        id(if pick_b { b } else { a })
                    }
                    (true, false) => id(a),
                    (false, true) => id(b),
                    (false, false) => self.scan(r, ok),
                }
            }
            Policy::Random { prefix } => {
                let r = mix(self.seed ^ self.next());
                let a = weighted(prefix, r);
                if ok(a) { id(a) } else { self.scan(r, ok) }
            }
            Policy::First => (0..n).find(|&i| ok(i)).and_then(id),
            Policy::ConsistentHash {
                table,
                load_percent,
            } => match key {
                None => self.scan(self.next(), ok),
                Some(h) => self.consistent(table, *load_percent, h, ok),
            },
        }
    }

    /// True when `i` may compete for this turn. An endpoint that answers
    /// server errors finishes sooner than one that does the work, so it looks
    /// idle and would draw the pool's traffic; while it fails, it competes
    /// only for the turns its weight gives it.
    fn fair_turn(&self, i: usize) -> bool {
        if !self.members[i].load.failing.load(Ordering::Relaxed) {
            return true;
        }
        let total: u64 = self
            .members
            .iter()
            .filter(|m| m.eligible.load(Ordering::Relaxed))
            .map(|m| m.weight)
            .sum();
        mix(self.seed ^ self.next()) % total.max(1) < self.members[i].weight
    }

    /// Endpoint `id` answered with `status`. When its share of server errors
    /// (500 to 599) is at least 25 points above that of the best eligible
    /// endpoint, least connections and power of two choices give it at most
    /// the share of its weight, as round robin would (0.9.1).
    ///
    /// ```
    /// use proxy_net::core::{Balancer, EndpointId, HealthTable};
    /// use proxy_net::{Balance, Pool, ProxyBuilder};
    /// let pool = Pool::new(["10.0.0.1:80", "10.0.0.2:80"]).balance(Balance::LeastConnections);
    /// let config = ProxyBuilder::new().pool("app", pool).config()?;
    /// let pool = config.pool("app").expect("pool");
    /// let balancer = Balancer::new(pool);
    /// balancer.refresh(&HealthTable::new(pool));
    /// for _ in 0..20 {
    ///     balancer.answered(EndpointId(0), 500);
    ///     balancer.answered(EndpointId(1), 200);
    /// }
    /// assert!(balancer.is_failing(EndpointId(0)));
    /// # Ok::<(), proxy_net::ConfigError>(())
    /// ```
    pub fn answered(&self, id: EndpointId, status: u16) {
        let Some(m) = self.members.get(id.index()) else {
            return;
        };
        let error = (500..600).contains(&status);
        if !error {
            m.load.proved();
        } else if !m.load.proven() {
            // One more is not news to the pool: no new mark there.
            m.load.distrust();
        }
        if !error && m.load.errors.load(Ordering::Relaxed) == 0 {
            return;
        }
        let _ = update_u32(&m.load.errors, |e| {
            Some(if error {
                e + (ERROR_ONE - e) / 32
            } else if e < 1024 {
                0
            } else {
                e - e / 32
            })
        });
        let best = self
            .members
            .iter()
            .filter(|m| m.eligible.load(Ordering::Relaxed))
            .map(|m| m.load.errors.load(Ordering::Relaxed))
            .min()
            .unwrap_or(0);
        let share = m.load.errors.load(Ordering::Relaxed);
        m.load
            .failing
            .store(share >= best.saturating_add(ERROR_GAP), Ordering::Relaxed);
    }

    /// True while `id` answers far more server errors than the best endpoint
    /// of the pool; see [`answered`](Balancer::answered).
    pub fn is_failing(&self, id: EndpointId) -> bool {
        self.members
            .get(id.index())
            .is_some_and(|m| m.load.failing.load(Ordering::Relaxed))
    }

    /// True when `a` has fewer active requests for its weight (scaled by its
    /// slow-start share) than `b`.
    fn fewer(&self, a: usize, b: usize) -> bool {
        let (ma, mb) = (&self.members[a], &self.members[b]);
        let wa = ma.weight * u64::from(ma.ramp.load(Ordering::Relaxed));
        let wb = mb.weight * u64::from(mb.ramp.load(Ordering::Relaxed));
        u64::from(ma.load.active()) * wb < u64::from(mb.load.active()) * wa
    }

    fn round_robin(&self, schedule: &[u16], ok: &dyn Fn(usize) -> bool) -> Option<EndpointId> {
        let len = schedule.len() as u64;
        let start = self.next();
        let mut fallback = None;
        for k in 0..len {
            let i = usize::from(schedule[((start + k) % len) as usize]);
            if !ok(i) {
                continue;
            }
            if self.ramp_admits(i) {
                return Some(EndpointId(i as u16));
            }
            let _ = fallback.get_or_insert(i);
        }
        fallback.map(|i| EndpointId(i as u16))
    }

    /// The first usable endpoint from a position derived from `r`.
    fn scan(&self, r: u64, ok: &dyn Fn(usize) -> bool) -> Option<EndpointId> {
        let n = self.members.len();
        let start = (r % n as u64) as usize;
        (0..n)
            .map(|k| (start + k) % n)
            .find(|&i| ok(i))
            .map(|i| EndpointId(i as u16))
    }

    fn consistent(
        &self,
        table: &[u16],
        load_percent: u16,
        h: u64,
        ok: &dyn Fn(usize) -> bool,
    ) -> Option<EndpointId> {
        let m = table.len();
        let slot = (h % m as u64) as usize;
        let capacity = if load_percent == 0 {
            u64::MAX
        } else {
            // ceil(percent x (total + 1) / (100 x eligible)), Mirrokni et al.
            let eligible = u64::from(self.eligible_count.load(Ordering::Acquire)).max(1);
            let total = self.total_active.load(Ordering::Acquire) + 1;
            (u64::from(load_percent) * total).div_ceil(100 * eligible)
        };
        let mut fallback = None;
        for k in 0..m {
            let i = usize::from(table[(slot + k) % m]);
            if !ok(i) {
                continue;
            }
            if u64::from(self.members[i].load.active()) < capacity {
                return Some(EndpointId(i as u16));
            }
            let _ = fallback.get_or_insert(i);
        }
        fallback.map(|i| EndpointId(i as u16))
    }

    /// Counts an exchange on `id` unless the endpoint is draining. `false`
    /// means nothing was counted and nothing may be sent there: pick again.
    /// End it with [`finished`](Balancer::finished).
    ///
    /// ```
    /// use proxy_net::core::{Balancer, EndpointId};
    /// use proxy_net::{Pool, ProxyBuilder};
    /// let config = ProxyBuilder::new().pool("app", Pool::new(["10.0.0.1:80"])).config()?;
    /// let balancer = Balancer::new(config.pool("app").expect("pool"));
    /// let id = EndpointId(0);
    /// assert!(balancer.try_start(id));
    /// balancer.drain(id);
    /// assert!(!balancer.try_start(id));
    /// assert_eq!(balancer.drained(id), Some((1, 0)));
    /// balancer.finished(id, 0);
    /// assert_eq!(balancer.drained(id), Some((0, 0)));
    /// balancer.restore(id);
    /// assert_eq!(balancer.drained(id), None);
    /// # Ok::<(), proxy_net::ConfigError>(())
    /// ```
    pub fn try_start(&self, id: EndpointId) -> bool {
        let Some(m) = self.members.get(id.index()) else {
            return false;
        };
        if !m.load.enter() {
            return false;
        }
        let _ = self.total_active.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Counts a WebSocket on `id` until the returned value is dropped, unless
    /// the endpoint is draining.
    #[cfg(feature = "ws")]
    pub(crate) fn hold_websocket(&self, id: EndpointId) -> Option<WebSocketHold> {
        let m = self.members.get(id.index())?;
        if !m.load.enter() {
            return None;
        }
        let _ = self.total_active.fetch_add(1, Ordering::AcqRel);
        let _ = m.load.websockets.fetch_add(1, Ordering::AcqRel);
        Some(WebSocketHold {
            load: Arc::clone(&m.load),
            total: Arc::clone(&self.total_active),
        })
    }

    /// Stops new exchanges on `id`, in every balancer that shares its count.
    /// [`HealthTable::drain`] and a [`refresh`](Balancer::refresh) keep picks
    /// away from it; this also stops the ones already picked.
    pub fn drain(&self, id: EndpointId) {
        if let Some(m) = self.members.get(id.index()) {
            let _ = m.load.word.fetch_or(CLOSED, Ordering::AcqRel);
        }
    }

    /// Ends a [`drain`](Balancer::drain).
    pub fn restore(&self, id: EndpointId) {
        if let Some(m) = self.members.get(id.index()) {
            m.load.open();
        }
    }

    /// What is left on a draining endpoint: requests and WebSockets. Once
    /// both are 0 they stay 0 until a [`restore`](Balancer::restore). `None`
    /// when it is not draining, since the count could rise again.
    pub fn drained(&self, id: EndpointId) -> Option<(u32, u32)> {
        self.members.get(id.index())?.load.left()
    }

    /// Open WebSockets on `id`, which [`active`](Balancer::active) includes.
    pub fn websockets(&self, id: EndpointId) -> u32 {
        self.members
            .get(id.index())
            .map_or(0, |m| m.load.websockets.load(Ordering::Acquire))
    }

    /// An exchange started on `id`, draining or not; see
    /// [`try_start`](Balancer::try_start).
    pub fn started(&self, id: EndpointId) {
        if let Some(m) = self.members.get(id.index()) {
            let _ = m.load.word.fetch_add(1, Ordering::AcqRel);
            let _ = self.total_active.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// An exchange on `id` finished; `latency_ns` (time to the response head,
    /// or 0 when there was none) updates its latency estimate.
    pub fn finished(&self, id: EndpointId, latency_ns: u64) {
        if let Some(m) = self.members.get(id.index()) {
            m.load.leave();
            let _ = update_u64(&self.total_active, |a| a.checked_sub(1));
            if latency_ns > 0 {
                let _ = update_u64(&m.load.ewma, |old| {
                    Some(if old == 0 {
                        latency_ns
                    } else {
                        // old + (new - old) / 8, in signed arithmetic.
                        let delta = (latency_ns as i128 - old as i128) / 8;
                        (old as i128 + delta).clamp(0, u64::MAX as i128) as u64
                    })
                });
            }
        }
    }

    /// Active exchanges on `id`, open WebSockets included.
    pub fn active(&self, id: EndpointId) -> u32 {
        self.members.get(id.index()).map_or(0, |m| m.load.active())
    }

    /// The latency estimate of `id`, in nanoseconds (0 before any).
    pub fn latency(&self, id: EndpointId) -> u64 {
        self.members
            .get(id.index())
            .map_or(0, |m| m.load.ewma.load(Ordering::Acquire))
    }

    /// The number of eligible endpoints.
    pub fn eligible_count(&self) -> usize {
        self.eligible_count.load(Ordering::Acquire) as usize
    }
}

/// The index whose prefix-sum range holds `r % total`.
fn weighted(prefix: &[u64], r: u64) -> usize {
    let total = prefix.last().copied().unwrap_or(1).max(1);
    let x = r % total;
    prefix
        .partition_point(|&p| p <= x)
        .min(prefix.len().saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Outcome, Tick};
    use crate::{Endpoint, HashKey, Outlier, Pool, ProxyBuilder};

    fn pool_of(p: Pool) -> PoolConfig {
        ProxyBuilder::new()
            .pool("p", p)
            .config()
            .expect("config")
            .pool("p")
            .expect("pool")
            .clone()
    }

    fn addrs(n: usize) -> Vec<alloc::string::String> {
        (0..n)
            .map(|i| alloc::format!("10.0.{}.{}:80", i / 250, i % 250 + 1))
            .collect()
    }

    fn ready(p: &PoolConfig) -> (Balancer, HealthTable) {
        let b = Balancer::new(p);
        let h = HealthTable::new(p);
        let _ = b.refresh(&h);
        (b, h)
    }

    #[test]
    fn test_schedule_counts_and_spreads() {
        let s = schedule(&[5, 1, 1]);
        assert_eq!(s.len(), 7);
        assert_eq!(s.iter().filter(|&&i| i == 0).count(), 5);
        // Spread: across the cycle boundary too, the gap between two turns of
        // an endpoint is at most ceil(len / weight) + 1.
        for (e, w) in [(0u16, 5usize), (1, 1), (2, 1)] {
            let at: Vec<usize> = s
                .iter()
                .chain(s.iter())
                .enumerate()
                .filter(|(_, i)| **i == e)
                .map(|(p, _)| p)
                .collect();
            let gap = at.windows(2).map(|p| p[1] - p[0]).max().unwrap_or(0);
            assert!(gap <= s.len().div_ceil(w) + 1, "{e}: {s:?}");
        }
        assert_eq!(&*schedule(&[2, 2]), &[0, 1]);
        assert_eq!(schedule(&[1000; 100]).len(), 100);
    }

    #[test]
    fn test_slow_start_ramps_grow_the_share() {
        let p = pool_of(Pool::new(addrs(2)));
        let (b, _) = ready(&p);
        let new = EndpointId(0);
        let start = Tick(1_000);
        b.start_ramp(new, start);
        assert_eq!(b.ramp(new), 10);
        let share = |b: &Balancer| (0..2000).filter(|_| b.pick(None, &[]) == Some(new)).count();
        let early = share(&b);
        assert!(early > 0 && early < 400, "{early}");
        let over = core::time::Duration::from_secs(10);
        assert!(b.update_ramps(start.after(over / 2), over));
        assert_eq!(b.ramp(new), 55);
        assert!(!b.update_ramps(start.after(over), over));
        assert_eq!(b.ramp(new), 100);
        let late = share(&b);
        assert!((900..=1100).contains(&late), "{late}");
        // A finished ramp stays finished.
        assert!(!b.update_ramps(start.after(over * 2), over));
        assert_eq!(b.ramp(new), 100);
    }

    #[test]
    fn test_reduced_weights_scale() {
        assert_eq!(reduced_weights(&[4, 8], 100), [1, 2]);
        let w = reduced_weights(&[1000, 1], 10);
        assert_eq!(w, [9, 1]);
    }

    #[test]
    fn test_round_robin_weights() {
        let p = pool_of(
            Pool::new(Vec::<&str>::new())
                .endpoint(Endpoint::parse("10.0.0.1:80").expect("e").weight(3))
                .endpoint(Endpoint::parse("10.0.0.2:80").expect("e").weight(1)),
        );
        let (b, _) = ready(&p);
        let picks: Vec<u16> = (0..8).map(|_| b.pick(None, &[]).expect("pick").0).collect();
        assert_eq!(picks.iter().filter(|&&i| i == 0).count(), 6);
    }

    #[test]
    fn test_least_connections_and_counters() {
        let p = pool_of(Pool::new(addrs(3)).balance(Balance::LeastConnections));
        let (b, _) = ready(&p);
        b.started(EndpointId(0));
        b.started(EndpointId(1));
        assert_eq!(b.pick(None, &[]), Some(EndpointId(2)));
        b.started(EndpointId(2));
        b.started(EndpointId(2));
        let pick = b.pick(None, &[]).expect("pick");
        assert!(pick == EndpointId(0) || pick == EndpointId(1));
        assert_eq!(b.active(EndpointId(2)), 2);
        b.finished(EndpointId(2), 1_000);
        b.finished(EndpointId(2), 0);
        b.finished(EndpointId(2), 0);
        assert_eq!(b.active(EndpointId(2)), 0);
        assert_eq!(b.latency(EndpointId(2)), 1_000);
        b.finished(EndpointId(1), 9_000);
        assert_eq!(b.latency(EndpointId(1)), 9_000);
        b.finished(EndpointId(1), 1_000);
        assert_eq!(b.latency(EndpointId(1)), 8_000);
        assert_eq!(b.active(EndpointId(9)), 0);
        b.started(EndpointId(9));
        b.finished(EndpointId(9), 5);
    }

    /// A server that answers 500 at once beside three that work for 50 ms:
    /// its share of 1,000 requests a second over 20 s.
    fn failing_share(policy: Balance, all: bool) -> f64 {
        let p = pool_of(Pool::new(addrs(4)).balance(policy));
        let (b, _) = ready(&p);
        // (end, endpoint, status), in milliseconds.
        let mut running: Vec<(u64, EndpointId, u16)> = Vec::new();
        let mut got = [0u32; 4];
        for t in 0..20_000u64 {
            running.retain(|&(end, id, status)| {
                if end <= t {
                    b.answered(id, status);
                    b.finished(id, 1_000);
                }
                end > t
            });
            let id = b.pick(None, &[]).expect("pick");
            b.started(id);
            got[id.index()] += 1;
            let bad = all || id.0 == 0;
            running.push(if bad {
                (t + 1, id, 500)
            } else {
                (t + 50, id, 200)
            });
        }
        f64::from(got[0]) / 20_000.0
    }

    #[test]
    fn test_a_server_that_fails_fast_does_not_draw_the_traffic() {
        for policy in [Balance::LeastConnections, Balance::PowerOfTwo] {
            let share = failing_share(policy.clone(), false);
            // Its weight's share, and not starved: it has to show that it
            // works again.
            assert!((0.15..=0.27).contains(&share), "{policy:?}: {share}");
            // Errors everywhere say nothing about one endpoint.
            let share = failing_share(policy.clone(), true);
            assert!((0.2..=0.3).contains(&share), "{policy:?}: {share}");
        }
    }

    #[test]
    fn test_an_endpoint_that_works_again_stops_failing() {
        let p = pool_of(Pool::new(addrs(2)).balance(Balance::LeastConnections));
        let (b, _) = ready(&p);
        for _ in 0..200 {
            b.answered(EndpointId(0), 503);
        }
        assert!(b.is_failing(EndpointId(0)));
        // A retry that has no other endpoint left still gets it.
        for _ in 0..50 {
            assert_eq!(b.pick(None, &[EndpointId(1)]), Some(EndpointId(0)));
        }
        for _ in 0..50 {
            b.answered(EndpointId(0), 200);
        }
        assert!(!b.is_failing(EndpointId(0)));
        b.answered(EndpointId(9), 500);
        assert!(!b.is_failing(EndpointId(9)));
    }

    #[test]
    fn test_the_hash_table_does_not_depend_on_the_order_of_endpoints() {
        let names: Vec<Vec<u8>> = addrs(50).into_iter().map(|s| s.into_bytes()).collect();
        let weights: Vec<u64> = (0..50).map(|i| 1 + i % 3).collect();
        let a = maglev(&names, &weights);
        let (mut names_b, mut weights_b) = (names.clone(), weights);
        names_b.reverse();
        weights_b.reverse();
        let b = maglev(&names_b, &weights_b);
        let differ = a
            .iter()
            .zip(b.iter())
            .filter(|(x, y)| names[usize::from(**x)] != names_b[usize::from(**y)])
            .count();
        assert_eq!(differ, 0);
    }

    #[cfg(feature = "client")]
    #[test]
    fn test_a_live_change_keeps_the_load_of_endpoints_that_stay() {
        let old = pool_of(Pool::new(addrs(3)).balance(Balance::LeastConnections));
        let (a, _) = ready(&old);
        let kept = EndpointId(2);
        a.started(kept);
        a.started(EndpointId(0));
        a.finished(kept, 5_000);
        a.started(kept);
        let new = pool_of(Pool::new([addrs(3)[2].clone()]).balance(Balance::LeastConnections));
        let mut b = Balancer::new(&new);
        b.adopt_pool(&a);
        b.adopt(EndpointId(0), &a, kept);
        assert_eq!(b.active(EndpointId(0)), 1);
        assert_eq!(b.latency(EndpointId(0)), 5_000);
        // The request that started before the change ends on the old one.
        a.finished(kept, 0);
        a.finished(EndpointId(0), 0);
        assert_eq!(b.active(EndpointId(0)), 0);
        assert_eq!(b.total_active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_exclude_falls_back_to_the_only_endpoint() {
        let p = pool_of(Pool::new(addrs(2)));
        let (b, _) = ready(&p);
        for _ in 0..4 {
            assert_eq!(b.pick(None, &[EndpointId(0)]), Some(EndpointId(1)));
        }
        let one = pool_of(Pool::new(addrs(1)));
        let (b, _) = ready(&one);
        assert_eq!(b.pick(None, &[EndpointId(0)]), Some(EndpointId(0)));
    }

    #[test]
    fn test_tiers_and_panic_threshold() {
        let p = pool_of(
            Pool::new(addrs(2))
                .endpoint(Endpoint::parse("10.9.0.1:80").expect("e").tier(1))
                .outlier(
                    Outlier::default()
                        .consecutive_failures(1)
                        .max_ejected(100)
                        .panic_below(0),
                ),
        );
        let (b, h) = ready(&p);
        assert_eq!(b.eligible_count(), 2);
        assert!(!b.is_eligible(EndpointId(2)));
        for i in 0..2 {
            let _ = h.record(EndpointId(i), Outcome::Failure, Tick(0));
        }
        assert_eq!(b.refresh(&h), 1);
        assert_eq!(b.pick(None, &[]), Some(EndpointId(2)));
        let _ = h.record(EndpointId(2), Outcome::Failure, Tick(0));
        assert_eq!(b.refresh(&h), 0);
        assert_eq!(b.pick(None, &[]), None);
        // With the panic threshold on, a dead pool balances over tier 0.
        let p = pool_of(
            Pool::new(addrs(2))
                .outlier(Outlier::default().consecutive_failures(1).max_ejected(100)),
        );
        let (b, h) = ready(&p);
        for i in 0..2 {
            let _ = h.record(EndpointId(i), Outcome::Failure, Tick(0));
        }
        assert_eq!(b.refresh(&h), 2);
        assert!(b.pick(None, &[]).is_some());
    }

    #[test]
    fn test_power_of_two_prefers_less_loaded() {
        let p = pool_of(Pool::new(addrs(2)).balance(Balance::PowerOfTwo));
        let (b, _) = ready(&p);
        for _ in 0..10 {
            b.started(EndpointId(0));
        }
        let picks = (0..200)
            .filter(|_| b.pick(None, &[]) == Some(EndpointId(1)))
            .count();
        // Whenever both are sampled, 1 wins; it is picked far more often.
        assert!(picks > 120, "{picks}");
    }

    #[test]
    fn test_random_and_first() {
        let p = pool_of(Pool::new(addrs(3)).balance(Balance::Random));
        let (b, _) = ready(&p);
        let mut seen = [0usize; 3];
        for _ in 0..3000 {
            seen[b.pick(None, &[]).expect("pick").index()] += 1;
        }
        assert!(seen.iter().all(|&c| c > 800), "{seen:?}");
        let p = pool_of(Pool::new(addrs(3)).balance(Balance::First));
        let (b, _) = ready(&p);
        assert_eq!(b.pick(None, &[]), Some(EndpointId(0)));
        assert_eq!(b.pick(None, &[EndpointId(0)]), Some(EndpointId(1)));
    }

    #[test]
    fn test_consistent_hash_is_stable_and_bounded() {
        let p = pool_of(Pool::new(addrs(5)).balance(Balance::consistent_hash(HashKey::Path)));
        let (b, h) = ready(&p);
        let k = Balancer::key(b"/users/42");
        let first = b.pick(Some(k), &[]).expect("pick");
        for _ in 0..10 {
            assert_eq!(b.pick(Some(k), &[]), Some(first));
        }
        // The same configuration gives the same answer on another node.
        let (b2, _) = ready(&p);
        assert_eq!(b2.pick(Some(k), &[]), Some(first));
        // Without a key: round robin over the eligible set.
        assert!(b.pick(None, &[]).is_some());
        // Over the bound, the key moves on; under it, it stays.
        for _ in 0..50 {
            b.started(first);
        }
        assert_ne!(b.pick(Some(k), &[]), Some(first));
        let _ = h;
    }

    #[test]
    fn test_maglev_minimal_disruption() {
        // E-154: removing one of n endpoints moves about 1/n of the keys.
        let n = 10;
        let names: Vec<Vec<u8>> = addrs(n).into_iter().map(|s| s.into_bytes()).collect();
        let full = maglev(&names, &alloc::vec![1; n]);
        assert_eq!(full.len(), 65_537);
        let mut counts = alloc::vec![0usize; n];
        for &e in full.iter() {
            counts[usize::from(e)] += 1;
        }
        let even = full.len() / n;
        assert!(
            counts.iter().all(|&c| c.abs_diff(even) <= even / 50),
            "{counts:?}"
        );
        let fewer = maglev(&names[1..], &alloc::vec![1; n - 1]);
        let moved = full
            .iter()
            .zip(fewer.iter())
            .filter(|(a, b)| **a != 0 && usize::from(**a) != usize::from(**b) + 1)
            .count();
        // Maglev's bound is small; allow 1/n plus 10% of the table.
        assert!(moved < full.len() / 10, "{moved}");
        assert!(is_prime(65_537));
        assert!(!is_prime(1));
        assert!(!is_prime(65_536));
    }

    #[test]
    fn test_weighted_index() {
        let prefix = prefix_sums(&[1, 3]);
        assert_eq!(weighted(&prefix, 0), 0);
        assert_eq!(weighted(&prefix, 1), 1);
        assert_eq!(weighted(&prefix, 3), 1);
        assert_eq!(weighted(&prefix, 4), 0);
    }

    #[test]
    fn test_nothing_eligible_before_refresh() {
        let p = pool_of(Pool::new(addrs(2)));
        let b = Balancer::new(&p);
        assert_eq!(b.pick(None, &[]), None);
        assert!(alloc::format!("{b:?}").contains("Balancer"));
    }

    const S: u64 = 1_000_000_000;

    /// The endpoints that two requests in a row get at `at` seconds.
    fn both(b: &Balancer, repeatable: bool, at: u64) -> Vec<Choice> {
        (0..2)
            .map(|_| b.choose(None, &[], repeatable, || Tick(at * S)))
            .map(|c| c.expect("choice"))
            .collect()
    }

    #[test]
    fn test_an_unproven_endpoint_nobody_tries_counts_as_proven_after_ten_seconds() {
        let (b, _) = ready(&pool_of(Pool::new(addrs(2))));
        let back = EndpointId(0);
        b.distrust(back);
        // The wait starts with the first pick that sees it.
        for at in [100, 105, 109] {
            assert!(both(&b, false, at).iter().all(|c| c.endpoint != back));
        }
        assert!(both(&b, false, 110).iter().any(|c| c.endpoint == back));
        assert!(!b.is_unproven(back));
    }

    #[test]
    fn test_a_mark_is_seen_after_picks_that_found_all_proven() {
        let (b, _) = ready(&pool_of(Pool::new(addrs(2))));
        let _ = both(&b, false, 1);
        b.distrust(EndpointId(0));
        assert!(both(&b, false, 1).iter().all(|c| c.endpoint.0 == 1));
    }

    #[cfg(feature = "client")]
    #[test]
    fn test_a_mark_made_on_the_old_configuration_counts_on_the_new() {
        let p = pool_of(Pool::new(addrs(2)));
        let (old, h) = ready(&p);
        let mut new = Balancer::new(&p);
        new.adopt_pool(&old);
        for i in 0..2 {
            new.adopt(EndpointId(i), &old, EndpointId(i));
        }
        let _ = new.refresh(&h);
        let _ = both(&new, false, 1);
        // A request that was running across the change fails.
        old.distrust(EndpointId(0));
        assert!(both(&new, false, 1).iter().all(|c| c.endpoint.0 == 1));
    }

    #[test]
    fn test_a_repeatable_request_starts_the_ten_seconds_again() {
        let (b, _) = ready(&pool_of(Pool::new(addrs(2))));
        let back = EndpointId(0);
        b.distrust(back);
        let tried = both(&b, true, 100);
        assert_eq!(tried.iter().filter(|c| c.trial.is_some()).count(), 1);
        // While that one runs, however long it takes, the rule holds.
        for at in [111, 200] {
            assert!(both(&b, false, at).iter().all(|c| c.endpoint != back));
            assert!(both(&b, true, at).iter().all(|c| c.endpoint != back));
        }
        drop(tried);
        for at in [201, 210] {
            assert!(both(&b, false, at).iter().all(|c| c.endpoint != back));
        }
        assert!(both(&b, false, 211).iter().any(|c| c.endpoint == back));
    }

    #[test]
    fn test_an_error_starts_the_five_answers_again() {
        let (b, _) = ready(&pool_of(Pool::new(addrs(2))));
        let id = EndpointId(0);
        b.answered(id, 500);
        assert!(!b.is_unproven(id), "an error alone is the application's");
        b.distrust(id);
        for status in [200, 302, 404, 499, 500, 200, 200, 200, 200] {
            b.answered(id, status);
            assert!(b.is_unproven(id));
        }
        b.answered(id, 200);
        assert!(!b.is_unproven(id));
    }

    #[test]
    fn test_a_retry_goes_to_a_proven_endpoint_first() {
        let (b, _) = ready(&pool_of(Pool::new(addrs(3))));
        b.distrust(EndpointId(0));
        let next = |tried: &[EndpointId]| {
            let c = b.choose(None, tried, true, || Tick(1)).expect("choice");
            c.endpoint.0
        };
        for _ in 0..6 {
            assert_eq!(next(&[EndpointId(1)]), 2);
            // Then the one not tried yet, before one that was.
            assert_eq!(next(&[EndpointId(1), EndpointId(2)]), 0);
        }
        assert_eq!(b.choose_proven(None, &[EndpointId(1)]), Some(EndpointId(2)));
        let all = [EndpointId(1), EndpointId(2)];
        assert_eq!(b.choose_proven(None, &all), None);
    }

    #[test]
    fn test_every_policy_spares_an_unproven_endpoint() {
        let hash = Balance::ConsistentHash {
            key: HashKey::ClientAddress,
            load_percent: 0,
        };
        for policy in [
            Balance::RoundRobin,
            Balance::LeastConnections,
            Balance::PowerOfTwo,
            Balance::Random,
            Balance::First,
            hash,
        ] {
            let (b, _) = ready(&pool_of(Pool::new(addrs(4)).balance(policy.clone())));
            b.distrust(EndpointId(0));
            let mut places = Vec::new();
            for k in 0..200 {
                let upload = b.choose(Some(k * 7919), &[], false, || Tick(1));
                assert_ne!(upload.expect("choice").endpoint.0, 0, "{policy:?}");
                // Not in step with the uploads, or round robin gives the
                // reads the same turns each time.
                for _ in 0..k % 3 {
                    let read = b.choose(Some(k * 7919), &[], true, || Tick(1));
                    let read = read.expect("choice");
                    if read.endpoint.0 == 0 {
                        places.push(read.trial.expect("a place"));
                    }
                }
            }
            assert_eq!(places.len(), 1, "{policy:?}");
        }
    }
}
