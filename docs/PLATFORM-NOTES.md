<h1 align="center">
        <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br><b>proxy-net</b><br>
    <sub><sup>PLATFORM NOTES</sup></sub>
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

> What differs between operating systems when running proxy-net, what the
> transport and the inbound engine underneath imply for a proxy, and what each
> build needs. Version `0.10.0`; what changed in 0.8 or later is marked (0.8), (0.9), or (0.10). The transport's own notes are net-io's
> `docs/PLATFORM-NOTES.md`, and the inbound engine's are serve-net's
> `docs/PLATFORM-NOTES.md` and `docs/DEPLOYMENT.md`; this file says what in
> them matters for a proxy. How to run one is in
> [`OPERATIONS.md`](./OPERATIONS.md).

## Contents

- [Every platform](#every-platform)
- [Linux](#linux)
- [macOS](#macos)
- [FreeBSD](#freebsd)
- [Windows](#windows)
- [Targets and `no_std`](#targets-and-no_std)

---

## Every platform

- **Tested on.** CI runs every test on Linux, macOS, and Windows, on Rust
  stable and 1.85 (the MSRV), with default, all, and no default features. The
  24-hour soaks ran on Linux and on Windows ([`SECURITY.md`](./SECURITY.md)).
- **One copy of each network library.** From 0.9 net-io, http-net, and ws-net
  are each in the build once, shared with serve-net. With the `ws` feature
  parse-net is there twice: 0.7.0, which http-net pins and proxy-net uses, and
  0.9.3 for ws-net. No type crosses between the two (PLAN G-7).
- **Blocking workers.** The service waits on the upstream inside serve-net's
  call, so it needs serve-net's blocking driver until serve-net can park a
  streamed reply (PLAN G-1, D-005). The blocking driver serves each connection
  on one thread of net-io's pool for as long as the connection is open, idle
  keep-alive included. `Proxy::serve` starts 256; `Inbound::workers` sets
  another number. Size it for connections, not for CPUs.
- **Threads in a running proxy.** The blocking workers; net-io's accept thread
  for the listener; one health checker thread (`proxy-net-health`); and, with
  `ws`, one pump thread per bridged WebSocket (`proxy-net-ws`). net-io gives
  its pool threads 256 KiB stacks; the proxy's own threads take the standard
  library's default stack size.
- **Thread switching costs throughput.** With 64 connections on 4 CPUs the
  blocking workers switch threads where nginx and HAProxy run one event loop
  per CPU ([`PERFORMANCE.md`](./PERFORMANCE.md)). The reactor path closes this
  and waits on serve-net G-1 and net-io G-11 (D-065).
- **Caps.** With no `Inbound::max_connections`, serve-net's soft cap on the
  blocking driver is three quarters of the pool: 192 of 256 threads (224
  before 0.9). Connections above it get the busy refusal; the other threads
  write those. As the pool fills, serve-net
  shortens keep-alive and then closes it, so clients see more new connections
  under load. The per-source cap is 16 connections per IPv4 address or IPv6
  /64 by default (`Inbound::max_per_source`).
- **Descriptors.** At build, net-io checks that `max_connections + 2 x workers
  + 32` descriptors fit under the process limit (`RLIMIT_NOFILE` on Unix) and
  refuses the configuration otherwise, naming what it has and needs. Upstream
  connections need descriptors on top of that: one per open upstream
  connection, in use or idle (up to `PoolLimits::max_idle`, 32 per endpoint by
  default).
- **Short connections and ports.** Many short connections from one host can
  exhaust the ephemeral port range with `TIME_WAIT` entries on the side that
  closes first (net-io's notes). For a proxy, that side is often the proxy's
  host: it closes idle upstream connections after `PoolLimits::idle_timeout`,
  which is kept below the upstream's own keep-alive, and a pool with the PROXY
  protocol, or with `max_idle(0)`, opens and closes a connection for every
  request. A connect that fails for want of a port is a `Connect` failure (502)
  and counts against the endpoint's health. Keep connection reuse on where the
  pool allows it.
- **Upstream sockets.** `TcpConnector` connects through net-io with the system
  resolver for host names and happy eyeballs when a name has several
  addresses; it sets no socket buffer sizes. The WebSocket bridge dials the
  upstream with the standard library's `TcpStream`, trying each address in
  turn, with `TCP_NODELAY` on.
- **Unsafe code.** proxy-net has none (`#![forbid(unsafe_code)]`); everything
  that touches the operating system is in net-io.

---

## Linux

- **Backlog.** The kernel caps `listen`'s backlog at `net.core.somaxconn`
  (4,096 since 5.4, 128 before). serve-net asks for 1,024 by default. Raise
  the sysctl for large accept bursts.
- **SYN floods** are the kernel's job (SYN cookies); net-io sees only completed
  handshakes.
- **No SIGPIPE.** net-io sends with `MSG_NOSIGNAL`, so a peer that disappears
  mid-write is a reset, never a signal.
- **Reads.** On the blocking driver a read waits under `SO_RCVTIMEO`, after a
  `poll` before an exchange's first receive. A keep-alive round trip on the
  client side is three system calls (`poll`, `recv`, `send`).
- **Port reuse.** `SO_REUSEADDR` is on by default for listeners, so a
  restarted proxy binds again without waiting for `TIME_WAIT`.
- **Restarts.** systemd socket activation (`ListenerSpec::inherited`) works on
  Linux only, and `SystemdNotify` likewise. Both need a serve-net server of
  your own with `Proxy::service()` mounted; `Proxy::serve_with` binds its own
  socket. serve-net handles no signals: map `SIGTERM` to a drain yourself.
- **WSL 2.** On the Windows desktop in [`PERFORMANCE.md`](./PERFORMANCE.md),
  thread wake-ups under WSL 2 cost far more than on Windows, and the
  one-connection numbers there are not representative (74 us at p50 direct,
  without the proxy). At 64 connections proxy-net served 431,000 requests per
  second there.
- **A signal handler for wake-ups.** net-io installs a handler that does
  nothing on the highest realtime signal that has none, once per process, and
  uses it to wake a blocking worker out of a receive (net-io 0.8.13, in
  proxy-net from 0.9). It never replaces a handler, so a program that uses
  that signal installs its own first.

---

## macOS

- **Waits.** Sockets stay non-blocking and every receive waits in `poll` first:
  a keep-alive round trip is three system calls.
- **No SIGPIPE.** Each socket net-io creates or accepts gets `SO_NOSIGPIPE`.
- **Descriptors.** A stock macOS shell allows 256 descriptors (serve-net's
  notes). By net-io's rule above, 256 workers alone need more than that, so
  raise `RLIMIT_NOFILE` (`ulimit -n`) before starting a proxy with the default
  workers, or start it with fewer.
- **Backlog.** Capped by `kern.ipc.somaxconn`; the effective value is not
  readable per listener.
- **Restarts.** `ListenerSpec::handed_off` works; systemd sockets do not.

---

## FreeBSD

- net-io builds on FreeBSD and follows the macOS model: non-blocking sockets,
  `poll` before every receive on the blocking pool, and `SO_NOSIGPIPE` on each
  socket net-io creates or accepts.
- proxy-net's CI does not run on FreeBSD, and serve-net's platform notes cover
  Linux, macOS, and Windows only. Treat FreeBSD as untested.

---

## Windows

- **Waits.** net-io never relies on `SO_RCVTIMEO` here: every socket in the
  blocking driver is non-blocking and every wait is `WSAPoll` on the socket
  and the worker's wake channel. A keep-alive round trip is three system calls
  (`WSAPoll`, `recv`, `send`).
- **Wake channels hold no port.** A worker's wake channel is an AF_UNIX
  connection from the process to itself (net-io 0.8.9, in proxy-net from 0.9).
  Before, each was a loopback UDP socket that held an ephemeral port. Where
  AF_UNIX is missing (before Windows 10 1803) the UDP socket is still used.
- **TIME_WAIT and loopback.** Windows drops a SYN whose four-tuple matches one
  of its own `TIME_WAIT` entries, before the listen queue sees it, so on a
  host with many short loopback connections a connect can sit in `SYN_SENT`
  and time out while the listener is idle; clients on such a host also run out
  of ephemeral ports (`WSAEADDRINUSE` on connect). net-io's notes give
  `TIME_WAIT` as 120 s; on the host that ran proxy-net's soak, every closed
  loopback connection waited 4 minutes in `TIME_WAIT` (D-071). For a proxy
  and its upstreams on one Windows host, keep connection reuse on, and expect
  a pool with the PROXY protocol (no reuse) to churn ports.
- **A refused connect takes 2 s.** Windows retries a SYN that a closed port
  answered with a reset, so a connect to a stopped upstream fails after about
  2 s (2.05 s measured on loopback), where Linux fails at once. Requests that
  picked the endpoint before its health check failed wait that long before
  they retry elsewhere (0.8, `tests/deployment.rs`). A connect timeout under
  2 s (`Timeouts::connect`, default 5 s) ends the wait sooner: a connect
  timeout is retried like a refusal. Size it above the slowest healthy
  connect, or healthy endpoints get retried too.
- **An overloaded host starves the checker.** Active checks run in turn on
  one thread. On a 4-vCPU Windows runner saturated by a debug build of the
  deployment test, that thread went 1.2 s without finishing a check, and
  single checks took 3.2 s and 5.2 s against a 250 ms timeout while the
  origins answered within a millisecond of receiving them: healthy endpoints
  failed checks, and the pool fell below its panic threshold. Linux and macOS
  runners under the same test did not show it. From 0.9 a check
  that notices its timeout long after the deadline does not count against the
  endpoint (D-090), and `Observer::health_check_discarded` reports it: a proxy
  that reports them needs more CPU.
- **What the soak saw.** The 24-hour Windows soak passed (524 million
  requests, none stuck, no unexpected status, live heap growth 6.2% over the
  second half) with 107 connects refused by the load generator's own port
  table, counted apart. Its harness keeps its own aborts to 0.1% and refused
  requests to 0.5% so that it measures the proxy, not the port table (D-071).
- **Send buffers.** Windows autotunes socket send buffers. On loopback a peer
  that never read absorbed 32 MiB before a send stalled, so the write timeout
  never fired (net-io's notes). For a proxy, a slow client then holds that
  much in the kernel before backpressure reaches the upstream. Internet-facing
  listeners on Windows should set a send buffer (net-io's example is 256 KiB)
  with `ListenOptions::send_buffer`, through serve-net's
  `ListenerSpec::listen_options`; `Inbound` does not set it, so mount
  `Proxy::service()` in a serve-net server of your own for this.
- **Backlog.** A plain `listen` backlog is capped at 200 pending connections;
  net-io asks with `SOMAXCONN_HINT`, which Windows holds to 65,535, so
  serve-net's default of 1,024 takes effect.
- **Exclusive binding.** Listeners use `SO_EXCLUSIVEADDRUSE`, so another
  process cannot bind the proxy's port over it. `SO_REUSEPORT` does not exist.
- **Restarts.** `ListenerSpec::handed_off` works; systemd sockets do not. The
  resets once seen in restarts on small Windows machines were the new server's
  caps refusing the old server's clients: start the new process with the same
  workers and caps, or more.
- **Inheritance.** Listening, dialed, and accepted sockets are not inherited by
  child processes.
- **Throughput.** On the Windows desktop in
  [`PERFORMANCE.md`](./PERFORMANCE.md), the connection pool change in 0.6
  (D-060) took 64 connections from 115,000 to 308,000 requests per second.

---

## Targets and `no_std`

- **Operating systems.** The `client` and `serve` features need net-io, which
  builds on Linux, macOS, FreeBSD, and Windows for x86_64 and aarch64. Other
  targets stop at a compile error that says so.
- **The `tls` feature** builds tls-net with aws-lc-rs as the crypto provider
  and the Mozilla roots (`webpki-roots`). aws-lc-rs builds C and assembly
  code, so the build needs a C compiler: gcc or clang on Linux, the Xcode
  command line tools on macOS, Visual Studio Build Tools or clang on Windows.
  On Windows x86-64, NASM is used when it is on `PATH`; without it, aws-lc-sys
  uses its prebuilt objects. Cross-compiling needs a C cross toolchain for the
  target (tls-net's `docs/PLATFORM-NOTES.md`). Without `tls`, nothing in
  proxy-net's build compiles C.
- **`no_std`.** With `default-features = false` the crate is the configuration
  types and the sans-IO core, and needs only `alloc` and 64-bit atomics. The
  balancers and the health table are lock-free and use 64-bit atomics, so a
  target without them cannot build it (D-025). CI builds the library for
  `aarch64-unknown-none` on stable and 1.85:

  ```text
  cargo build --lib --no-default-features --target aarch64-unknown-none
  ```

- **loom.** The balancers, the health table, and the retry budget are
  model-checked with loom under every interleaving it finds. loom is a
  dependency only under `--cfg proxy_net_loom` and never reaches a normal
  build (D-040). CI runs:

  ```text
  RUSTFLAGS="--cfg proxy_net_loom" cargo test --release --no-default-features --test loom
  ```

- **Fuzzing** runs on Linux (cargo-fuzz on nightly, `x86_64-unknown-linux-gnu`).

<br>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>JAMES GOBER.</strong></sup>
</div>
