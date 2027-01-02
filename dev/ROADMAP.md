# proxy-net - Roadmap

> Path from scaffold to a stable 1.0. Hard parts are front-loaded; each phase has hard exit criteria. One pull request per version, squash-merged after CI passes on every platform.
> Design and decisions: [`PLAN.md`](./PLAN.md). API contract: [`../docs/API.md`](../docs/API.md).
>
> **Anti-deferral rule:** no listed hard task moves to a later phase unless this file records the move and the reason.

## v0.1.0 - Scaffold (DONE, 2026-10-13)
- [x] Manifest, README, CHANGELOG, REPS, dual license, CI, deny, clippy, rustfmt, DIRECTIVES, ROADMAP, PLAN.

## v0.2.0 - Design lock (2026-11-19)
- [x] `Endpoint` and its parser; `EndpointAddr`.
- [x] `Route`, host and path patterns, the compiled `RouteTable` with shadowing refused at build.
- [x] `HeaderRule`, `HostHeader`, `PathPolicy` (settings and validation).
- [x] `Pool`, `Balance`, `HashKey`, `HealthCheck`, `Outlier`, `Retry`, `Timeouts`, `PoolLimits` (settings and validation).
- [x] `ProxyBuilder::{pool, route, unknown_host, limits, forwarded, strip_header, via, no_via, check, config}`, `Config`, `Limits`, `Forwarded`.
- [x] `ConfigError` with the item and reason of every refusal.
- [x] `docs/API.md` with the full API and the version of each item; README, PLAN, ROADMAP rewritten.
- [x] Tests: unit tests, `tests/config.rs`, `tests/routing.rs` (with a reference matcher).
- [x] Fuzz targets `endpoint`, `route_pattern`, `route_match`; CI fuzz smoke and `no_std` jobs.
- [x] James approves `docs/API.md` (merged as #2; GitHub release v0.2.0; not on crates.io, which waits for James).

## v0.3.0 - Core (2026-11-19)
- [x] `core::Tick`; balancers (round robin, least connections, P2C, Maglev with bounded load, random, first) with tiers.
- [x] Health table: passive outlier detection, ejection with backoff, panic threshold.
- [x] Retry eligibility and budget accounting.
- [x] Head rewriting: hop-by-hop removal, forwarding set, rules, `Host`, path rewrites, `Forwarded` and `X-Forwarded-*`, `Via`, loop detection.
- [x] Path safety checks; agreement checks (body on `GET`, `TRACE`, `CONNECT`).
- [x] `Exchange` state machine; `ErrorClass`, `ForwardError`.
- [x] Defence idea I-1 (`frame_facts`).
- [x] Tests: balance, health, forward heads, core-level attacks, property tests; fuzz `path_check`, `request_fields`, `exchange`.
- [x] Exit: `core` builds for a `no_std` target (`aarch64-unknown-none`, D-025); every 0.3 requirement tested.
- Moved to 0.4, with the reason in PLAN D-030: `ProxyBuilder::hash_key`.

## v0.4.0 - Forwarding (2026-11-19)
- [x] Dependencies: http-net 0.10, parse-net 0.7, net-io 0.8.1, serve-net 0.8.2.
- [x] `Connector`, `TcpConnector`, the connection pool, the upstream connection, the active health checker, breaker caps (endpoint caps with a bounded wait).
- [x] `ProxyBuilder::hash_key` (moved from 0.3, D-030).
- [x] `ProxyService`, `Proxy`, `Running`, Tier 1 `proxy`; streaming both ways; timeouts and retries; 100-continue (serve-net answers it), 1xx and trailers (dropped until serve-net G-2 and G-3); `Observer`; health and stats snapshots.
- [x] Defence ideas I-2 (desync tripwire) and I-3 (fresh connections for non-idempotent requests).
- [x] Tests: real-socket proxying, socket-level attacks, loom; fuzz `upstream_response`.
- [x] Exit: Tier 1 forwards real traffic on Linux, macOS, and Windows.
- Moved to 0.5, with the reason in PLAN D-042: slow start.
- Moved to 0.7, where idea I-6 builds it: the differential test against a second parser (the socket attack tests already parse everything the upstream receives with http-net).

## v0.5.0 - Feature complete (2026-11-19)
- [x] WebSocket bridge (`ws`), TLS to upstreams (`tls`), PROXY protocol to upstreams.
- [x] Slow start (moved from 0.4, D-042; built as ramps, D-051).
- [x] Append mode for forwarding headers, `by` nodes, request ids.
- [x] Live reload, draining, `Discovery` (static, DNS), the discovery allowlist.
- [x] Defence idea I-4; `docs/ARCHITECTURE.md`.
- [x] Tests: live changes, PROXY protocol, request ids, the bridge (T-7 and T-11), TLS settings; fuzz `forwarded_append`.
- Moved to 0.6, with the reason in PLAN D-048: `wss` upstreams through the bridge. It needs one thread to read and write the TLS stream, which is the reactor path 0.6 builds (or a split from tls-net, G-15). Plain `ws` upstreams are bridged now; a `wss` upstream answers 502, so nothing passes unencrypted by mistake.

## v0.6.0 - Optimisation (2026-11-19)
- [x] Benchmarks against nginx, HAProxy, Envoy, and Pingora (`benches/compare`, the Bench workflow, D-062); counting-allocator proofs (`tests/alloc.rs`: 42 allocations per request down to 10, bound 12); `docs/PERFORMANCE.md`.
- [x] Optimisation the benchmarks pointed to: buffers kept per worker (D-059), the connection pool's lock without system calls (D-060), and `Inbound` for the per-source cap that closed load-balancer traffic (D-061).
- [x] Idea I-5 as an experiment (D-063); OD-3 decided (D-064).
- [x] `wss` upstreams through the WebSocket bridge (moved from 0.5, D-048; built without the reactor, D-058).
- Moved, with the reason in PLAN D-065: the reactor path. serve-net G-1 and net-io G-11 are still open (serve-net 0.8.2 and net-io 0.8.1 are the newest on 2026-11-19); it comes in the first version after both close. This is a hard external dependency, not a deferral by choice.

## v0.7.0 - Hardening (2026-12-04)
- [x] 24-hour fuzz campaign per target (nine targets, `differential` included). Seven ran 24 hours with no findings. `forwarded_append` found a real bug after 2.5 hours (a client's `Host` could add a `Forwarded` element; fixed, D-073) and `differential` a fault in its oracle after 8 hours (fixed, D-074); both ran again on the fix from 2026-11-20 19:35 UTC. On that rerun `forwarded_append` found a second real bug after 35 minutes (a full trusted chain overflowed the 16-entry limit upstreams apply; fixed, D-075), and `differential` was interrupted at 7.8 hours with no finding when the machine's Linux environment was stopped. Both ran 24 hours on GitHub Actions at 57deb47, as a chain of five Long fuzz runs from 2026-12-03 01:12 UTC to 2026-12-04 02:18 UTC, with no findings (1.14 billion and 355 million inputs, D-076); the seven others ran 5.5 hours more on the same commit, with no findings (11.2 billion inputs).
- [x] 24-hour soak on Linux and on Windows on serve-net 0.8.3 (`benches/soak.rs`, D-071, D-072): both passed at e27f228 (590 and 524 million requests, live heap growth 4.4% and 6.2% over the second half).
- [x] The full attack suite: every threat T-1 to T-22 has a named test (`tests/attacks_suite.rs` adds T-8, T-9, T-12, T-16, T-18, T-19, T-21, T-22; D-069).
- [x] The multi-node test (`tests/multi_node.rs`: a chain, a loop, failover).
- [x] Idea I-6 (`tests/differential.rs`, the `differential` fuzz target; D-070).
- [x] `docs/SECURITY.md`.
- [x] Memory per active exchange: 27.3 KiB by default, 15.3 KiB with `Inbound::read_buffer(4096)`, under the 20 KiB target (`tests/memory.rs`, D-067).
- [x] Idea I-5 on sockets: it agrees with the simulation when clients back off on 503; shipped as an experimental opt-in, `PoolLimits::adaptive_concurrency` (D-068).
- [x] serve-net 0.8.3 fixes G-16: proxy-net moved to it and the two pipelined bridge tests run again (D-072).

## v0.8.0 - Alpha
- [x] A deployment end to end over real sockets, run by CI on Linux and Windows: the proxy behind a trusted front end, in front of serve-net origins behind a strict trusted-proxy ingress, with nodes failing checks, replaced, drained and stopped under steady traffic, and no request failing (`tests/deployment.rs`, D-084). It found and fixed a kept connection closed before answering that was not retried (D-085) and health checks that a strict origin refused (`HealthCheck::header`, D-086). This replaces waiting on a gateway deployment (D-078); a real one moves to 1.0.
- [x] `docs/OPERATIONS.md`, `docs/PLATFORM-NOTES.md`.
- [x] serve-net 0.10.1: one http-net in the build, and a response's declared length sent as a length (G-5; D-077).
- [x] Found while writing the operations guide, and fixed: a discovered name was not held to T-20's address refusal (D-079); `serve_with` could not trust a front end (`Inbound::ingress`, D-080); `Limits::max_exchanges` was not enforced (D-081); a drain outlived the endpoint's removal (D-082).
- [x] An upstream WebSocket close reaches the client at once (G-14, D-083).

## v0.9.0 - Current Libraries (DONE, 2027-01-01)
- [x] Current versions of our network libraries: serve-net 0.12.9, net-io 0.8.14, tls-net 0.13.1, ws-net 0.10.1 (D-089).
- [x] (Decided in D-090: left out, at most `fall` times in a row.) A check that returns long after its own deadline is evidence that the proxy's host starved the checker, not that the endpoint failed (seen on Windows CI: checks of 3.2 s and 5.2 s against a 250 ms timeout while the origins answered at once; `docs/PLATFORM-NOTES.md`). Decide whether such a check counts as no result instead of a failure, with a test that starves the checker; passive health still sees an endpoint that really fails.

## v0.9.1 - Balancing (2027-01-01)
- [x] The balancer and the adaptive limit measure the endpoint's time to the response head (D-096).
- [x] What is measured on an endpoint that stays survives a live change; discovered addresses and the hash table do not depend on listing order (D-094).
- [x] An endpoint that fails at once does not draw the traffic under least connections and power of two choices (D-095).
- [x] A response with more than 64 fields is reported as the 502 the client got.

## v0.9.2 - Live Changes (2027-01-01)
- [x] Live changes made at the same moment all hold (D-097).

## v0.9.3 - Upgrades (2027-01-01)
- [x] An upgrade that is not completed closes its upstream side at once (D-099).

## v0.10.0 - Unix-Socket Upstream and Rolling Restarts (2027-01-02)
Moved from 0.9 (D-092): it waits for three additions to net-io's `UnixConnection` (a connect with a timeout, a probe, the socket handed out), and the current libraries did not need to wait with it.
- [x] A Unix-socket upstream (D-088, D-104): an endpoint that is a socket path, dialed through net-io's `UnixConnection`, with the upstream's peer credentials checked against an expected user (and optionally group) before the first byte is written; a mismatch is an `UpstreamPeer` in the observer's `retry` and `finished`, never a fallback. An application that listens only on a Unix socket in a private folder, refusing other users, can then sit behind the proxy on a single host without opening a TCP port. Unix only; on Windows the endpoint kind is refused when the configuration is built.
- [x] The calls a rolling restart needs (D-093, D-100): `wait_drained(pool, endpoint, within)`, which says empty, how much is left when the time runs out, or that it cannot know; `restore_endpoint(pool, endpoint)`, which ends a drain and lets the health checks readmit the server; `ready()`, whether this proxy is fit to serve. They stand on one count per server that survives reloads and includes bridged WebSockets.
- [x] A server that was added or came back gets only requests that can be sent again, one at a time until its first good answer (D-102).
- [x] An account of how every request and every attempt at a server ended, and the exchange walked over every order of events (D-103). The server's own count beside it waits for serve-net.
- [x] The time a healthy server takes to reach its full share, measured in CI with and without a slow start, in `docs/OPERATIONS.md`.
- [x] The idle time starts again with each piece of a response (D-105).

Left for 0.10.1, each with its reason:
- [ ] `Inbound::request_timeout`: an upload through `serve` has serve-net's 30 s, with no setting for it. It adds to the API, and comes with an upload and a download end to end that take longer than the limit.
- [ ] `Timeouts::total` for an upload past `request_buffer`, measured from the moment the server had all of it.
- [ ] An upload past `request_buffer` gets a 502 when the connect is refused, though nothing was sent and the held part could go to another server. Old, and a test holds it to that on purpose; it needs a second look at what may be repeated.
- [ ] One failure counts twice when the retry budget refuses the retry. Old; it changes how soon servers are ejected, so it goes with the next two.
- [ ] What a 5xx says about a server, for one that is unproven and for the statuses in `Retry::on_status`: one rule for both, decided together with the item before.
- [ ] An answer that arrives before an upload is complete is lost when the server closes: net-io cannot read after a failed send. It needs a look for waiting bytes that `UpstreamIo` does not have yet.

## v0.11.0 - Beta
Moved from 0.9 (D-092): the API freezes after its last planned addition, and the soak and the review run on the frozen code. The freeze also waits for the event loop (G-11), which may change what a `Connector` has to offer.
- [ ] API frozen except for simplicity fixes; a 72-hour soak; an adversarial review with every finding fixed test-first.

## v1.0.0 - Stable
- [ ] The full audit and `docs/STABILITY-1.0.md`; a deployment in front of other servers used the API end to end (a gateway using proxy-net for its proxy and load-balancer roles, moved from 0.8 by D-084). A gateway needs this role once it runs several nodes; a single-node host needs the Unix-socket upstream first (D-088).

## After the freeze
- [ ] Plain TCP balancing as an optional feature (D-093): the same pools, balancing, and health checks, with connections counted instead of requests. It starts once net-io opens outgoing connections on its event loop (G-11), or with the limit stated: two threads per connection.
- [ ] Before hundreds of servers: active checks run one after another on one thread, so servers that hang, each for its full timeout, delay every other check.
