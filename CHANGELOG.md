<h1 align="center">
    <img width="90px" height="auto" src="https://raw.githubusercontent.com/jamesgober/jamesgober/main/media/icons/hexagon-3.svg" alt="Triple Hexagon">
    <br><b>CHANGELOG</b>
</h1>
<p>
  All notable changes to <code>proxy-net</code> will be documented in this file. The format is based on <a href="https://keepachangelog.com/en/1.1.0/">Keep a Changelog</a>,
  and this project adheres to <a href="https://semver.org/spec/v2.0.0.html/">Semantic Versioning</a>.
</p>

---

## [Unreleased]

---

## [0.10.0] - 2027-01-02

### Added

- `ProxyHandle::wait_drained` and `drained`: whether anything of this proxy
  still runs on a draining endpoint, how many requests and WebSockets do, or
  why it cannot be told.
- `ProxyHandle::restore_endpoint`: ends a drain.
- `ProxyHandle::ready`: whether the proxy listens and each pool has an
  endpoint that can take a request.
- `EndpointHealth::websockets`; `Balancer::try_start`, `drain`, `restore`,
  `drained`, and `websockets`; `HealthTable::restore`.
- `EndpointHealth::unproven`; `Balancer::choose`, `choose_proven`, `distrust`,
  and `is_unproven`, with `core::Choice` and `core::Trial`;
  `Exchange::is_repeatable`, `Event::UnprovenError`, and `Action::SecondTry`.
- Endpoints behind a Unix socket, `unix:/run/app/http.sock`
  (`EndpointAddr::Unix`), on Unix systems. `Pool::unix_peer(UnixPeer::user(uid))`
  says who has to be listening there and is required; it is checked for each
  new connection before the first byte, WebSockets and health checks included.
  Anyone else ends the attempt with `ErrorClass::UpstreamPeer`. Needs net-io
  0.8.18.
- `EndpointHealth::attempts` and `ProxyStats::requests`: how every attempt at
  an endpoint and every request ended, each in exactly one of a few counters.
  `Drained::Empty` carries the attempts of the endpoint that emptied. An
  ending the proxy cannot name counts as `unaccounted`, which is always 0
  unless the proxy has a fault. This is the proxy's half: whether a server
  worked on a request it did not answer, only the server knows.
- `Outlier::max_unproven`: how much of a pool may be unproven before the rule
  for unproven servers steps aside (default 50%; 0 turns the rule off).
- `core::FieldSource`: the fields `request_fields` and `response_fields` read.
  Implement it to have them read your own store in place.

### Changed

- Open WebSockets count as active on their endpoint, so least connections and
  power of two choices see them, and `EndpointHealth::active` includes them.
- A drain also holds for requests that still run on an older configuration,
  and for one that had picked the endpoint but not reached it.
- A server that was added live, came back, or failed is unproven until it has
  given five answers below 500. While the pool has proven servers, it gets
  only requests that can be sent again, and one at a time until its first good
  answer. When it answers such a request with 500 to 599, the request goes
  once to a proven server, within the retry budget.
- A WebSocket handshake is checked in full before a server is chosen, and the
  request to the server is written before it is connected to.
- A server that answers an upgrade with something other than 101 has answered:
  this is neutral for its health, like a response over `max_response_body` or
  `max_response_head`, and like `Timeouts::total` running out once the server
  has answered or for an upload past `request_buffer`.
- A server that takes nothing of an upload for `write_idle` counts as failed.
  One that breaks off an upload does not, since it may have refused it.
- The time a server has to take a piece of an upload starts with that piece,
  and the time for its answer with the last one.
- With active checks, a slow start begins when the server has passed them, not
  before.
- While an endpoint drains, its connections close as their requests end
  instead of going back to the pool.
- An endpoint that is removed and added back while something still runs on it
  continues its count. Everything else about it starts fresh, as before.
- **Breaking:** `request_fields` and `response_fields` take any `FieldSource`
  instead of a slice of pairs. Slices, arrays, and `Vec`s of pairs still work;
  an array written in the call itself may need its type named
  (`[(&str, &[u8]); 2]`).
- Rewriting a request or response head allocates nothing once its buffers have
  grown, except for a trusted `Forwarded` or `X-Forwarded-For` chain and more
  than four unusual `Connection` options. The bytes written are the same.
- Request heads are written by http-net's `ClientConn::write_head`, without
  building a request first. Needs http-net 0.10.1 and parse-net 0.9.3.
- A trusted `Forwarded` chain is read by parse-net 0.9.3's rules: one with
  `proto=ws` or `proto=wss` is now kept, and one with the same parameter twice
  in an element is replaced, as any chain that does not parse.

### Fixed

- A response that took longer than `Timeouts::read_idle` (60 s by default) to
  pass on was cut off, even while bytes flowed, and its server was counted as
  failed. Since 0.4.0. Now each piece starts the time again, and the time a
  client takes to read or send is not the server's.
- `Timeouts::total` did not end a response while bytes flowed, nor a wait
  whose own time was longer.
- A server could stay out of use after a drain ended or an ejection, when
  another server of the pool changed its state at the same moment, until the
  next change.
- A live change that is refused no longer ends a `wait_drained` for a server
  that an earlier change removed.

### Known gaps

- `Proxy::serve` and `serve_with` give a request 30 s from its first byte to
  the end of its body, serve-net's default, with no setting for it yet. A
  longer upload gets a 408 or is cut off. A serve-net server of your own with
  `Proxy::service` can allow up to an hour.
- `Timeouts::total` also ends event streams and long downloads; give those a
  pool without it.

---

## [0.9.3] - 2027-01-01

### Fixed

- With the `ws` feature: when a WebSocket upgrade is not completed on the
  client's side, the connection opened to the upstream for it closes at once.

---

## [0.9.2] - 2027-01-01

### Fixed

- Live changes made at the same moment (`reload`, `set_endpoints`,
  `drain_endpoint`, a discovery refresh) could undo each other. They run one
  at a time now, each on the result of the one before.
- A discovery answer asked for before a reload could replace what the reload
  set. It counts only while the pool still uses that source, and under the
  pool's current allowlist.

---

## [0.9.1] - 2027-01-01

### Added

- `EndpointHealth::failing`, `Balancer::answered`, and `Balancer::is_failing`:
  whether an endpoint answers far more server errors than the best one of its
  pool.

### Changed

- Least connections and power of two choices give an endpoint at most the
  share of its weight while its share of 500 to 599 answers is at least 25
  points above the best endpoint's. An endpoint that fails at once looks idle,
  and they sent it most of the traffic.
- `DnsDiscovery` gives its endpoints in the order of their addresses. A
  resolver that rotates its answers no longer changes the pool at every
  refresh. With `Balance::First`, the lowest address is the first.
- The consistent hash table no longer depends on the order the endpoints are
  listed in. Where that order was not by address, up to about 0.2% of the keys
  move once with this version.

### Fixed

- The latency estimate, which decides ties in power of two choices, measured
  the time until the request was sent. It is the time to the response head.
- The adaptive concurrency limit measured until the client had read the whole
  response, so slow clients lowered it. It measures the time to the response
  head.
- A live change keeps the active requests, the latency, the adaptive limit,
  and the retry budget of endpoints that stay. They started again at zero.
- A live change of `max_connections` applies to endpoints that stay. Their
  pooled connections are kept while the pool's TLS and PROXY protocol settings
  stay the same.
- An upload that failed midway (over `max_request_body`, or the server stopped
  taking it) kept its place in the server's counts. With
  `PoolLimits::adaptive_concurrency` on (0.7.0 to 0.9.0, off by default), a
  client could repeat that until every request to the server got a 503. Without
  it (0.4.0 to 0.9.0), the server got less than its share with least
  connections, power of two choices, and the hashing load bound.
- After a live change that turned on TLS or the PROXY protocol for a pool, or
  changed its TLS settings, pooled connections made before went on being used
  for servers that kept their address (0.5.0 to 0.9.0). Requests could travel
  unencrypted, or without the PROXY header. They are closed now.
- A response with more than 64 fields is reported to `Observer::finished` as
  what the client got: 502 and `Limit(ResponseHead)`.

---

## [0.9.0] - 2027-01-01

### Added

- `Observer::health_check_discarded`: a health check noticed its timeout long
  after the deadline, so it was left out.
- `RefusalKind::Protocol` (501). HTTP/2 is not supported on a serve-net
  server that mounts `Proxy::service`.

### Changed

- serve-net 0.12.9, net-io 0.8.14, tls-net 0.13.1, ws-net 0.10.1. net-io,
  http-net, and ws-net are each in the build once. A program that mounts
  `ProxyService` on its own serve-net server moves to serve-net 0.12 with it.
- By default 192 clients are served at once, down from 224. The other 64 of
  the 256 workers answer the clients past that with a 503, so a flood does
  not close connections already being served. `Inbound::workers` or
  `Inbound::max_connections` sets another number.
- Stopping the proxy gives an open WebSocket until the end of the drain to
  answer the close. Before, it had 250 ms.
- On Linux, net-io installs a signal handler that does nothing, on the
  highest realtime signal without one, to wake its workers. A program that
  uses that signal itself installs its handler first.

### Fixed

- A health check that came back long after its own deadline counted as a
  failure, so a host short of CPU took healthy endpoints out. Such a check is
  left out now, at most `fall` times in a row.

---

## [0.8.0] - 2026-12-04

### Added

- `docs/OPERATIONS.md`: running proxy-net in production.
- `docs/PLATFORM-NOTES.md`: what differs between Linux, macOS, FreeBSD,
  and Windows, and the targets the core builds for.

- `Inbound::ingress`: behind a load balancer or another proxy, the trusted
  front end and how it names the client (`X-Forwarded-For`, another
  forwarded field, or the PROXY protocol). The client the forwarding headers
  write is then the real client, and append mode keeps the trusted hops.
  `proxy_net::serve_net` re-exports serve-net for these types.
- `ProxyStats::active`: exchanges in flight.
- `LimitKind::Exchanges`.
- `HealthCheck::header`: fields an HTTP health check sends, up to
  `MAX_CHECK_HEADERS` (8). An origin behind a trusted-proxy ingress refuses a
  check that names no client; `.header("x-forwarded-for", "127.0.0.1")`
  names the proxy.
- `Observer::health_checked`: each active check's result and how long it
  took, for watching check latency and the checker itself.
- `tests/deployment.rs`: the proxy behind a trusted front end, in front of
  serve-net origins, with nodes failing checks, replaced, drained, and
  stopped under steady traffic; no request may fail. CI runs it in release
  on Linux and Windows.

### Changed

- serve-net 0.10.1. `ProxyService` implements serve-net 0.10's
  `HttpService`, so a program that mounts it on its own serve-net server
  moves to 0.10 with it. One http-net is now in the build, and a keep-alive
  reply is no longer cut with a reset when the client reads its last part
  slowly.
- A response the upstream framed with `Content-Length` reaches the client
  with that length instead of chunked, so the client sees its size. A
  response the upstream cuts short ends with an abortive close.
- `ResponseStart` has a `body_len` field and is `#[non_exhaustive]`.
- `Inbound` is `Clone`, no longer `Copy`, `PartialEq`, or `Eq`.
- An upstream WebSocket close reaches the client at once, with the
  upstream's code, instead of at the client's next message or ping.
- A drain ends when a change removes the endpoint, so an address added back
  later takes traffic again.

### Fixed

- `Limits::max_exchanges` was not enforced. Past it a request is now
  answered 503 with `Retry-After: 1`.
- A pool fed by discovery with no allowlist kept a discovered host name and
  dialed whatever it resolved to, loopback and link-local (cloud metadata)
  addresses included, though the same addresses from discovery were
  refused. Its addresses are now checked at each dial, by the connector and
  by the WebSocket bridge.
- A kept upstream connection that closed before any response byte (the
  upstream closing it as the request went out) answered 502 as a malformed
  response. It is now a reset and is retried under the usual rules.

---

## [0.7.0] - 2026-12-04

Hardening: an attack test for every threat, several proxies at once, the
upstream bytes checked against a second parser, 24-hour fuzzing and soaks,
and the memory an exchange holds.

### Added

- `tests/attacks_suite.rs`: attack tests over sockets for host routing
  (T-8), SSRF through routing (T-9), pool poisoning (T-12), memory
  exhaustion (T-16), topology leaks (T-18), interception (T-19), trailer
  injection (T-21), and cache poisoning (T-22). Every threat in the model now
  has a named test (see `docs/SECURITY.md`).
- `tests/multi_node.rs`: a chain of two proxies, a loop between them (508),
  and an edge that keeps serving when one of two inner proxies stops.
- Differential checking: the bytes the forwarder writes upstream are read by
  http-net and by an independent strict reader, for 20,000 generated
  requests in `tests/differential.rs` and in a new `differential` fuzz
  target; both must accept them and agree on everything.
- `tests/memory.rs`: heap per active exchange, 27.3 KiB by default and
  15.3 KiB with 4 KiB client reads.
- `Inbound::read_buffer`: the client connection's read buffer (16 KiB by
  default).
- `PoolLimits::adaptive_concurrency` (experimental, off by default): an
  adaptive concurrency limit per endpoint that answers 503 before the
  endpoint starts queueing; `EndpointHealth::adaptive_limit` reports it.
- `benches/soak.rs`: a soak with mixed traffic, a flapping origin, live
  endpoint changes and reloads, checked every minute and at the end.
- `benches/compare.rs knee`: the adaptive limit swept over sockets against
  an origin with a knee.
- `docs/SECURITY.md`: the threat model, every threat with its defence, its
  test, and its cost, the settings that matter, and the hardening record.

### Fixed

- A client's `Host` could add an element to `Forwarded`: a host name may
  hold `,`, `;`, and `=`, and it was written without quotes, so
  `Host: x,proto=https` reached the upstream as a second element of the
  client's making. An empty host gave a value that did not parse. The host
  is now quoted unless it is a token, in the proxy's own element and in
  elements kept from trusted proxies. Found by the 24-hour `forwarded_append`
  fuzz run.
- A trusted `Forwarded` or `X-Forwarded-For` chain already at 16 entries
  became 17 with this hop in append mode, which parse-net's default limits
  refuse. A kept chain now leaves room for this hop, keeping its first entry
  and the most recent ones.
- The differential oracle counted every `Expect` field as removed; only
  `Expect: 100-continue` is.

### Changed

- serve-net 0.8.3, which fixes WebSocket messages that could wait for the
  next ping when the client was sending at the same time. The two pipelined
  bridge tests, ignored in 0.6, run again.
- The load generator in `benches/compare.rs` reads any status, so refusals
  are counted without closing the connection.

### Known gaps

- The reactor path waits for serve-net and net-io (see the roadmap).

---

## [0.6.0] - 2026-11-19

Optimisation: the request path measured against other proxies and made
faster where the measurements pointed.

### Added

- `wss` upstreams through the WebSocket bridge: a WebSocket route to a pool
  with TLS is bridged, with the certificate verified before the upgrade is
  sent. tls-net's session is shared by the bridge's two threads under one
  lock.
- `Proxy::serve_with` and `Inbound`: workers, the per-source connection cap,
  and a connection cap for the client side. `ProxyError::Inbound` for a zero
  setting.
- `docs/PERFORMANCE.md`: proxy-net against nginx, HAProxy, and Envoy,
  allocations per request, the core's hot paths, permessage-deflate costs,
  and the adaptive-concurrency experiment.
- `benches/compare.rs` (a standard-library load generator and origin),
  `benches/compare/` (nginx, HAProxy, Envoy, and Pingora set up in front of
  the same origin), and the Bench workflow; `benches/core.rs` for route
  matching, endpoint picks, and head rewriting.
- `tests/alloc.rs`: allocations per proxied request (at most 12) and none in
  route matching, counted with a global allocator.
- Tests for `wss`: messages both ways (one larger than a TLS record), an
  upstream pushing to a silent client, and upstreams with an untrusted
  certificate or another name getting no upgrade; both directions at once
  is run by hand (see the known gaps).

### Changed

- A proxied keep-alive `GET` makes 10 heap allocations instead of 42: each
  worker keeps a few buffers between exchanges, and head rewriting reads the
  client's fields in place and writes values straight into the field list.
- The upstream connection pool no longer makes system calls under its lock;
  at 64 connections on Linux throughput rose from about 64,000 to 409,000
  requests per second.
- Route matching looks only at the routes that can match the request's
  host: 39 ns instead of 86 ns for 32 routes.
- The health checker no longer copies the configuration on every tick when
  no pool has discovery.
- `RequestParts::fields` is a `FieldList`.
- `Finished` borrows: `Finished<'a>` with `pool: &str` and
  `endpoint: Option<&EndpointAddr>`.
- With the `tls` feature, a pool's TLS settings are loaded even when a custom
  connector is set (the bridge uses them).

### Known gaps

- serve-net 0.8 can hold messages queued for a WebSocket client until its
  next ping when the client is sending at the same time (most runs on
  Windows, often on a loaded Linux machine). The two pipelined bridge tests
  are ignored and run by hand.
- The reactor path waits for serve-net and net-io (see the roadmap).

---

## [0.5.0] - 2026-11-19

Feature complete: every feature planned for 1.0 is in.

### Added

- Live changes on `ProxyHandle`: `reload` replaces the whole configuration,
  `set_endpoints` replaces one pool's endpoints, and `drain_endpoint` takes
  an endpoint out of rotation while its exchanges finish. Endpoints present
  before and after keep their health, pooled connections, and slow-start
  ramp; a request whose head arrived before a change is routed again under
  the new configuration.
- Discovery: the `Discovery` trait, `StaticDiscovery`, `DnsDiscovery`,
  `Pool::discovery`, and `Pool::discovery_allow` with `Cidr` ranges. Without
  an allowlist, discovered loopback, link-local, unspecified, multicast, and
  broadcast addresses are refused. A failed or empty refresh keeps the last
  set and is reported.
- TLS to upstreams (feature `tls`): `UpstreamTls` (public or private roots,
  a server name, a client certificate), `Pool::tls`, and
  `client::TlsConnector` through tls-net.
- The PROXY protocol to upstreams: `ProxyProtocol` (v1, v2 with the
  authority and CRC32C TLVs) and `Pool::proxy_protocol`. Health checks send
  `LOCAL` or `UNKNOWN`; connections that carry a header are not reused.
- The WebSocket bridge (feature `ws`): on routes with `websocket(true)`,
  serve-net terminates the client's WebSocket and ws-net opens one to the
  upstream; messages are parsed and written again both ways, and the client
  gets its 101 only after the upstream's genuine 101.
- `Pool::slow_start(ramp)`: an endpoint that comes back from ejection, or
  that a live change adds, takes a growing share of its turns.
- `ProxyBuilder::request_id(name)`: a client's id is kept when it is a token
  of 1 to 64 bytes, and replaced with 32 hex characters otherwise.
- Append mode (`Forwarded::append_trusted`) is applied: the entries trusted
  proxies added are kept, and the socket peer is added.
- `Observer::response_outlier` (a response far larger than the route's
  usual) and `Observer::discovery_failed`.
- `EndpointHealth::ramp`, `Config::request_id`, `PoolConfig::{proxy_protocol,
  tls, slow_start, discovery_allow}`.
- `docs/ARCHITECTURE.md`.
- Tests: live changes, discovery and its allowlist, the PROXY protocol,
  request ids, slow start across reloads, the WebSocket bridge (messages
  both ways, a subprotocol, and fake upgrades answered 502), TLS settings
  and a plain upstream behind a TLS pool; a fuzz target for append mode and
  request ids.

### Changed

- `ProxyHandle::balancer` is replaced by `ProxyHandle::is_eligible`, and
  `Proxy::config` returns an owned `Config`: the running state can now be
  swapped, so a reference into it cannot be handed out.
- `Pool::slow_start` replaces the planned `Endpoint::slow_start`.
- An address range with bits set past its prefix (`10.1.0.0/8`) is refused.

### Known gaps

- A pool with TLS is not bridged for WebSocket yet (502); see the roadmap.
- serve-net cannot close a client's WebSocket from outside a callback, so an
  upstream close reaches the client at its next message or at the tunnel
  idle timeout.

---

## [0.4.0] - 2026-11-19

Forwarding over real sockets.

### Added

- `proxy_net::proxy(listen, upstreams)`: one line puts a listener in front of
  a set of servers.
- `ProxyBuilder::build` starts a `Proxy`: a balancer, health table, retry
  budget, and connection pool per pool, and one health checker thread.
  `Proxy::serve` runs it on serve-net; `Proxy::service` gives the serve-net
  `HttpService` to mount in a server of your own; `Running` drains or waits.
- `ProxyService`: routes and checks each request before admission (404, 421,
  400, 405, 508), holds a small request body before taking an upstream
  connection, streams a larger one, and streams the response back with
  backpressure.
- The upstream side, `proxy_net::client`: the `Connector` and `UpstreamIo`
  seam, `TcpConnector` over net-io, a connection pool per endpoint (a probe
  before every reuse, idle and age limits, fresh connections for
  non-idempotent requests, caps with a bounded wait), and `Forward`, which
  drives the core's exchange state machine against real connections.
- The active health checker: HTTP or TCP checks on a schedule with jitter,
  ejections ended on time, and idle connections closed past their limit.
- `Observer` with a method per event, `ProxyHandle::health` and `stats`
  snapshots, and `ProxyBuilder::hash_key` for consistent hashing.
- Bytes left after a complete upstream response close the connection and
  count against the endpoint (a desync tripwire).
- Socket tests and attack tests (smuggling vectors, requests hidden in
  bodies, slow clients), loom model checks of the health table and retry
  budget, and a fuzz target for whole exchanges against arbitrary upstream
  responses.

### Changed

- A failure while connecting (the request never left the proxy) is now
  retried for any method whose body is held; once a request may have
  reached the upstream, only idempotent methods are retried, as before.
- The upstream's `Date` field is dropped from responses (serve-net writes
  its own).

---

## [0.3.0] - 2026-11-19

The sans-IO core: every forwarding decision, without sockets, threads, or
clocks. Nothing forwards traffic over sockets yet.

### Added

- `core::Balancer`: smooth weighted round robin (a schedule built once and
  walked with one atomic counter), least connections, power of two choices,
  Maglev consistent hashing with a load bound, random, and first healthy;
  priority tiers and a panic threshold. Picks read atomics only.
- `core::HealthTable`: passive ejection after consecutive failures, for a
  time that grows with each ejection up to a cap, never more than the
  configured share of a pool; active check results with rise and fall
  counts; draining. Each endpoint's state is one word updated without locks.
- `core::RetryBudget` and `core::is_idempotent`.
- `core::check_request` and `core::check_path`: `CONNECT` and `TRACE`
  refused, a body on `GET`, `HEAD`, `OPTIONS`, `TRACE`, or `DELETE` refused,
  and ambiguous paths refused, each unless the route allows it.
- `core::request_fields` and `core::response_fields`: hop-by-hop fields and
  every field `Connection` names removed, the forwarding set removed and
  rebuilt (`Forwarded` and `X-Forwarded-*`), `Host` written by the route's
  rule, header rules applied, `Via` added, and a request whose `Via` names
  this proxy refused as a loop. `core::rewrite_target` applies prefix
  rewrites.
- `core::Exchange`: the forwarding state machine of one request, with
  retries only for idempotent requests whose body is held and before any
  response byte reached the client, back-off before retrying the same
  endpoint, and a deadline in every state.
- `core::ErrorClass`, `core::Outcome`, and `ForwardError`, with the status,
  retry, and health meaning of each class.
- `ProxyBuilder::frame_facts`: an optional `proxy-frame` field stating how
  the proxy framed each upstream request, so an upstream can detect a
  framing disagreement.
- Property tests of the exchange, path, and rewriting invariants, attack
  tests for the threats the core stops, and fuzz targets for path checks,
  head rewriting, and the exchange state machine.

### Changed

- The first dependency: `parse-net` 0.7 (first-party), for list parsing and
  writing `Forwarded`.
- The `no_std` build now needs 64-bit atomics; CI builds it for
  `aarch64-unknown-none` instead of `thumbv7em-none-eabihf`.

---

## [0.2.0] - 2026-11-19

The design lock. The configuration surface is built and checked; nothing
forwards traffic yet. `docs/API.md` holds the full API, with the version each
part ships in.

### Added

- `Endpoint` and `EndpointAddr`: `host:port`, `ip:port`, and `[ipv6]:port`,
  with weights, priority tiers, connection caps, and server names. Host names
  follow RFC 1123; IPv6 zones, userinfo, paths, and ports with a sign or a
  leading zero are refused.
- `Route`: host patterns (exact, `*.example.com`, addresses, `*`), path
  patterns (`path` for a segment prefix, `path("/x/")` for a prefix, `exact`),
  methods, the pool, prefix rewrites, `Host` handling, request and response
  header rules, a path safety policy, and the methods allowed a body.
- `core::RouteTable`: the compiled table. `find` matches a `Host` value, a
  path, and a method without allocating; a route that an earlier one shadows
  entirely is refused when the configuration is built.
- `Pool` with `Balance`, `HashKey`, `HealthCheck`, `Outlier`, `Retry`,
  `Timeouts`, and `PoolLimits`, each with documented defaults and ranges.
- `ProxyBuilder` and `Config`, `Limits`, `Forwarded`, `ByNode`,
  `UnknownHost`, `HeaderRule`, `HostHeader`, `PathPolicy`, and
  `FORWARDING_SET`.
- `ConfigError` with `ConfigItem` and `ConfigReason`: every refusal names the
  pool, endpoint, route, or setting, and what to change.
- Fuzz targets for endpoint parsing, route patterns, and route matching, with
  a 60-second run of each in CI, and a CI build for a target without `std`.

### Changed

- The crate builds without `std` when the default `std` feature is off; it
  then needs only `alloc`.

---

## [0.1.0] - 2026-10-13

The scaffold and the plan. No functional code yet.

### Added

- Crate manifest (edition 2024, MSRV 1.85, no dependencies), `Apache-2.0 OR MIT`
  license, README, REPS, CI (Linux, macOS, Windows on stable and 1.85; audit
  and deny), `deny.toml`, `clippy.toml`, `rustfmt.toml`, `.gitattributes`.
- `dev/PLAN.md` (purpose, scope, architecture, threats, ecosystem, open
  decisions, decision log), `dev/DIRECTIVES.md`, and `dev/ROADMAP.md`.

[Unreleased]: https://github.com/jamesgober/proxy-net/compare/v0.8.0...HEAD
[0.8.0]: https://github.com/jamesgober/proxy-net/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/jamesgober/proxy-net/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/jamesgober/proxy-net/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jamesgober/proxy-net/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/jamesgober/proxy-net/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/jamesgober/proxy-net/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jamesgober/proxy-net/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jamesgober/proxy-net/releases/tag/v0.1.0
