//! The blocking forwarder: drives one `core::Exchange` against real
//! connections, on the thread of the client connection.

use std::boxed::Box;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::vec::Vec;

use http_net::{BodyFraming, ClientConn, ClientEvent, HttpError, OutgoingBody, RequestHeadRef};

use super::pool::{Taken, UpstreamConn};
use super::runtime::Runtime;
use super::spare;
use crate::core::account::{Attempt, Reached, Then};
use crate::core::{
    Action, BodyFacts, EndpointId, ErrorClass, Event, Exchange, FieldList, FieldSource,
    ForwardFacts, LimitKind, Outcome, RefusalKind, Tick, TimeoutKind, Trial, is_idempotent,
    request_fields, response_fields,
};
#[cfg(feature = "serve")]
use crate::observe::Verdict;
use crate::observe::{Counters, Finished};

/// A request as the forwarder needs it, owned (the inbound engine's view
/// lives only for one call).
#[derive(Clone, Debug, Default)]
pub struct RequestParts {
    /// The method.
    pub method: Box<str>,
    /// The target as received (path and query).
    pub target: Box<str>,
    /// The `Host` value.
    pub host: Box<[u8]>,
    /// The fields as received, in order.
    pub fields: FieldList,
    /// The client address the inbound engine resolved.
    pub client: Option<SocketAddr>,
    /// The client reached the proxy over TLS.
    pub https: bool,
    /// How the request body is framed.
    pub body: BodyFacts,
    /// The balancer key for consistent hashing, if the pool hashes.
    pub key: Option<u64>,
    /// The socket peer (the trusted proxy in front, when there is one).
    pub peer: Option<SocketAddr>,
    /// Proxies between the client and this one, as the inbound engine walked
    /// them (0 for a direct client).
    pub hops: u8,
    /// The request id to write when the request has none.
    pub request_id: Option<Box<[u8]>>,
}

/// The class of a response http-net refused. One over a limit of the proxy is
/// not a malformed one.
fn malformed(e: HttpError) -> ErrorClass {
    match e {
        HttpError::BodyTooLarge => ErrorClass::Limit(LimitKind::ResponseBody),
        HttpError::HeadersTooLarge
        | HttpError::TooManyHeaders
        | HttpError::FieldLineTooLong
        | HttpError::StartLineTooLong => ErrorClass::Limit(LimitKind::ResponseHead),
        _ => ErrorClass::UpstreamProtocol,
    }
}

/// The PROXY protocol header for one upstream connection. A client or
/// destination that is unknown (or a mix of families that cannot be shown
/// as one) gives `UNKNOWN` (v1) or `LOCAL` (v2), as a health check does.
pub(crate) fn prelude(
    mode: crate::ProxyProtocol,
    client: Option<SocketAddr>,
    destination: Option<SocketAddr>,
    authority: &[u8],
) -> Vec<u8> {
    use net_io::{ProxyCommand, Tlv};
    let pair = match (client, destination) {
        (Some(c), Some(d)) if c.is_ipv4() == d.is_ipv4() => Some((c, d)),
        (Some(c), Some(d)) => {
            let six = |a: SocketAddr| match a {
                SocketAddr::V4(v4) => {
                    SocketAddr::new(std::net::IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
                }
                v6 => v6,
            };
            Some((six(c), six(d)))
        }
        _ => None,
    };
    let mut out = vec![0u8; 512];
    let n = match mode {
        crate::ProxyProtocol::V1 => match pair {
            Some((c, d)) => net_io::encode_v1(c, d, &mut out).ok(),
            None => {
                return b"PROXY UNKNOWN\r\n".to_vec();
            }
        },
        crate::ProxyProtocol::V2 {
            authority: with_authority,
            crc,
        } => {
            let tlv = [Tlv {
                kind: 0x02,
                value: authority,
            }];
            let tlvs: &[Tlv<'_>] =
                if with_authority && !authority.is_empty() && authority.len() <= 255 {
                    &tlv
                } else {
                    &[]
                };
            match pair {
                Some((c, d)) => {
                    net_io::encode_v2(ProxyCommand::Proxy, Some(c), Some(d), tlvs, crc, &mut out)
                        .ok()
                }
                None => net_io::encode_v2(ProxyCommand::Local, None, None, &[], crc, &mut out).ok(),
            }
        }
        _ => Some(0),
    };
    out.truncate(n.unwrap_or(0));
    out
}

/// Fields a request head may have before its list goes to the heap.
const FIELDS_IN_PLACE: usize = 32;

/// Writes a request head with http-net, which checks every part of it. The
/// body's length is declared, and http-net counts what is then sent.
pub(crate) fn write_head(
    http: &mut ClientConn,
    method: &str,
    target: &str,
    list: &FieldList,
    body: BodyFacts,
    out: &mut Vec<u8>,
) -> Result<(), HttpError> {
    let mut few = [("", &b""[..]); FIELDS_IN_PLACE];
    let many: Vec<(&str, &[u8])>;
    let fields = match few.get_mut(..list.len()) {
        Some(few) => {
            for (place, field) in few.iter_mut().zip(list.iter()) {
                *place = field;
            }
            &*few
        }
        None => {
            many = list.iter().collect();
            &*many
        }
    };
    let body = match body {
        BodyFacts::Length(n) => OutgoingBody::Length(n),
        BodyFacts::Chunked => OutgoingBody::Chunked,
        BodyFacts::None => OutgoingBody::Empty,
    };
    http.write_head(&RequestHeadRef::new(method, target, fields, body), out)
        .map(|_| ())
}

/// An upstream response head read in place by the rewriting functions.
struct HeadFields<'h, 'a>(&'h http_net::ResponseHead<'a>);

impl FieldSource for HeadFields<'_, '_> {
    fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.0.headers()
    }
}

/// The start of the response the client will get.
#[derive(Debug)]
#[non_exhaustive]
pub struct ResponseStart {
    /// The status.
    pub status: u16,
    /// The fields to send, already rewritten.
    pub fields: FieldList,
    /// False for responses that carry no body (`HEAD`, 204, 304).
    pub has_body: bool,
    /// The body's length, when the upstream framed it with `Content-Length`
    /// (0.8). The client is sent the same length rather than chunks.
    pub body_len: Option<u64>,
}

/// Why an exchange failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    /// What ended it.
    pub class: ErrorClass,
    /// The status to answer with, or `None` when the client connection must
    /// close (a response was already under way, or the client left).
    pub status: Option<u16>,
}

impl Failure {
    fn new(class: ErrorClass) -> Failure {
        Failure {
            class,
            status: class.status(),
        }
    }
}

/// One request being forwarded.
pub struct Forward {
    rt: Arc<Runtime>,
    route: usize,
    pool: usize,
    parts: RequestParts,
    idempotent: bool,
    exchange: Option<Exchange>,
    buffered: Vec<u8>,
    body_complete: bool,
    head_sent: bool,
    conn: Option<UpstreamConn>,
    endpoint: Option<EndpointId>,
    balanced: Option<EndpointId>,
    deadline: Instant,
    out: Vec<u8>,
    started: Instant,
    /// When this attempt's request had gone out whole.
    sent_at: Option<Instant>,
    /// This attempt's time from there to the response head.
    answered_in: Option<Duration>,
    head: Option<ResponseStart>,
    retry_held: bool,
    bytes_up: u64,
    bytes_down: u64,
    status: Option<u16>,
    failure: Option<ErrorClass>,
    over: bool,
    /// The endpoint whose adaptive limit admitted this attempt.
    admitted: Option<EndpointId>,
    /// The endpoint chosen and counted for a second try, until it is picked.
    next: Option<EndpointId>,
    /// This attempt's endpoint is unproven while others are not.
    unproven: bool,
    /// The single place on an endpoint that has not answered well yet.
    trial: Option<Trial>,
    /// This attempt in the endpoint's account.
    attempt: Option<Attempt>,
    /// The one before, sent without an answer, until the request is sent
    /// again or not.
    unanswered: Option<Attempt>,
}

impl std::fmt::Debug for Forward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forward")
            .field("route", &self.route)
            .field("pool", &self.pool)
            .field("endpoint", &self.endpoint)
            .field("over", &self.over)
            .finish_non_exhaustive()
    }
}

impl Forward {
    pub(crate) fn new(rt: Arc<Runtime>, route: usize, pool: usize, parts: RequestParts) -> Forward {
        if let Some(p) = rt.pools.get(pool) {
            p.budget.exchange_started();
        }
        Counters::add(&rt.counters.exchanges);
        let now = Instant::now();
        Forward {
            idempotent: is_idempotent(parts.method.as_bytes()),
            rt,
            route,
            pool,
            parts,
            exchange: None,
            buffered: Vec::new(),
            body_complete: false,
            head_sent: false,
            conn: None,
            endpoint: None,
            balanced: None,
            next: None,
            unproven: false,
            trial: None,
            attempt: None,
            unanswered: None,
            deadline: now,
            out: spare::bytes(),
            started: now,
            sent_at: None,
            answered_in: None,
            head: None,
            retry_held: false,
            bytes_up: 0,
            bytes_down: 0,
            status: None,
            failure: None,
            over: false,
            admitted: None,
        }
    }

    /// Whether an endpoint was asked, or there was none to ask.
    #[cfg(feature = "serve")]
    pub(crate) fn asked(&self) -> bool {
        self.exchange.is_some()
    }

    /// How it ended, once it is over.
    #[cfg(feature = "serve")]
    pub(crate) fn verdict(&self) -> Option<Verdict> {
        match self.failure {
            _ if !self.over => None,
            None => Some(Verdict::Answered),
            Some(ErrorClass::ClientGone) => Some(Verdict::Left),
            Some(
                ErrorClass::Refused(_)
                | ErrorClass::Loop
                | ErrorClass::Limit(LimitKind::RequestBody),
            ) if !self.asked() => Some(Verdict::Refused),
            Some(_) => Some(Verdict::Failed),
        }
    }

    fn fail(&mut self, f: Failure) -> Failure {
        if !self.over {
            self.over = true;
            self.failure = Some(f.class);
            self.status = f.status;
            self.end_attempt(Then::Settled);
            self.drop_conn();
            self.unbalance();
        }
        f
    }

    /// Ends the exchange because the caller cannot pass the response on: the
    /// client gets the returned failure instead. The response head must not
    /// have been sent.
    #[cfg(feature = "serve")]
    pub(crate) fn refuse_response(&mut self, class: ErrorClass) -> Failure {
        self.fail(Failure::new(class))
    }

    /// Takes the next piece of the request body (`last` on the final one).
    /// The first `Limits::request_buffer` bytes are held before any upstream
    /// connection is taken, so a slow client does not hold one for a small
    /// body; past that, the request goes upstream and the rest streams.
    ///
    /// # Errors
    ///
    /// `Limit(RequestBody)` past `Limits::max_request_body`, or a failure of
    /// the attempt that started the stream.
    pub fn push_body(&mut self, bytes: &[u8], last: bool) -> Result<(), Failure> {
        if self.over {
            return Err(Failure::new(self.failure.unwrap_or(ErrorClass::ClientGone)));
        }
        let limits = self.rt.config.limits();
        let total = self.bytes_up + self.buffered.len() as u64 + bytes.len() as u64;
        if total > limits.max_request_body_value() {
            let f = Failure {
                class: ErrorClass::Limit(LimitKind::RequestBody),
                status: if self.head_sent { None } else { Some(413) },
            };
            return Err(self.fail(f));
        }
        if !self.head_sent {
            self.buffered.extend_from_slice(bytes);
            if last {
                self.body_complete = true;
                return Ok(());
            }
            if self.buffered.len() as u64 > u64::from(limits.request_buffer_value()) {
                // Too large to hold: start the one attempt that can stream.
                self.run(false)?;
            }
            return Ok(());
        }
        // Streaming after the head went out. How long the client took for
        // this piece is not the endpoint's time.
        self.progress()?;
        let Some(conn) = self.conn.as_mut() else {
            return Err(self.fail(Failure::new(ErrorClass::UpstreamReset)));
        };
        self.out.clear();
        let mut sent = conn.http.send_body(bytes, &mut self.out).is_ok();
        if sent && last {
            sent = conn.http.end_body(&mut self.out).is_ok();
        }
        if !sent {
            return Err(self.fail(Failure::new(ErrorClass::Refused(RefusalKind::InvalidField))));
        }
        let result = conn.io.send(&self.out, self.deadline);
        self.bytes_up += bytes.len() as u64;
        let action = match result {
            Ok(()) if last => {
                self.body_complete = true;
                self.sent_at = Some(Instant::now());
                self.event(Event::Sent)
            }
            Ok(()) => return Ok(()),
            Err(ErrorClass::Timeout(_)) => self.timed_out(),
            Err(class) => return Err(self.broke_off(class)),
        };
        match action {
            Action::Wait { deadline } => {
                self.deadline = self.rt.instant(deadline);
                Ok(())
            }
            a => Err(self.finish_failed(a)),
        }
    }

    /// The endpoint ended the connection during an upload. One that refuses
    /// an upload answers and closes, and after a failed send the answer
    /// cannot be read: whether it failed is not known, so its health does not
    /// count this.
    fn broke_off(&mut self, class: ErrorClass) -> Failure {
        self.fail(Failure::new(class))
    }

    /// Gives the endpoint its idle time again from now, unless the time for
    /// the whole exchange is over.
    fn progress(&mut self) -> Result<(), Failure> {
        match self.event(Event::Progress) {
            Action::Send { deadline } | Action::Relay { deadline } => {
                self.deadline = self.rt.instant(deadline);
                Ok(())
            }
            a @ Action::Fail { .. } => Err(self.finish_failed(a)),
            _ => Ok(()),
        }
    }

    /// Takes note of a response head that arrived.
    fn head_arrived(&mut self, status: u16) -> Action {
        let rt = Arc::clone(&self.rt);
        let took = self.sent_at.map_or(Duration::ZERO, |at| at.elapsed());
        self.answered_in = Some(took);
        // First, so that the exchange and the account agree whatever an
        // observer does.
        let action = self.event(if self.unproven && (500..600).contains(&status) {
            Event::UnprovenError(status)
        } else {
            Event::ResponseHead(status)
        });
        self.record_success();
        if let (Some(id), Some(p)) = (self.endpoint, rt.pools.get(self.pool)) {
            p.balancer.answered(id, status);
        }
        // The body may take long: the next one may try.
        self.trial = None;
        if let (Some(id), Some(cfg)) = (self.endpoint, rt.config.pool_at(self.pool)) {
            if let Some(e) = cfg.endpoints().get(id.index()) {
                rt.observer.response_head(e.addr(), status, took);
            }
        }
        action
    }

    fn tick_of(&self, at: Instant) -> Tick {
        self.rt.tick_at(at)
    }

    /// The response head, once the request body is complete: runs attempts
    /// (retries included) until one gets a response head, or the exchange
    /// fails.
    ///
    /// # Errors
    ///
    /// The exchange's failure, with the status to answer.
    pub fn response(&mut self) -> Result<ResponseStart, Failure> {
        if self.over {
            return Err(Failure::new(self.failure.unwrap_or(ErrorClass::ClientGone)));
        }
        if let Some(head) = self.head.take() {
            return Ok(head);
        }
        if self.head_sent {
            // Streaming: the request went out in full; wait for the head.
            let action = Action::Wait {
                deadline: self.tick_of(self.deadline),
            };
            self.drive(action)?;
        } else {
            self.run(true)?;
        }
        match self.head.take() {
            Some(head) => Ok(head),
            None => Err(self.fail(Failure::new(ErrorClass::UpstreamProtocol))),
        }
    }

    /// Starts the exchange: `replayable` when the whole body is held.
    fn run(&mut self, replayable: bool) -> Result<(), Failure> {
        let Some(pool) = self.rt.config.pool_at(self.pool) else {
            return Err(self.fail(Failure::new(ErrorClass::NoEndpoint)));
        };
        let now = self.rt.tick();
        let mut ex = Exchange::new(self.parts.method.as_bytes(), replayable, pool, now);
        let first = ex.on(Event::Start, now);
        self.exchange = Some(ex);
        self.drive(first)
    }

    fn event(&mut self, event: Event) -> Action {
        let now = self.rt.tick();
        match self.exchange.as_mut() {
            Some(ex) => ex.on(event, now),
            None => Action::Nothing,
        }
    }

    /// Follows the exchange's actions until the response head arrived, the
    /// request is streaming, or it failed.
    fn drive(&mut self, mut action: Action) -> Result<(), Failure> {
        let rt = Arc::clone(&self.rt);
        loop {
            action = match action {
                Action::Pick { attempt } => {
                    let tried: Vec<EndpointId> = self
                        .exchange
                        .as_ref()
                        .map(|e| e.tried().to_vec())
                        .unwrap_or_default();
                    // Counted from here, before anything is sent.
                    let repeatable = self.exchange.as_ref().is_some_and(Exchange::is_repeatable);
                    let picked = self.next.take().or_else(|| {
                        let p = rt.pools.get(self.pool)?;
                        let key = self.parts.key;
                        let c = p.balancer.choose(key, &tried, repeatable, || rt.tick())?;
                        self.unproven = c.unproven;
                        self.trial = c.trial;
                        Some(c.endpoint)
                    });
                    match picked {
                        Some(id) => {
                            self.balanced = Some(id);
                            self.attempt =
                                rt.pools.get(self.pool).and_then(|p| p.balancer.attempt(id));
                            if let (Some(cfg), Some(e)) = (
                                rt.config.pool_at(self.pool),
                                rt.config
                                    .pool_at(self.pool)
                                    .and_then(|p| p.endpoints().get(id.index())),
                            ) {
                                rt.observer.endpoint_picked(cfg.name(), e.addr(), attempt);
                            }
                            self.event(Event::Picked(id))
                        }
                        None => self.event(Event::NoEndpoint),
                    }
                }
                Action::Backoff { until, .. } => {
                    let wait = rt.instant(until).saturating_duration_since(Instant::now());
                    std::thread::sleep(wait);
                    self.event(Event::Tick)
                }
                Action::Connect { endpoint, deadline } => {
                    self.endpoint = Some(endpoint);
                    self.deadline = rt.instant(deadline);
                    match self.connect(endpoint) {
                        Ok(()) => self.event(Event::Connected),
                        Err(c) => self.event(Event::ConnectFailed(c)),
                    }
                }
                Action::Send { deadline } => {
                    self.deadline = rt.instant(deadline);
                    match self.send_head() {
                        Ok(true) => {
                            self.sent_at = Some(Instant::now());
                            self.event(Event::Sent)
                        }
                        Ok(false) => return Ok(()),
                        Err(Failure {
                            class: ErrorClass::Timeout(_),
                            ..
                        }) => self.timed_out(),
                        Err(f)
                            if f.class == ErrorClass::Refused(RefusalKind::InvalidField)
                                || f.class == ErrorClass::Loop =>
                        {
                            return Err(self.fail(f));
                        }
                        Err(f) if !self.is_held() => return Err(self.broke_off(f.class)),
                        Err(f) => self.event(Event::UpstreamFailed(f.class)),
                    }
                }
                Action::Wait { deadline } => {
                    self.deadline = rt.instant(deadline);
                    match self.read_head() {
                        Ok(status) => self.head_arrived(status),
                        Err(ErrorClass::Timeout(_)) => self.timed_out(),
                        Err(c) => self.event(Event::UpstreamFailed(c)),
                    }
                }
                Action::Relay { deadline } => {
                    self.deadline = rt.instant(deadline);
                    return Ok(());
                }
                Action::Retry { class } => {
                    self.head = None;
                    self.end_attempt(Then::Again);
                    self.record_failure(class);
                    if self.retry_granted(class) {
                        self.event(Event::RetryGranted)
                    } else {
                        self.event(Event::RetryDenied)
                    }
                }
                Action::SecondTry => {
                    let mut tried: Vec<EndpointId> = self
                        .exchange
                        .as_ref()
                        .map(|e| e.tried().to_vec())
                        .unwrap_or_default();
                    tried.extend(self.endpoint);
                    // The other endpoint first: with none, or no budget, the
                    // client gets the answer that is here.
                    let next = rt
                        .pools
                        .get(self.pool)
                        .and_then(|p| p.balancer.choose_proven(self.parts.key, &tried));
                    let class = ErrorClass::UpstreamStatus;
                    if next.is_some() && self.retry_granted(class) {
                        self.head = None;
                        self.end_attempt(Then::Again);
                        self.record_failure(class);
                        self.next = next;
                        self.unproven = false;
                        self.event(Event::RetryGranted)
                    } else {
                        if let (Some(id), Some(p)) = (next, rt.pools.get(self.pool)) {
                            p.balancer.finished(id, 0);
                        }
                        self.event(Event::RetryDenied)
                    }
                }
                Action::Fail { class, status } => {
                    self.end_attempt(Then::Settled);
                    self.record_failure(class);
                    return Err(self.fail(Failure { class, status }));
                }
                _ => return Err(self.fail(Failure::new(ErrorClass::UpstreamProtocol))),
            };
        }
    }

    /// Asks the retry budget, giving back what an earlier retry of this
    /// request holds.
    fn retry_granted(&mut self, class: ErrorClass) -> bool {
        let rt = Arc::clone(&self.rt);
        let Some(p) = rt.pools.get(self.pool) else {
            return false;
        };
        if self.retry_held {
            p.budget.retry_finished();
        }
        self.retry_held = p.budget.try_retry();
        if self.retry_held {
            Counters::add(&rt.counters.retries);
            if let (Some(id), Some(cfg)) = (self.endpoint, rt.config.pool_at(self.pool)) {
                if let Some(e) = cfg.endpoints().get(id.index()) {
                    let attempt = self.exchange.as_ref().map_or(1, Exchange::attempt);
                    rt.observer.retry(e.addr(), class, attempt);
                }
            }
        }
        self.retry_held
    }

    /// Feeds the passing of the current deadline.
    fn timed_out(&mut self) -> Action {
        let at = self.tick_of(self.deadline).max(self.rt.tick());
        match self.exchange.as_mut() {
            Some(ex) => ex.on(Event::Tick, at),
            None => Action::Nothing,
        }
    }

    fn connect(&mut self, id: EndpointId) -> Result<(), ErrorClass> {
        let rt = Arc::clone(&self.rt);
        let (Some(cfg), Some(conns)) = (rt.config.pool_at(self.pool), rt.conns(self.pool, id))
        else {
            return Err(ErrorClass::NoEndpoint);
        };
        let Some(endpoint) = cfg.endpoints().get(id.index()) else {
            return Err(ErrorClass::NoEndpoint);
        };
        if let Some(p) = rt.pools.get(self.pool) {
            if let Some(limit) = p.adaptive.as_ref().and_then(|a| a.get(id.index())) {
                // Past the adaptive limit: refused at once, neutral for the
                // endpoint's health.
                if !limit.try_acquire() {
                    return Err(ErrorClass::Breaker);
                }
                self.admitted = Some(id);
            }
        }
        let begun = Instant::now();
        match conns.take(
            cfg.limits(),
            self.idempotent,
            self.deadline,
            rt.pools[self.pool].transport,
        )? {
            Taken::Pooled(conn) => {
                rt.observer
                    .connected(endpoint.addr(), begun.elapsed(), true);
                self.conn = Some(conn);
                Ok(())
            }
            Taken::Dial => match rt.pools[self.pool].connector.connect(
                endpoint.addr(),
                &prelude(
                    cfg.proxy_protocol(),
                    self.parts.client,
                    rt.listener,
                    &self.parts.host,
                ),
                self.deadline,
            ) {
                Ok(io) => {
                    let l = rt.config.limits();
                    let limits = http_net::Limits::default()
                        .with_max_header_bytes(l.max_response_head_value() as usize)
                        .with_max_headers(usize::from(l.max_response_fields_value()))
                        .with_max_body(l.max_response_body_value().unwrap_or(u64::MAX));
                    rt.observer
                        .connected(endpoint.addr(), begun.elapsed(), false);
                    self.conn = Some(UpstreamConn {
                        io,
                        http: ClientConn::with_limits(limits),
                        exchanges: 0,
                        reused: false,
                        transport: rt.pools[self.pool].transport,
                    });
                    Ok(())
                }
                Err(c) => {
                    conns.dial_failed();
                    Err(c)
                }
            },
        }
    }

    /// Writes the request into `out`.
    fn build_request(&mut self) -> Result<(), Failure> {
        let rt = Arc::clone(&self.rt);
        let config = &rt.config;
        let (Some(route), Some(id)) = (config.routes().get(self.route), self.endpoint) else {
            return Err(Failure::new(ErrorClass::NoEndpoint));
        };
        let Some(endpoint) = config
            .pool_at(self.pool)
            .and_then(|p| p.endpoints().get(id.index()))
        else {
            return Err(Failure::new(ErrorClass::NoEndpoint));
        };
        let facts = ForwardFacts::new(
            self.parts.method.as_bytes(),
            self.parts.target.as_bytes(),
            &self.parts.host,
            endpoint,
        )
        .client(self.parts.client)
        .https(self.parts.https)
        .listener(rt.listener)
        .chain(self.parts.peer, self.parts.hops)
        .request_id(self.parts.request_id.as_deref())
        .upstream_tls(config.pool_at(self.pool).is_some_and(|p| p.tls().is_some()))
        .body(self.parts.body);
        let (mut list, mut target) = (spare::list(), spare::bytes());
        let invalid = || Failure::new(ErrorClass::Refused(RefusalKind::InvalidField));
        let written = request_fields(
            &self.parts.fields,
            &facts,
            route,
            config,
            &mut list,
            &mut target,
        )
        .map_err(Failure::new)
        .and_then(|()| {
            let target = core::str::from_utf8(&target).map_err(|_| invalid())?;
            let Some(conn) = self.conn.as_mut() else {
                return Err(Failure::new(ErrorClass::UpstreamReset));
            };
            self.out.clear();
            write_head(
                &mut conn.http,
                &self.parts.method,
                target,
                &list,
                self.parts.body,
                &mut self.out,
            )
            .map_err(|_| invalid())
        });
        spare::give_list(list);
        spare::give_bytes(target);
        written?;
        let Some(conn) = self.conn.as_mut() else {
            return Err(Failure::new(ErrorClass::UpstreamReset));
        };
        let invalid = |_| invalid();
        let has_body = !matches!(self.parts.body, BodyFacts::None);
        if has_body && !self.buffered.is_empty() {
            conn.http
                .send_body(&self.buffered, &mut self.out)
                .map_err(invalid)?;
        }
        if has_body && self.body_complete {
            conn.http.end_body(&mut self.out).map_err(invalid)?;
        }
        Ok(())
    }

    /// Writes the request head and the held body; `Ok(true)` when the whole
    /// request went out, `Ok(false)` when the rest of the body streams.
    fn send_head(&mut self) -> Result<bool, Failure> {
        if let Err(f) = self.build_request() {
            if let Some(a) = self.attempt.as_mut() {
                a.not_sent();
            }
            return Err(f);
        }
        // From here on the endpoint may have it, also when the send fails.
        if let Some(a) = self.attempt.as_mut() {
            a.sent();
        }
        if let Some(before) = self.unanswered.take() {
            before.end(Reached::Sending, Then::Again);
        }
        let Some(conn) = self.conn.as_mut() else {
            return Err(Failure::new(ErrorClass::UpstreamReset));
        };
        conn.io
            .send(&self.out, self.deadline)
            .map_err(Failure::new)?;
        self.head_sent = true;
        self.bytes_up = self.buffered.len() as u64;
        if !self.body_complete {
            // The body goes on streaming; nothing more is held for a replay.
            self.buffered = Vec::new();
            return Ok(false);
        }
        Ok(true)
    }

    /// Reads until the response head, which it keeps in `self.head`.
    fn read_head(&mut self) -> Result<u16, ErrorClass> {
        let rt = Arc::clone(&self.rt);
        let Some(route) = rt.config.routes().get(self.route) else {
            return Err(ErrorClass::NoEndpoint);
        };
        let head_request = self.parts.method.as_bytes() == b"HEAD";
        let deadline = self.deadline;
        let Some(conn) = self.conn.as_mut() else {
            return Err(ErrorClass::UpstreamReset);
        };
        // Whether any byte of a response arrived. A connection that ends
        // before one is a reset, which a retry may fix (a kept connection the
        // upstream closed as the request went out); a head cut short is a
        // malformed response (D-085).
        let mut got_any = false;
        let attempt = &mut self.attempt;
        loop {
            match conn.http.poll() {
                Ok(ClientEvent::Response(head)) => {
                    let status = head.status();
                    self.status = Some(status);
                    let mut list = spare::list();
                    if let Err(c) =
                        response_fields(&HeadFields(&head), route, &rt.config, &mut list)
                    {
                        spare::give_list(list);
                        return Err(c);
                    }
                    if let Some(a) = attempt {
                        a.head();
                    }
                    list.remove("date");
                    let has_body = !(head_request || status == 204 || status == 304);
                    let body_len = match head.framing() {
                        BodyFraming::Length(n) if has_body => Some(n),
                        _ => None,
                    };
                    self.head = Some(ResponseStart {
                        status,
                        fields: list,
                        has_body,
                        body_len,
                    });
                    return Ok(status);
                }
                Ok(ClientEvent::NeedInput) => {
                    let buf = conn.http.read_buf();
                    let n = conn
                        .io
                        .recv(buf, deadline, crate::core::TimeoutKind::ResponseHead)?;
                    if n == 0 {
                        conn.http.feed_eof();
                    } else {
                        got_any = true;
                        conn.http.commit(n);
                    }
                }
                Ok(ClientEvent::Closed) => return Err(ErrorClass::UpstreamReset),
                Ok(_) => {}
                Err(HttpError::UnexpectedEof) if !got_any => return Err(ErrorClass::UpstreamReset),
                Err(e) => return Err(malformed(e)),
            }
        }
    }

    /// Appends up to `max` more response body bytes to `out`; `Ok(true)` when
    /// the response ended (its connection is back in the pool when it can
    /// be reused).
    ///
    /// # Errors
    ///
    /// The failure, with no status: the response was under way, so the
    /// client connection must close.
    pub fn read_body(&mut self, out: &mut Vec<u8>, max: usize) -> Result<bool, Failure> {
        if self.over {
            return Ok(true);
        }
        // How long the client took since the last piece is not the
        // endpoint's time. One call waits for the endpoint once at most
        // before it returns a piece.
        self.progress()?;
        let limit = self.rt.config.limits().max_response_body_value();
        loop {
            let deadline = self.deadline;
            let Some(conn) = self.conn.as_mut() else {
                return Err(self.fail(Failure {
                    class: ErrorClass::UpstreamReset,
                    status: None,
                }));
            };
            match conn.http.poll() {
                Ok(ClientEvent::Body(bytes)) => {
                    out.extend_from_slice(bytes);
                    self.bytes_down += bytes.len() as u64;
                    if limit.is_some_and(|l| self.bytes_down > l) {
                        let a = self.event(Event::UpstreamFailed(ErrorClass::Limit(
                            LimitKind::ResponseBody,
                        )));
                        return Err(self.finish_failed(a));
                    }
                    if out.len() >= max {
                        return Ok(false);
                    }
                }
                Ok(ClientEvent::ResponseEnd) => {
                    let leftover = conn.http.remaining_input().len();
                    let mut reusable = conn.http.is_reusable() && leftover == 0;
                    if leftover > 0 {
                        reusable = false;
                        self.desync(leftover);
                    }
                    let action = self.event(Event::ResponseEnd { reusable });
                    self.finish(action);
                    return Ok(true);
                }
                Ok(ClientEvent::NeedInput) => {
                    if !out.is_empty() {
                        return Ok(false);
                    }
                    let buf = conn.http.read_buf();
                    match conn
                        .io
                        .recv(buf, deadline, crate::core::TimeoutKind::ReadIdle)
                    {
                        Ok(0) => conn.http.feed_eof(),
                        Ok(n) => conn.http.commit(n),
                        Err(c) => {
                            let a = match c {
                                ErrorClass::Timeout(_) => self.timed_out(),
                                c => self.event(Event::UpstreamFailed(c)),
                            };
                            return Err(self.finish_failed(a));
                        }
                    }
                }
                Ok(ClientEvent::Closed) => {
                    let a = self.event(Event::UpstreamFailed(ErrorClass::UpstreamReset));
                    return Err(self.finish_failed(a));
                }
                Ok(_) => {}
                Err(e) => {
                    let a = self.event(Event::UpstreamFailed(malformed(e)));
                    return Err(self.finish_failed(a));
                }
            }
        }
    }

    fn finish_failed(&mut self, action: Action) -> Failure {
        let (class, status) = match action {
            Action::Fail { class, status } => (class, status),
            _ => (ErrorClass::UpstreamProtocol, None),
        };
        self.end_attempt(Then::Settled);
        self.record_failure(class);
        self.fail(Failure { class, status })
    }

    fn finish(&mut self, action: Action) {
        let proxied = self
            .rt
            .config
            .pool_at(self.pool)
            .is_some_and(|p| p.proxy_protocol().is_on());
        // A connection that carried a PROXY header speaks for one client only.
        let reuse = matches!(action, Action::Finish { reuse: true, .. }) && !proxied;
        self.over = true;
        self.rt.response_size(self.route, self.bytes_down);
        self.status = self.status.or(Some(200));
        Counters::add(&self.rt.counters.succeeded);
        self.end_attempt(Then::Settled);
        if let (Some(mut conn), Some(id)) = (self.conn.take(), self.endpoint) {
            conn.exchanges = conn.exchanges.saturating_add(1);
            let max_idle = self
                .rt
                .config
                .pool_at(self.pool)
                .map_or(0, |p| p.limits().max_idle_value());
            if let Some(conns) = self.rt.conns(self.pool, id) {
                conns.release(conn, reuse, max_idle);
            }
        }
        self.unbalance();
    }

    fn desync(&mut self, leftover: usize) {
        Counters::add(&self.rt.counters.desyncs);
        if let (Some(id), Some(cfg)) = (self.endpoint, self.rt.config.pool_at(self.pool)) {
            if let Some(e) = cfg.endpoints().get(id.index()) {
                self.rt.observer.desync(e.addr(), leftover);
            }
        }
        self.record_failure(ErrorClass::Desync);
    }

    fn record_success(&mut self) {
        if let (Some(id), Some(p)) = (self.endpoint, self.rt.pools.get(self.pool)) {
            if let Some(t) = p.health.record(id, Outcome::Success, self.rt.tick()) {
                self.rt.changed(self.pool, t);
            }
        }
    }

    fn record_failure(&mut self, class: ErrorClass) {
        // No answer in time: the endpoint took at least this long.
        if matches!(class, ErrorClass::Timeout(_)) && self.answered_in.is_none() {
            self.answered_in = self.sent_at.map(|at| at.elapsed());
        }
        if let (Some(id), Some(p)) = (self.endpoint, self.rt.pools.get(self.pool)) {
            let outcome = match class {
                // The endpoint had answered, or the request was not held
                // whole: the time may have been the client's.
                ErrorClass::Timeout(TimeoutKind::Total) if !self.waited_for_it() => {
                    Outcome::Neutral
                }
                class => Outcome::from(class),
            };
            if outcome == Outcome::Failure {
                p.balancer.distrust(id);
            }
            if let Some(t) = p.health.record(id, outcome, self.rt.tick()) {
                self.rt.changed(self.pool, t);
            }
        }
        self.unbalance();
    }

    /// True when the request was held whole, so that the endpoint had it at
    /// once, and no answer had begun: all the time was its own.
    fn waited_for_it(&self) -> bool {
        self.is_held() && !self.exchange.as_ref().is_some_and(Exchange::relayed)
    }

    fn is_held(&self) -> bool {
        self.exchange.as_ref().is_some_and(Exchange::is_held)
    }

    /// Ends this attempt in the endpoint's account, before its count goes
    /// down. One that was sent and not answered waits when the request may be
    /// sent again: only then is it known which it is.
    fn end_attempt(&mut self, then: Then) {
        let reached = self
            .exchange
            .as_ref()
            .map_or(Reached::Nothing, Exchange::reached);
        if let Some(a) = self.attempt.take() {
            if then == Then::Again && reached == Reached::Sending {
                self.unanswered = Some(a);
            } else {
                a.end(reached, then);
            }
        } else if let (Some(id), Some(p)) = (self.balanced, self.rt.pools.get(self.pool)) {
            // The endpoint was chosen and no attempt begun: a fault.
            drop(p.balancer.attempt(id));
        }
        if then != Then::Again {
            if let Some(a) = self.unanswered.take() {
                a.end(Reached::Sending, then);
            }
        }
    }

    /// Ends the current attempt's counts, and its connection first when the
    /// attempt still has one: an endpoint counted empty has none of ours in
    /// use. What the balancer and the adaptive limit learn is the endpoint's
    /// time to the response head, not how fast the client sent or read.
    fn unbalance(&mut self) {
        self.drop_conn();
        self.trial = None;
        self.sent_at = None;
        let latency = self
            .answered_in
            .take()
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX).max(1));
        if let Some(id) = self.admitted.take() {
            if let Some(limit) = self
                .rt
                .pools
                .get(self.pool)
                .and_then(|p| p.adaptive.as_ref())
                .and_then(|a| a.get(id.index()))
            {
                limit.release(latency);
            }
        }
        if let (Some(id), Some(p)) = (self.balanced.take(), self.rt.pools.get(self.pool)) {
            p.balancer.finished(id, latency.unwrap_or(0));
        }
        if let (Some(id), Some(p)) = (self.next.take(), self.rt.pools.get(self.pool)) {
            p.balancer.finished(id, 0);
        }
    }

    /// Closes the current upstream connection without reusing it.
    fn drop_conn(&mut self) {
        if let (Some(conn), Some(id)) = (self.conn.take(), self.endpoint) {
            if let Some(conns) = self.rt.conns(self.pool, id) {
                conns.release(conn, false, 0);
            }
        }
        self.head_sent = false;
    }

    /// The client went away: the exchange ends, its connection is closed.
    pub fn abandon(&mut self) {
        if !self.over {
            self.over = true;
            self.failure = Some(ErrorClass::ClientGone);
            self.end_attempt(Then::GivenUp);
            self.drop_conn();
            self.unbalance();
        }
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.abandon();
        let rt = Arc::clone(&self.rt);
        if let Some(p) = rt.pools.get(self.pool) {
            if self.retry_held {
                p.budget.retry_finished();
            }
            p.budget.exchange_finished();
        }
        if self.failure.is_some() {
            Counters::add(&rt.counters.failed);
        }
        let pool = rt.config.pool_at(self.pool);
        let endpoint = self
            .endpoint
            .and_then(|id| pool.and_then(|p| p.endpoints().get(id.index())))
            .map(|e| e.addr());
        rt.observer.finished(&Finished {
            route: self.route,
            pool: pool.map_or("", |p| p.name()),
            endpoint,
            status: self.status,
            failure: self.failure,
            attempts: self.exchange.as_ref().map_or(0, Exchange::attempt),
            bytes_up: self.bytes_up,
            bytes_down: self.bytes_down,
            took: self.started.elapsed(),
        });
        spare::give_list(core::mem::take(&mut self.parts.fields));
        spare::give_bytes(core::mem::take(&mut self.out));
        if let Some(head) = self.head.take() {
            spare::give_list(head.fields);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Connector, UpstreamIo};
    use crate::core::TimeoutKind;
    use crate::{Pool, PoolLimits, ProxyBuilder};

    /// A server in memory that answers after a while.
    struct Server(Duration);

    struct Io(Duration, bool);

    impl Connector for Server {
        fn connect(
            &self,
            _: &crate::EndpointAddr,
            _: &[u8],
            _: Instant,
        ) -> Result<Box<dyn UpstreamIo>, ErrorClass> {
            Ok(Box::new(Io(self.0, false)))
        }
    }

    impl UpstreamIo for Io {
        fn send(&mut self, _: &[u8], _: Instant) -> Result<(), ErrorClass> {
            self.1 = true;
            Ok(())
        }

        fn recv(
            &mut self,
            buf: &mut [u8],
            _: Instant,
            kind: TimeoutKind,
        ) -> Result<usize, ErrorClass> {
            if !core::mem::take(&mut self.1) {
                return Err(ErrorClass::Timeout(kind));
            }
            std::thread::sleep(self.0);
            let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            buf[..reply.len()].copy_from_slice(reply);
            Ok(reply.len())
        }

        fn is_reusable(&mut self) -> bool {
            true
        }

        fn close(&mut self) {}
    }

    /// What the adaptive limit learns from one request to a server that
    /// takes `server` to answer, by a client that reads after `client`.
    fn learned(server: Duration, client: Duration) -> Duration {
        let limits = PoolLimits::default().adaptive_concurrency(true);
        let proxy = ProxyBuilder::new()
            .pool("app", Pool::new(["192.0.2.1:80"]).limits(limits))
            .connector(Server(server))
            .build()
            .expect("build");
        let parts = RequestParts {
            method: "GET".into(),
            target: "/".into(),
            host: b"a.test".as_slice().into(),
            ..RequestParts::default()
        };
        let mut f = proxy.forward(0, parts).expect("route");
        f.push_body(b"", true).expect("request");
        let _ = f.response().expect("response");
        std::thread::sleep(client);
        let mut body = Vec::new();
        while !f.read_body(&mut body, 1024).expect("body") {}
        drop(f);
        let rt = proxy.shared.runtime();
        let limit = rt.pools[0].adaptive.as_ref().expect("adaptive");
        Duration::from_nanos(limit[0].average())
    }

    #[test]
    fn test_the_adaptive_limit_learns_the_endpoints_time_only() {
        let slow_server = learned(Duration::from_millis(100), Duration::ZERO);
        assert!(slow_server >= Duration::from_millis(99), "{slow_server:?}");
        let slow_client = learned(Duration::ZERO, Duration::from_secs(1));
        assert!(slow_client < Duration::from_millis(500), "{slow_client:?}");
    }
}
