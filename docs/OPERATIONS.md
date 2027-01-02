<h1 align="center">
        <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br><b>proxy-net</b><br>
    <sub><sup>OPERATIONS</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./README.md" title="Documentation"><b>DOCS</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./API.md" title="API Reference"><b>API</b></a>
    </sup>
</div>
<br>

> How to run proxy-net in production: building the proxy, the listener,
> workers and limits, live changes, draining and restarts, health, discovery,
> upstream protocols, forwarding headers, what to watch, and what each error
> status means. Version `0.10.0`; what changed in 0.8 or later is marked (0.8), (0.9), or (0.10). Every default and cost here comes from
> [`API.md`](./API.md), [`PERFORMANCE.md`](./PERFORMANCE.md),
> [`SECURITY.md`](./SECURITY.md), [`ARCHITECTURE.md`](./ARCHITECTURE.md), the
> decision log in [`../dev/PLAN.md`](../dev/PLAN.md), or the source.
> Per-platform notes are in [`PLATFORM-NOTES.md`](./PLATFORM-NOTES.md).

## Contents

- [What runs](#what-runs)
- [Building a proxy](#building-a-proxy)
- [The listener](#the-listener)
- [Workers and body limits](#workers-and-body-limits)
- [Pools: connections, timeouts, retries](#pools-connections-timeouts-retries)
- [Health checks and ejection](#health-checks-and-ejection)
- [Slow start](#slow-start)
- [Live changes](#live-changes)
- [Draining and restarts](#draining-and-restarts)
- [Discovery and the allowlist](#discovery-and-the-allowlist)
- [Servers behind a Unix socket](#servers-behind-a-unix-socket)
- [TLS to upstreams](#tls-to-upstreams)
- [The PROXY protocol to upstreams](#the-proxy-protocol-to-upstreams)
- [The WebSocket bridge](#the-websocket-bridge)
- [Request ids](#request-ids)
- [Forwarding headers](#forwarding-headers)
- [What became of every request](#what-became-of-every-request)
- [What to watch](#what-to-watch)
- [The adaptive concurrency limit](#the-adaptive-concurrency-limit)
- [Memory per exchange](#memory-per-exchange)
- [Troubleshooting](#troubleshooting)

---

## What runs

A running proxy is a serve-net server with blocking workers, the proxy's
service mounted in it, and the proxy's own threads:

| Thread | How many | What it does |
|---|---|---|
| serve-net blocking worker | 256 by default (`Inbound::workers`) | one client connection each, for as long as it is open; runs the exchanges and waits on the upstream (D-005) |
| health checker | one per proxy | active checks, the end of ejections, idle connection sweeps, slow-start ramps, discovery refreshes |
| WebSocket pump | one per bridged WebSocket (feature `ws`) | reads the upstream and sends each message to the client |

Workers block on the upstream because serve-net cannot yet park a streamed
reply (PLAN G-1). Until it can, each open client connection costs one thread.
See [`PLATFORM-NOTES.md`](./PLATFORM-NOTES.md) for what that costs on each
system.

---

## Building a proxy

A proxy is built from a `ProxyBuilder`: pools of endpoints, routes that send
requests to pools, limits, and forwarding settings. Everything is checked when
it is built, and the first problem comes back as a `ConfigError` that names the
pool, endpoint, route, or setting.

```rust,no_run
use std::time::Duration;
use proxy_net::{Balance, HealthCheck, Inbound, Pool, ProxyBuilder, Route};

let proxy = ProxyBuilder::new()
    .pool("api", Pool::new(["10.0.0.1:8080", "10.0.0.2:8080"])
        .balance(Balance::LeastConnections)
        .health(HealthCheck::http("/health").interval(Duration::from_secs(2))))
    .pool("web", Pool::new(["10.0.1.1:8080"]))
    .route(Route::host("api.example.com").path("/v1").to("api").strip_prefix("/v1"))
    .route(Route::any().to("web"))
    .via("edge-1")
    .build()?;
let running = proxy.serve_with("0.0.0.0:8080", Inbound::new())?;
# let _ = running;
# Ok::<(), proxy_net::ProxyError>(())
```

- **Check first.** `ProxyBuilder::config` (or `check`, which does not consume
  the builder) validates a configuration without starting anything. Run it in
  a deploy step to refuse a bad configuration before it reaches a host.
- **One pool needs no routes**: every request goes to it. Several pools need
  routes (`NoRoutes` otherwise).
- **Routes are tried in order** and the first match wins. A route that an
  earlier one shadows entirely is refused (`Shadowed { by }`): put narrower
  routes first.
- **Unknown hosts** get 404 by default; `unknown_host(UnknownHost::Misdirected)`
  answers 421.
- **Endpoints**: weight 1 to 1,000 (default 1), tier 0 to 15 (default 0; tier 1
  takes traffic only when tier 0 has no healthy endpoint), connection cap 1 to
  1,000,000 (default 256). A pool holds 1 to 4,096 endpoints.
- **Consistent hashing** uses a fixed all-zero key by default, so every node
  with the same configuration maps a key to the same endpoint. Set the same
  secret with `hash_key` on every node to make the mapping unpredictable from
  outside.
- **Several proxies in a chain** each need their own `via` pseudonym. The
  default is `proxy-net`, and a proxy that sees its own pseudonym in `Via`
  refuses the request with 508.

`build` starts the running state and the health checker thread. Errors:
`ProxyError::Config`, or `ProxyError::Io` when the thread cannot start.

---

## The listener

`Proxy::serve(listen)` is `serve_with(listen, Inbound::new())`. Both start a
serve-net server on `listen` with blocking workers, raise serve-net's body
limit to `Limits::max_request_body`, and mount the proxy's service.

| `Inbound` setting | Default | Meaning and cost |
|---|---|---|
| `workers` | 256 | blocking workers: the most client connections open at once. Each costs a thread and its stack |
| `max_per_source` | 16 | connections open at once from one IPv4 address or IPv6 /64; connections above it are closed as they arrive. Useful up to the connection cap; above the workers themselves the server refuses to start (`ProxyError::Serve`) |
| `max_connections` | three quarters of the workers (192 of 256; 224 before 0.9) | the most client connections served at once; a client past it gets a 503. Setting it to `n` also sets the threads: `n` and a third more, at least 16 more |
| `read_buffer` | 16 KiB | what each client connection reads into: a power of two from 1 KiB to 64 KiB. 4 KiB brings an active exchange from 27.3 KiB of heap to 15.3 KiB and takes a 1 MiB upload from about 1.1 GB/s to 500 MiB/s per connection (D-067) |

A zero setting, or a read buffer outside its range, is refused with
`ProxyError::Inbound`, which names the setting.

**An upload has 30 s.** serve-net gives a request 30 s from its first byte to
the end of its body (`request_timeout`), and `Inbound` has no setting for it
yet. An upload that takes longer gets a 408 or is cut off, whatever the pool's
timeouts say: 100 MB at 20 Mbit/s takes 40 s. For such uploads, run a serve-net
server of your own with `Limits::request_timeout` (up to 1 h) and mount
`Proxy::service` on it. Responses have no such limit.

### Why 192 of 256

A worker serves one client, and the clients past the cap need workers too, to
be told 503. At nine workers in ten busy, serve-net closes every connection
after its reply to free some. With a cap of 224, a full house and a few
refusals passed that mark: clients already being served were closed and came
back as new ones. serve-net measured both caps at ten times the load it could
serve (8 CPUs, a 2 ms service): at 224 the served clients' p99 was 3.8 to
23.5 ms, and 3% to 4% of connection attempts were reset; at 192 it was 2.4 to
2.5 ms, against 2.3 ms with no overload, and no served client was closed. A
proxy meets the same flood, so proxy-net keeps the default.

For more clients, raise `workers` (the cap stays at three quarters) or set
`max_connections`. The price is a thread and its stack for each.

### Behind a load balancer

The per-source cap of 16 keeps one address from holding every worker on an
open listener (D-061). Behind a load balancer or another proxy every client
arrives from a few addresses, so raise `max_per_source` to what each of those
addresses carries, up to the connection cap:

```rust,no_run
let proxy = proxy_net::ProxyBuilder::new()
    .pool("app", proxy_net::Pool::new(["10.0.0.1:80"]))
    .build()?;
let running = proxy.serve_with("0.0.0.0:8080", proxy_net::Inbound::new().max_per_source(192))?;
# let _ = running;
# Ok::<(), proxy_net::ProxyError>(())
```

The benchmarks in [`PERFORMANCE.md`](./PERFORMANCE.md) raise it to 224 of
256, the connection cap before 0.9, as the other proxies measured there have no such cap.

### What `serve` and `serve_with` do not set

They bind one plain TCP listener (serve-net's `ListenerSpec::tcp`), for
direct clients unless `Inbound::ingress` (0.8) says whom to trust in front:

```rust,ignore
use proxy_net::serve_net::{Ingress, ProxySource, ProxyVersions, TrustedProxies};
// A load balancer on 10.0.0.0/24 that sends X-Forwarded-For:
let lb = TrustedProxies::new(&["10.0.0.0/24"])?;
let inbound = Inbound::new()
    .max_per_source(192)
    .ingress(Ingress::Proxy(ProxySource::forwarded_for(lb)));
// Or one that sends the PROXY protocol, version 2:
// .ingress(Ingress::Proxy(ProxySource::proxy_protocol(ProxyVersions::V2, lb)))
```

The client is then the address the trusted front end names, and a trusted
peer that names none is refused. Without it, the client address is the socket
peer: behind a load balancer, that is the balancer. They do not set:

- TLS from clients;
- an inherited or handed-off listening socket, for restarts without a dropped
  connection;
- socket options such as the send buffer.

For any of these, mount `Proxy::service()` in a serve-net server of your own
and set them there (serve-net's `docs/DEPLOYMENT.md` shows each one). That
server needs blocking workers (`Workers::blocking`) and a body limit of at
least `Limits::max_request_body` (`serve_net::Limits::default().max_body(..)`):
the service waits on the upstream inside serve-net's call, and serve-net's
default body limit of 1 MiB would cut uploads short (D-041).

---

## Workers and body limits

`Proxy::serve` starts 256 blocking workers and raises the body limit to
`max_request_body` (D-041). Size workers for connections, not for CPUs: an
open keep-alive connection holds its worker while idle. On the 4-CPU runner in
[`PERFORMANCE.md`](./PERFORMANCE.md), 64 connections already left proxy-net
switching threads where nginx and HAProxy run one event loop per CPU; that
gap closes with the reactor path, which waits on serve-net G-1 and net-io
G-11 (D-065).

`Limits` (set with `ProxyBuilder::limits`):

| Setting | Default | Range | Meaning |
|---|---|---|---|
| `max_request_body` | 100 MiB | any; 0 refuses bodies | largest request body forwarded (413 above it) |
| `max_response_body` | none | any | largest response body relayed |
| `request_buffer` | 64 KiB | 1 KiB to 16 MiB, at most `max_request_body` | body bytes held before an upstream connection is taken, and the most a retry replays |
| `relay_buffer` | 64 KiB | 1 KiB to 16 MiB | response bytes read per step |
| `max_exchanges` | 4,096 | at least 1 | exchanges in flight at once; above it a request is answered 503 with `Retry-After: 1` and counted as refused (enforced from 0.8, D-081) |
| `max_response_head` | 16 KiB | 1 KiB to 1 MiB | largest upstream response head |
| `max_response_fields` | 100 | 1 to 1,000 | most fields in an upstream response head |

Lower `max_request_body` and `max_response_body` to what your routes need
([`SECURITY.md`](./SECURITY.md)). A body that ends within `request_buffer` is
held before any upstream connection is taken, so a slow client holds no
upstream connection while it sends (T-13); the cost is the held bytes, at
most `request_buffer`. A larger body streams and is never retried.

Response bodies stream to the client in steps of up to `relay_buffer`, each
read from the upstream only once the client took the last. A response the
upstream framed with `Content-Length` reaches the client with that length;
others are sent chunked. A response the upstream cuts short ends with an
abortive close of the client connection (D-077).

---

## Pools: connections, timeouts, retries

`PoolLimits` (set with `Pool::limits`):

| Setting | Default | Meaning |
|---|---|---|
| `max_pending` | 1,024 | requests waiting for a connection when every endpoint is at its cap |
| `pending_timeout` | 1 s | how long one waits; then 503 (`Breaker`) |
| `max_idle` | 32 | idle connections kept per endpoint; 0 turns reuse off |
| `idle_timeout` | 4 s | keep it below the endpoint's own keep-alive timeout |
| `max_exchanges_per_connection` | 1,000 | then the connection is closed |
| `fresh_for` | 1 s | a non-idempotent request reuses only a connection used this recently |
| `adaptive_concurrency` | off | experimental; see [below](#the-adaptive-concurrency-limit) |

A pooled connection is reused only after a probe says it is open with nothing
waiting, which costs one system call per reuse (T-12). `fresh_for` costs an
extra connect for some `POST`s (I-3).

`Timeouts` (set with `Pool::timeouts`):

| Setting | Default |
|---|---|
| `connect` (TLS included) | 5 s |
| `response_head` (request sent to response head) | 60 s |
| `read_idle` (between reads; a client that reads slowly does not use it up) | 60 s |
| `write_idle` (a write making no progress) | 60 s |
| `total` | none; at least `connect` when set |
| `tunnel_idle` (bridged WebSocket) | 300 s |

`total` covers every attempt and the whole response. It also ends event streams
and long downloads, so give those a pool without it. WebSockets ignore it.
Without it a response lasts as long as bytes come.

`Retry` (set with `Pool::retry`):

| Setting | Default | Range |
|---|---|---|
| `attempts` | 2 (one retry) | 1 to 5; `Retry::off()` is 1 |
| `on_status` | none | statuses 500 to 599 retried like a failure |
| `backoff` | 25 ms with full jitter, only before a retry to the same endpoint | up to 10 s |
| `budget(percent, min)` | 20%, 3 | retries in flight stay under this share of active requests, or `min` |

Only `GET`, `HEAD`, `OPTIONS`, `TRACE`, `PUT`, and `DELETE` are retried, only
when the body is held in full, and only before a response byte reached the
client. A failure while connecting is retried for any method whose body is
held, since the request never left the proxy (D-034). A timeout after the
request was sent is never retried (D-028).

- **A kept connection closed before answering** is a reset and is retried
  under these rules (0.8, D-085). This is the keep-alive race: the proxy reuses
  a pooled connection just as the upstream closes it, as an upstream does when
  it drains or its idle timeout runs out. A head cut short is a malformed
  response and is not retried.
- **Size the budget to a node's share of traffic.** When a node stops, every
  request on it fails at once and retries together. The default lets
  max(3, 20% of the requests in flight) retry at once; past that a request
  gets its 502. With few requests in flight per node and many clients, raise
  `min`: the deployment test sets it to its 8 clients (`tests/deployment.rs`).

---

## Health checks and ejection

Passive health is always on; active checks are per pool.

`HealthCheck` (set with `Pool::health`):

| Setting | Default | Range |
|---|---|---|
| `HealthCheck::http(path)` | `GET path`, healthy on 200 to 399 | path as a route path |
| `HealthCheck::tcp()` | a connect (and TLS when the pool uses it) | |
| `interval` | 5 s | 100 ms to 1 h |
| `timeout` | 2 s | above 0, below the interval |
| `jitter` | 10% | 0 to 50 |
| `rise` / `fall` | 2 / 3 | 1 to 100 |
| `expect_status` | 200..=399 | within 100..=599 |
| `expect_body` | none | 1 to 4,096 bytes, looked for in the first 4 KiB |
| `host` | the endpoint's server name | a host or host:port |
| `header(name, value)` (0.8) | none | up to 8 fields; no framing, hop-by-hop, `Host`, or `Via` |

An origin behind a trusted-proxy ingress refuses a request that names no
client, and a health check names none unless told to, so the endpoint never
becomes healthy. Name the proxy itself:
`HealthCheck::http("/health").header("x-forwarded-for", "127.0.0.1")`, with
the address the origin trusts (D-086).

`Outlier` (passive health from real traffic, set with `Pool::outlier`):

| Setting | Default | Meaning |
|---|---|---|
| `consecutive_failures` | 5 | connect failures or gateway errors in a row that eject an endpoint; 0 turns it off |
| `base_ejection` | 30 s | the first ejection; each later one lasts this times the ejection count |
| `max_ejection` | 300 s | the cap |
| `max_ejected` | 50% | most of a pool ejected at once |
| `panic_below` | 50% | below this share of healthy endpoints, balance over all of them; 0 turns it off |
| `max_unproven` (0.10) | 50% | most of a pool unproven before the rule for unproven servers steps aside; 0 turns the rule off |

What an operator sees:

- **Ejection.** `consecutive_failures` failures in a row eject an endpoint,
  unless that would eject more than `max_ejected` of the pool. With the
  default 50%, a pool of one endpoint is never ejected (D-033).
- **What counts.** Connect, TLS, reset, protocol, desync, and timeout
  failures, and statuses listed in `Retry::on_status`, count against an
  endpoint. 503s the proxy writes itself (`NoEndpoint`, `Breaker`), limit
  refusals, and client errors do not. Since 0.10 neither do a server that
  answers a WebSocket upgrade with something other than 101, `total` running
  out once the server has answered or for an upload past `request_buffer`, and a
  server that breaks off an upload, since it may have refused it.
- **Fast errors.** A 500 is an answer, so it does not count against an
  endpoint unless `Retry::on_status` lists it. But an endpoint that fails at
  once always looks idle, and least connections and power of two choices would
  send it most of the traffic. While its share of 500 to 599 answers is at
  least 25 points above the best endpoint's, they give it at most the share of
  its weight, as round robin would (0.9.1, D-095). That includes a server that sheds load with 503 on
  purpose. It is not taken out: for
  that, list the status in `on_status` or add an active check. Watch
  `EndpointHealth::failing`.
- **Unproven servers** (0.10). A server that was added by a live change, came
  back (from ejection, a failed check, or a drain), or failed is unproven until
  it has given five answers below 500. While the pool has proven servers:
  - uploads that cannot be sent again, other requests that are not idempotent,
    WebSocket upgrades, and retries go to proven servers;
  - it gets one request at a time until its first good answer, so a server
    that hangs holds up one client, not hundreds;
  - when it answers 500 to 599 to a request that can be sent again, the
    request goes once to a proven server, within `Retry::attempts` and the
    retry budget. Without budget the client gets the server's own answer.

  The rule steps aside when no proven server is left, when a larger share of
  the pool than `Outlier::max_unproven` (default 50%) is unproven, and for a
  server that got no request it could be tried with for 10 seconds. So a pool
  of one server never notices it. `max_unproven(0)` turns it off. Servers in
  the configuration at the start count as proven.

  What it cannot see: a server that answers five reads well and fails uploads.
  With consistent hashing, a key's uploads go to the next server while its own
  is unproven. A request that takes long to answer holds the one place for as
  long, at most `Timeouts::response_head`; until then the others carry the
  load. `EndpointHealth::unproven` shows the state.
- **Active checks.** `rise` successes in a row make an endpoint healthy, `fall`
  failures unhealthy. In a pool with an active check, an endpoint whose health
  is not known yet takes no traffic, except under the panic threshold.
- **At start.** Every endpoint's health is unknown when a proxy starts. In a
  pool with an active check, no endpoint is healthy yet, so the pool is below
  its panic threshold and every endpoint of its lowest tier takes traffic until
  the checks pass. Set `panic_below(0)` to keep unchecked endpoints out; the
  pool then answers 503 until `rise` checks pass.
- **Late checks.** A check that notices its timeout long after the deadline
  (more than half its `timeout`, from 50 ms to 1 s) says that this host was
  too busy to run it, not that the endpoint failed, so it does not count
  (0.9). At most `fall` of them in a row are left out; after that they count
  again, so an endpoint that is down is found even while every check is late.
  An answer, or a refused connection, counts however late it is read.
  `Observer::health_check_discarded` reports each one.
- **One thread.** The health checker runs every active check in turn on one
  thread, so a check that waits its whole `timeout` delays the others. After a
  live change, the next checks are spread over one interval again.
- **Draining** is a health state: see [Live changes](#live-changes).

The tier sets failover: tier 1 takes traffic only when tier 0 has no healthy
endpoint. `Balance::First` sends everything to the first healthy endpoint, in
order.

---

## Slow start

`Pool::slow_start(ramp)` (off by default, at most one hour): an endpoint that
comes back from ejection or an unhealthy state, or that a live change adds to
a running pool, takes a growing share of its turns over `ramp`, from a tenth
to all of them (D-051). Round robin, least connections, and power of two
choices honour it; consistent hashing does not, since it would move keys. It
costs one atomic load per pick of a ramping endpoint. In a pool with active
checks the ramp begins when the endpoint has passed them (0.10). `EndpointHealth::ramp`
reports the share in percent (100 when not ramping).

---

## Live changes

Three calls on `ProxyHandle` (from `Running::handle()` or `Proxy::handle()`)
change a running proxy without dropping a request:

| Call | What it does |
|---|---|
| `reload(builder)` | checks the new configuration (asking discovery sources again), builds its running state beside the current one, and swaps it in. On an error the running configuration is unchanged |
| `set_endpoints(pool, endpoints)` | replaces one pool's endpoints the same way, without asking discovery (D-045). Errors: `UnknownPool`, or the new configuration's error |
| `drain_endpoint(pool, addr)` | takes one endpoint out of rotation: no new exchanges, the ones in flight finish, its idle connections close. `false` when there is no such endpoint |

What is kept across a change (D-044 to D-047):

- An endpoint present before and after (same pool name, same address) keeps
  its health, its pooled connections, and its slow-start ramp. A reload does
  not re-admit an ejected endpoint or drop warm connections.
- It also keeps what was measured on it: active requests, latency, and the
  adaptive limit. Requests still running on the old configuration stay
  counted, here and in the pool's retry budget (0.9.1, D-094).
- A new `max_connections` applies to it at once. Connections above a lower
  cap close as their requests end (0.9.1).
- Pooled connections are used again only while the pool's TLS and PROXY
  protocol settings are the ones they were made with (0.9.1).
- A new endpoint in a running pool starts a slow-start ramp when the pool has
  one.
- An endpoint that is gone takes nothing new; requests already on it finish on
  the old configuration, which is freed when the last of them ends.
- A request whose head arrived before the change is routed again under the new
  configuration when its body is forwarded, with the route, loop, and request
  checks run again. A request already being forwarded is never routed again.
- The observer, the connector, and the counters stay.
- Drained endpoints stay drained while they are configured.

Changes run one at a time, each on the result of the one before, so two made
at the same moment both hold (0.9.2, D-097). A discovery answer that arrives
after a reload counts only if the pool still uses that source, and under the
allowlist it has then.

`restore_endpoint(pool, addr)` ends a drain (0.10); see
[Restarting the servers behind the proxy](#restarting-the-servers-behind-the-proxy).
A change that removes an endpoint also ends its drain (0.8, D-082): added back
later, it comes as a new endpoint, with a slow-start ramp when the pool has
one.

---

## Draining and restarts

`Running::drain(within)` stops accepting, lets the exchanges in flight finish
within `within`, then stops and drops the proxy, which stops the health
checker and closes idle upstream connections. It returns serve-net's
`DrainReport`. In serve-net's words: the door closes, idle keep-alive
connections close at once, replies in flight carry `Connection: close`, and
whatever remains at the deadline is closed abortively. serve-net waits about
3 ms before draining, so connections accepted as the door closes are served.

`Running::wait` parks until the server stops. serve-net handles no signals
itself, and `Running` hands out no drain handle, so to stop on `SIGTERM`, have
the thread that holds the `Running` call `drain` when your signal handling
says so. A serve-net server of your own (with `Proxy::service()` mounted) has
`DrainHandle` for draining from another thread.

**Open WebSockets hold a stop until its deadline.** From 0.9 a client's
WebSocket gets a close frame and until the end of `within` to answer it
(250 ms before). Most clients answer at once. One that does not, such as a
laptop that went to sleep, keeps the whole stop waiting until `within` is
over. If you restart often and carry WebSockets, choose `within` as the
longest stop you accept, a few seconds for example, and remember that it also
bounds the ordinary requests still in flight.

Restarts without a dropped connection need the listening socket kept open
across the restart: serve-net's `ListenerSpec::inherited` (systemd socket
activation, Linux) or `ListenerSpec::handed_off`. `Proxy::serve_with` binds
its own socket, so use a serve-net server of your own for this (serve-net's
`docs/DEPLOYMENT.md`, "Restarting without dropping a connection"). Two rules
from there apply to a proxy:

- Start the new process with the same workers and caps as the old one, or
  more. While it starts it takes the old one's clients as well as its own, and
  a connection over its caps (the per-source cap, or the workers) is refused
  like any other.
- The new process starts with no health history: every endpoint's health is
  unknown again (see [At start](#health-checks-and-ejection)), drains made
  with `drain_endpoint` are gone, and pooled connections are new.

### Restarting the servers behind the proxy

One server at a time (0.10):

1. `drain_endpoint(pool, addr)`: no new requests go there.
2. `wait_drained(pool, addr, within)`. On `Empty` nothing of this proxy runs
   there any more, and nothing will start until step 4; its `attempts` say how
   everything sent there ended (see
   [What became of every request](#what-became-of-every-request)). On `Left` the time was
   up: wait again, or stop the server and lose that many requests and
   WebSockets.
3. Replace the server and start it.
4. `restore_endpoint(pool, addr)`. In a pool with active checks the server
   takes traffic once it has passed them; without them it takes traffic at
   once, so wait until it answers before you restore it.

A healthy server is back to its full share of requests that can be sent again
after one good answer, and of all others after five. With `slow_start` the
ramp comes on top: whichever takes longer decides. Until the first answer it
gets one request at a time, so that takes one turn of the balancer and the
time of one request. See [Health checks and ejection](#health-checks-and-ejection).

How long that takes, from `restore_endpoint` until the server gets nine tenths
of its fair share. Measured in CI on 2027-01-01 with four servers, eight
clients, and three uploads in ten requests, all on one machine; the median of
15 restarts (3 with the slow start), and the shortest and longest:

| | Linux, reads | Linux, uploads | Windows, reads | Windows, uploads |
|---|---|---|---|---|
| no slow start | 0.7 ms (0.2 to 1.4) | 5.7 ms (3.9 to 333) | 20 ms (12 to 359) | 40 ms (17 to 736) |
| `slow_start` of 4 s | 2.5 s (2.2 to 2.6) | 2.6 s (2.6 to 2.8) | 2.4 s (2.4 to 2.5) | 2.5 s (2.3 to 2.7) |
| no slow start, `max_unproven(0)` | 0.5 ms (0.2 to 1.6) | 1.6 ms (0.2 to 305) | 2.8 ms (0.7 to 606) | 5.5 ms (1.0 to 542) |

So a healthy server waits milliseconds, in the worst restart of these under a
second, and a slow start is what takes time: it reaches nine tenths after about
six tenths of its length. The last row has the rule for unproven servers off.
It takes requests, not a fixed time: in a pool with little traffic it takes as
long as five answers do. The test machines are shared, and the longest times
are in the runs without the rule too.

What to know:

- WebSockets do not end by themselves. An application that wants a quick
  restart closes them when it is told to stop.
- Each proxy counts only its own requests. With two proxies in front, drain
  and wait on both.
- An endpoint listed in two pools is drained and counted in each of them.
- The health checker goes on checking a draining server. Its connections are
  not in the count.
- A request that is on an older configuration, where every endpoint drains by
  now, gets a 503. That takes a change that adds an endpoint and a drain of
  all the old ones within one request's time; a few seconds between the two
  avoid it.

`ready()` tells a supervisor or a load balancer in front whether this proxy is
fit to serve: it listens, and every pool has a healthy endpoint. It is false
before `serve` and while `Running::drain` runs.

---

## Discovery and the allowlist

A pool can take its endpoints from a `Discovery` source instead of a fixed
list (feature `client`):

- `StaticDiscovery::new(endpoints)`: a fixed set.
- `DnsDiscovery::new(host, port, refresh)`: every address the name resolves to
  through the system resolver, one endpoint each, asked again every `refresh`
  (clamped to 1 s to 1 h). They are kept in the order of their addresses, so
  a resolver that rotates its answers changes nothing (0.9.1).
- Your own type implementing `Discovery`. `refresh_every` returning `None`
  means it is asked at build and reload only.

A pool with a discovery source may list no endpoints of its own; static ones,
if any, are replaced by the first answer. Refreshes run on the health checker
thread. A refresh that changes nothing changes nothing; one that changes the
set is a live change, with the rules above. A source that fails, or gives
nothing inside the allowlist, leaves the pool as it was and calls
`Observer::discovery_failed`: a pool never empties itself on a bad answer
(D-053).

The allowlist (`Pool::discovery_allow`, T-20):

- **Without ranges**, every discovered address is kept except loopback,
  link-local (where cloud metadata services live), unspecified, multicast, and
  broadcast, and the IPv4-mapped IPv6 forms of those. Name those ranges to
  allow them.
- **With ranges**, only addresses inside them are kept, and no host names,
  since a name cannot be checked.
- Without ranges, host names from discovery are kept and resolved each time
  the proxy connects, and the addresses they resolve to are held to the same
  refusal (0.8, D-079): a name that resolves only to special addresses fails
  to connect (502). With ranges, names are refused outright. A custom
  `ProxyBuilder::connector` dials as it chooses and is not checked.
- A range that does not parse refuses the build (`Inconsistent`). A range with
  bits set past its prefix (`10.1.0.0/8`) is refused, since it is almost always
  a typo for a narrower one (D-055).

```rust
use std::time::Duration;
use proxy_net::client::DnsDiscovery;
let pool = proxy_net::Pool::new(Vec::<&str>::new())
    .discovery(DnsDiscovery::new("app.internal", 8080, Duration::from_secs(10)))
    .discovery_allow(&["10.0.0.0/8"]);
# let _ = pool;
```

The cost is per refresh only.

---

## Servers behind a Unix socket

Since 0.10, on Linux, macOS, and the BSDs. An application on the same host can
listen on a socket in the file system instead of a port, so that no other user
of the host can reach it past the proxy:

```rust
use proxy_net::{Pool, UnixPeer};
// The account the application runs as: `id -u app`.
let pool = Pool::new(["unix:/run/app/http.sock"]).unix_peer(UnixPeer::user(990));
# let _ = pool;
```

`unix_peer` is required: the proxy refuses to build a pool with a socket that
does not say who listens there. `UnixPeer::user(uid)` names the user,
`.group(gid)` adds the group, and `UnixPeer::any()` asks for nobody in
particular.

- The system says which user listens. That is checked for every new
  connection, WebSockets and health checks included, before the first byte. If
  it is another user, the connection is closed, nothing was sent, and the
  attempt ends with `UpstreamPeer`: the client gets a 502 or the request goes
  to another endpoint, and it counts against the endpoint's health.
- When a live change names another user, connections made before it are not
  used again. A request that is under way ends on the one it has.
- A socket that an init system opens and hands to the application (socket
  activation) belongs to the init system's user, usually root:
  `UnixPeer::user(0)`.
- The path is absolute and at most 103 bytes, 107 on Linux. The proxy needs
  write permission on the socket and search permission on its folders.
- Use `UnixPeer::any()` only for a folder that no untrusted user can write to:
  whoever can, may put a socket of their own in its place.
- There is no TLS over a socket; the two together are refused.
- Discovery never adds a socket, whatever its source answers.
- `HostHeader::Endpoint` and the health check send `Host: localhost`, unless
  the endpoint has a `server_name` or the check a host of its own.
- On Linux a connect waits for a listener whose queue is full, up to the
  `connect` timeout. macOS and FreeBSD refuse it at once.
- Windows has such sockets but does not say who listens, so the pool is refused
  there.
- Cost: one question to the system per new connection, none per request on a
  kept one.

---

## TLS to upstreams

`Pool::tls(UpstreamTls)` (connecting needs feature `tls`; building it needs a
C compiler, see [`PLATFORM-NOTES.md`](./PLATFORM-NOTES.md)):

| Setting | Default | Meaning |
|---|---|---|
| roots | the Mozilla roots | `roots_pem(pem)` trusts only the PEM roots given |
| `server_name` | the endpoint's host name, otherwise its address | one SNI and checked name for every endpoint |
| `client_certificate` | none | a client chain and key, PEM |

- The certificate is always verified. No request is sent before the handshake
  verifies (T-19).
- To pin, trust a private CA that signs nothing else with `roots_pem`: tls-net
  has no SPKI pins yet (G-13).
- ALPN offers `http/1.1`.
- A pooled TLS connection is reused only when its probe says it is open with
  nothing waiting (D-050).
- A pool with TLS settings and no `tls` feature, roots that do not parse, or a
  client certificate that does not load refuse the build.
- Cost: a TLS handshake per new connection. Connection reuse (`max_idle`,
  `idle_timeout`) is what keeps it off most requests.

---

## The PROXY protocol to upstreams

`Pool::proxy_protocol(ProxyProtocol::V1)` or `ProxyProtocol::v2()` sends a
PROXY header at the start of each upstream connection, written by net-io's
encoders: the client's address and the listener's. `v2()` adds the request's
`Host` as the authority TLV and a CRC32C. Health checks send a `LOCAL` (v2) or
`UNKNOWN` (v1) header.

A pool with the PROXY protocol never reuses a connection, since the header
names one client (D-043). Every request to such a pool opens a new
connection, so it pays a connect (and a TLS handshake with TLS) per request,
and the v1 encoder allocates once per new connection (G-10).

---

## The WebSocket bridge

Feature `ws`, turned on per route with `Route::websocket(true)`. An upgrade on
any other route is refused.

- serve-net terminates the client's WebSocket; ws-net opens a new one to the
  upstream, offering the client's subprotocols and no extensions. Every
  message is parsed on one side and written again on the other (T-11); the
  cost is one parse and one write per message.
- An upgrade runs the same request checks as any request before anything is
  opened (D-056). The upstream request's fields are rewritten as for any
  request, and the PROXY header is sent when the pool has one.
- The client gets its 101 only after the upstream's genuine 101 with the
  accept key for the key the proxy sent. Anything else answers 502.
- Toward a pool with TLS (`wss`) the certificate is verified before the
  upgrade is sent. The bridge's two threads share the TLS state under one
  lock: one lock per message and one copy of each record's plaintext (D-058).
- A server that answers every upgrade with an error is not taken out for it
  (0.10): an error is an answer, as for any request. Give servers of WebSockets
  an active check whose path fails when the application behind it does.
- Subprotocol names the upstream chooses are kept for the life of the process,
  at most 64 distinct names; past that an upgrade answers 502 (D-049).
- permessage-deflate is not negotiated with either side (D-064).
- serve-net cannot yet close a client's WebSocket from outside a callback, so
  an upstream close reaches the client at its next message, or when
  `tunnel_idle` (300 s) ends the connection (G-14).
- Each open tunnel holds a serve-net worker for the client connection and one
  pump thread. Count tunnels in `Inbound::workers`.
- The bridge picks an endpoint through the pool's balancer and records the
  outcome in its health, but dials the upstream itself: a connector set with
  `ProxyBuilder::connector` is not used for upgrades.

---

## Request ids

`ProxyBuilder::request_id(name)` (off by default) names the field that
carries a request id. A client's value is kept when it is a token of 1 to 64
bytes, so upstream logs can join on a caller's id; otherwise the proxy writes
32 hex characters from a per-process keyed counter. The id is unique per
process, not secret (D-052).

---

## Forwarding headers

Every field in `FORWARDING_SET` that a client sent is always removed:
`forwarded`, `x-forwarded-for`, `x-forwarded-proto`, `x-forwarded-host`,
`x-forwarded-port`, `x-forwarded-prefix`, `x-real-ip`, `x-client-ip`,
`true-client-ip`, `x-original-forwarded-for` (T-3). `strip_header` adds
others, such as `CF-Connecting-IP`. The proxy then writes its own from the
client address serve-net resolved.

| `Forwarded` setting | Writes |
|---|---|
| `both()` (default) | `Forwarded` and `X-Forwarded-For`, `-Proto`, `-Host` |
| `standard()` | `Forwarded` (RFC 7239) only |
| `x_forwarded()` | `X-Forwarded-For`, `-Proto`, `-Host` only |
| `off()` | nothing |
| `.by(ByNode)` | adds `by=` to `Forwarded`: `Listener` or an obfuscated name (`_` then letters, digits, `.`, `_`, `-`). Not with `x_forwarded()` or `off()` |

**Rebuild mode** (the default) replaces the whole chain with one hop: the
client serve-net resolved.

**Append mode** (`.append_trusted()`) keeps what trusted proxies in front
added: when the inbound side walked trusted proxies to find the client, the
last that many elements of the incoming `Forwarded` and `X-Forwarded-For` are
kept and the socket peer is added; nothing a client wrote before them
survives (D-054). A chain that does not parse, or a direct client, is
replaced as in rebuild mode. A kept chain leaves room for this hop: past 15
entries it keeps the first (the client the outermost trusted proxy saw) and
the most recent, so neither header exceeds 16 entries (D-075).

Which proxies are trusted is the inbound side's configuration: with
`Proxy::serve_with`, `Inbound::ingress` (0.8, D-080); in a serve-net server of
your own, its listener's ingress (serve-net's `docs/DEPLOYMENT.md`). With
neither, every client is direct and append mode writes what rebuild mode
writes. serve-net refuses a listener that trusts a front end on a public
address.

The host in each `Forwarded` element is quoted unless it is a token, so a
client's `Host` cannot add an element (D-073). `Via: 1.1 <pseudonym>` is added
to requests and responses; `no_via` removes it and loop detection with it.
`frame_facts(true)` adds a `proxy-frame` field stating how each upstream
request was framed (off by default; a client's `proxy-frame` is always
removed). Writing the head again costs about 240 ns for 6 fields.

---

## What became of every request

Since 0.10 every request and every attempt at a server that is over is in
exactly one counter.

`ProxyHandle::stats().requests`, for all requests the proxy was shown:

| Counter | The request |
|---|---|
| `answered` | got the whole answer, whatever its status; or its WebSocket opened |
| `refused` | was turned away by the proxy or the inbound server; no server was asked |
| `failed` | got an error from the proxy, or an answer cut short with its connection closed; also an upload that is malformed or stops early |
| `left` | its client left before the answer was complete |

`EndpointHealth::attempts`, per server, and in `Drained::Empty` when a server
has emptied:

| Counter | The attempt |
|---|---|
| `answered` | was answered in full, or with a status for which the request went elsewhere |
| `cut` | was answered in part: the server broke off, or a limit of the proxy was reached |
| `repeated` | was sent, not answered, and sent again |
| `lost` | was sent, not answered, and not sent again |
| `unsent` | sent nothing: no connection, or the request could not be written |
| `abandoned` | was given up: the client left, or the inbound server ended the request |

What to know:

- After a restart, look at `lost` and `cut` of the server that emptied. Both 0
  means that no request was harmed by it as far as the proxy can tell.
- This is the proxy's half. Whether the server worked on a `lost` request only
  the server knows: it may have stored an order and failed to say so.
- `started` minus all the others is what runs now (`running()`).
- `unaccounted` is for an ending the proxy cannot name. It is always 0; any
  other value is a fault in the proxy, and worth a report.
- A worker that waits for a server does not see that its client left. Such a
  request ends with the server's answer or the time limit.
- The counters start at 0 with the process and run across live changes. An
  endpoint that was removed and added back starts again at 0, unless
  something still ran on it.
- The cost is a few additions in memory per request, no allocation. Measured
  with a loop that counts five million requests and does nothing else: 26 ns
  per request on a Windows desktop and 14 to 39 ns in CI with one thread. The
  worst case is two threads doing this at once on one endpoint: 78 to 114 ns,
  and 100 to 225 ns in CI. Requests that also use the network rarely count at
  the same moment.

## What to watch

**Counters.** `ProxyHandle::stats()` returns `ProxyStats`; the counters run
across reloads.

| Counter | What it counts | What to look for |
|---|---|---|
| `exchanges` | exchanges started | the request rate |
| `succeeded` | exchanges that relayed a whole response | |
| `failed` | exchanges that failed: an error answer, or a response cut short | a rise means upstream trouble; the observer says which class |
| `retries` | retries granted | close to the budget means a pool is failing |
| `refused` | requests the proxy refused before forwarding (404, 421, 400, 405, 508); `requests.refused` also has those serve-net turned away | a rise can be a misrouted client, a stale route, or probing |
| `desyncs` | upstreams that left bytes after a complete response | any at all: see [Troubleshooting](#troubleshooting) |
| `requests` | how the requests ended (0.10) | see [What became of every request](#what-became-of-every-request) |

**Health.** `ProxyHandle::health()` returns a `HealthSnapshot`: per pool, per
endpoint, its `state` (`Unknown`, `Healthy`, `Unhealthy`, `Ejected`,
`Draining`), whether the balancer may pick it now (`eligible`), exchanges in
flight (`active`), open and idle connections (`open`, `idle`), its latency
estimate (`latency_ns`), its slow-start share (`ramp`), its adaptive
limit when on (`adaptive_limit`), and whether it answers far more server
errors than the others (`failing`, 0.9.1). It is read without locks except the
connection counts (one short lock per endpoint). `is_eligible(pool, id)`
answers for one endpoint.

**Events.** An `Observer` (set with `ProxyBuilder::observer`) gets one call
per event. Methods run on the exchange's thread, so keep them short: count,
or hand off to a channel.

| Method | When |
|---|---|
| `route_matched(route, pool)` | a request matched a route |
| `endpoint_picked(pool, endpoint, attempt)` | the balancer picked an endpoint |
| `connected(endpoint, took, reused)` | a connection is ready, pooled or new |
| `retry(endpoint, class, attempt)` | an attempt failed and the exchange retries |
| `response_head(endpoint, status, waited)` | the response head arrived |
| `finished(&Finished)` | an exchange ended (each exactly once): route, pool, endpoint, status, failure class, attempts, bytes up and down, time taken |
| `health_changed(pool, endpoint, from, to)` | an endpoint's health changed |
| `health_checked(pool, endpoint, passed, took)` (0.8) | an active check ended, with its result and how long it took |
| `health_check_discarded(pool, endpoint, late)` (0.9) | that check noticed its timeout only `late` after the deadline, so it does not count |
| `refused(class)` | a request was refused before forwarding |
| `desync(endpoint, leftover)` | an upstream left bytes after a complete response |
| `response_outlier(route, bytes, mean)` | a response far larger than the route's usual |
| `discovery_failed(pool, why)` | a discovery source failed, or gave nothing inside the allowlist |

Worth an alert: any `desync`; `health_changed` to `Ejected` or `Unhealthy`;
a pool with no eligible endpoint; `discovery_failed`; `response_outlier`.

`Finished` borrows (`pool: &str`, `endpoint: Option<&EndpointAddr>`), so
reporting copies nothing; an observer that keeps them copies what it keeps.

---

## The adaptive concurrency limit

`PoolLimits::adaptive_concurrency(true)` (experimental, off by default) gives
each endpoint a gradient concurrency limit below its cap (idea I-5). It grows
while recent latency (the time to the response head, so a client that reads
slowly does not count) stays within a quarter of the lowest recently seen and
shrinks in proportion when latency rises; the last window of every 32 runs at
half the limit, so the endpoint's queue drains and the floor stays honest. A
request past the limit is answered 503 at once (`Breaker`, with
`Retry-After: 1`), which does not count against the endpoint's health. The
current limit is `EndpointHealth::adaptive_limit`.

Why it is off by default (D-068): in the socket sweep in
[`PERFORMANCE.md`](./PERFORMANCE.md), with clients that wait after a 503 it
kept 95 to 100% of throughput and cut p99 by up to 86% past an endpoint's
knee; with clients that retry a 503 at once, every refusal became another
request and cost up to 60% of throughput on a busy machine. The default must
not depend on client behaviour. Turn it on for a pool whose clients honour a
503.

Cost: one compare-and-swap to admit, a few relaxed atomics per finished
attempt (skipped under contention), and about 60 bytes per endpoint.

---

## Memory per exchange

Measured by `tests/memory.rs`: the proxy's live heap with 64 requests held at
the origin, against the idle proxy's. Thread stacks are not heap.

| Client read buffer | Heap per active exchange | Of which |
|---:|---:|---|
| 16 KiB (default) | 27.3 KiB | the client connection's read buffer 16 KiB, http-net's buffers 4 KiB each side, serve-net's connection 1 KiB, the rest under 1 KiB each |
| 4 KiB (`Inbound::read_buffer(4096)`) | 15.3 KiB | the same with a 4 KiB read buffer |

On top of that:

- a request body held before forwarding, up to `request_buffer` (64 KiB by
  default), and a response step, up to `relay_buffer` (64 KiB by default);
- buffers each worker keeps between exchanges: up to three field lists and
  three byte buffers, each freed past 16 KiB, so at most about 100 KB per
  worker and typically a few KB (D-059);
- a thread and its stack per open client connection, and per bridged
  WebSocket a pump thread.

The default read buffer stays 16 KiB (D-067): 4 KiB reads halve upload
throughput per connection, and blocking workers hold at most a few hundred
connections, so the saving is a few MB per proxy.

---

## Troubleshooting

Error answers name a class only, never an address (T-18). A failure after a
response byte went to the client closes the client connection instead of
answering.

| Status | Class | What it means |
|---|---|---|
| 400 | `Refused(AmbiguousPath / BodyNotAllowed / InvalidField)` | the path policy refused the path (`..`, `%2f`, `\`, `%00`, `;` in a prefix route); a body on `GET`, `HEAD`, `OPTIONS`, `TRACE`, or `DELETE` on a route that does not allow it; or a `Connection` field that is not a list |
| 404 | `Refused(NoRoute / UnknownHost)` | no route serves the host (421 with `UnknownHost::Misdirected`), or a route serves the host but not the path or method |
| 405 | `Refused(Method)` | `CONNECT` (never forwarded), `TRACE` on a route that does not list it, or, on a WebSocket route, an upgrade that is not a WebSocket `GET` |
| 413 | `Limit(RequestBody)` | the body is over `max_request_body` |
| 501 | `Refused(Protocol)` | the request came over HTTP/2, which is not supported (0.9); only on a serve-net server of your own that offers it |
| 502 | `Connect`, `Tls` | the upstream could not be reached, or its certificate did not verify |
| 502 | `UpstreamPeer` | another user than `Pool::unix_peer` names listens on the Unix socket; nothing was sent to it (0.10). Look at who owns the process before you change the setting |
| 502 | `UpstreamReset`, `UpstreamProtocol` | the upstream closed early or answered with something that did not parse strictly, ambiguous framing included |
| 502 | `UpstreamStatus` | the upstream answered a status in `Retry::on_status` and the retries ran out |
| 502 | `Limit(ResponseBody / ResponseHead)` | the response is over `max_response_body` or `max_response_head` |
| 502 | | a response with more than 64 fields (serve-net writes at most 64, G-4); a WebSocket upstream without a valid 101; a 65th distinct subprotocol name |
| 503 | `Limit(Exchanges)` | `max_exchanges` exchanges were already in flight (0.8). Sent with `Retry-After: 1` |
| 503 | `NoEndpoint` | no endpoint of the pool is eligible: all ejected, unhealthy, or draining, and the pool is not below its panic threshold |
| 503 | `Breaker` | every connection place of the endpoint stayed taken for `pending_timeout`, `max_pending` requests were already waiting, or the adaptive limit refused it. Sent with `Retry-After: 1` |
| 504 | `Timeout(Connect)` | the connect took longer than `Timeouts::connect`; retried |
| 504 | `Timeout(ResponseHead / ReadIdle / WriteIdle / Total)` | the upstream did not answer, or stalled, within that timeout; never retried |
| 508 | `Loop` | `Via` already names this proxy's pseudonym. Either a real loop, or two proxies in a chain with the same pseudonym (the default `proxy-net`): give each its own with `via` |

Every 502 and 504 counts against the endpoint's health except the response
limits, the answer to a response with more than 64 fields, and the cases under
"What counts" in [Health checks and ejection](#health-checks-and-ejection);
503s and refusals do not.

**Desync reports.** An upstream that leaves bytes after a complete response
is desynchronised, or not speaking HTTP/1.1 as it framed (idea I-2). The
client gets the complete response; the upstream connection is closed and
never reused, `ProxyStats::desyncs` goes up, `Observer::desync` gets the
endpoint and the number of bytes left, and the failure counts against the
endpoint's health. Any desync is worth a look at that upstream and at
anything between it and proxy-net: it is how a response desync (T-2) shows.

**`response_outlier`.** Each route keeps a moving mean of its response sizes
(weight 1/32). Once a route has had 100 responses, one over 8 times the mean
and over 64 KiB is reported to `Observer::response_outlier(route, bytes,
mean)` (idea I-4). It reports and never blocks. It can mean exfiltration, a
confused upstream, or a route whose responses vary widely by nature. It costs
three relaxed atomic operations per exchange and 16 bytes per route.

**Connections from a load balancer closed as they arrive.** The per-source cap
(16) is closing them: raise `Inbound::max_per_source`.

**A mounted `ProxyService` stalls other connections.** The server has reactor
workers. The service waits on the upstream inside serve-net's call, so it
needs `Workers::blocking`.

**Uploads over 1 MiB refused in a serve-net server of your own.** serve-net's
default body limit is 1 MiB: raise it to at least `Limits::max_request_body`.

**The upstream logs show the load balancer's address as the client.** The
listener takes every client as direct: name the balancer with
`Inbound::ingress` (0.8); see [Forwarding headers](#forwarding-headers).

<br>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>JAMES GOBER.</strong></sup>
</div>
