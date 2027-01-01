//! The proxy's service on a serve-net server of the program's own that also
//! speaks HTTP/2, which the proxy does not support. It refuses a connection
//! whose TLS handshake chose `h2`. Cleartext HTTP/2 looks like HTTP/1.1 to a
//! service, so there requests whose pieces take turns on one connection must
//! still never mix.

#![cfg(feature = "serve")]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proxy_net::core::{ErrorClass, RefusalKind};
use proxy_net::serve_net::net_io::{
    ConnectionInfo, TlsAcceptor, TlsCloseKind, TlsError, TlsEvent, TlsFailure, TlsInfo,
    TlsProgress, TlsSession,
};
use proxy_net::serve_net::{
    self, EngineChoice, Ingress, ListenerSpec, Profile, ProfileId, ProxySource, Server,
    TrustedProxies, Workers,
};
use proxy_net::{Observer, Pool, Proxy, ProxyBuilder};

/// Each answer's filler, more than the proxy relays in one piece.
const FILLER: usize = 300_000;

/// Every request the upstream got, as `METHOD path body`.
type Seen = Arc<Mutex<Vec<String>>>;

/// An upstream that answers with the request's body and then `FILLER` bytes
/// of the path's last letter.
fn upstream() -> (serve_net::Running, SocketAddr, Seen) {
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    let server = serve_net::http("127.0.0.1:0", move |req, reply| {
        let body = String::from_utf8_lossy(req.body_bytes()).into_owned();
        let line = format!("{} {} {body}", req.head().method_str(), req.path());
        log.lock().expect("log").push(line.clone());
        let letter = req.path().chars().last().unwrap_or('?');
        let filler = letter.to_string().repeat(FILLER);
        let _ = reply.text(200, &format!("{line}\n{filler}"));
    })
    .expect("upstream");
    let addr = server.local_addr().expect("addr");
    (server, addr, seen)
}

/// Every request the proxy refused.
#[derive(Clone, Default)]
struct Refused(Arc<Mutex<Vec<ErrorClass>>>);

impl Observer for Refused {
    fn refused(&self, class: ErrorClass) {
        self.0.lock().expect("log").push(class);
    }
}

fn proxy_to(upstream: SocketAddr) -> (Proxy, Refused) {
    let refused = Refused::default();
    let proxy = ProxyBuilder::new()
        .pool("app", Pool::new([upstream.to_string()]))
        .observer(refused.clone())
        .build()
        .expect("build");
    (proxy, refused)
}

/// The proxy's service behind a listener that takes cleartext HTTP/2 from a
/// trusted front end.
fn front(proxy: &Proxy) -> (serve_net::Running, SocketAddr) {
    let server = Server::builder()
        .listener(
            ListenerSpec::tcp("edge", "127.0.0.1:0").ingress(Ingress::Proxy(
                ProxySource::forwarded_for(TrustedProxies::loopback()),
            )),
        )
        .profile(Profile::new(ProfileId(0)).engine(EngineChoice::Http1OrH2ByPreface))
        .workers(Workers::blocking(16))
        .serve(proxy.service())
        .expect("serve");
    let addr = server.local_addr().expect("addr");
    (server, addr)
}

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RESET: u8 = 3;
const SETTINGS: u8 = 4;
const WINDOW_UPDATE: u8 = 8;
const END_STREAM: u8 = 1;
const END_HEADERS: u8 = 4;

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32).to_be_bytes()[1..].to_vec();
    out.extend([kind, flags]);
    out.extend(stream.to_be_bytes());
    out.extend(payload);
    out
}

/// A request's `HEADERS`, every field written out (no HPACK table, no
/// Huffman), its body still to come.
fn head(stream: u32, method: &str, path: &str) -> Vec<u8> {
    let mut block = Vec::new();
    for (name, value) in [
        (":method", method),
        (":scheme", "http"),
        (":path", path),
        (":authority", "app.test"),
        ("x-forwarded-for", "198.51.100.7"),
    ] {
        block.push(0);
        for text in [name, value] {
            block.push(text.len() as u8);
            block.extend(text.as_bytes());
        }
    }
    frame(HEADERS, END_HEADERS, stream, &block)
}

struct Client {
    sock: TcpStream,
    input: Vec<u8>,
    bodies: HashMap<u32, Vec<u8>>,
    ended: Vec<u32>,
}

impl Client {
    fn connect(addr: SocketAddr) -> Client {
        let mut sock = TcpStream::connect(addr).expect("connect");
        sock.set_read_timeout(Some(Duration::from_millis(200)))
            .expect("timeout");
        let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        // Windows wide enough that no answer waits for an update.
        let wide = (4u32 << 20).to_be_bytes();
        let mut initial_window = vec![0, 4];
        initial_window.extend(wide);
        hello.extend(frame(SETTINGS, 0, 0, &initial_window));
        hello.extend(frame(WINDOW_UPDATE, 0, 0, &wide));
        sock.write_all(&hello).expect("hello");
        Client {
            sock,
            input: Vec::new(),
            bodies: HashMap::new(),
            ended: Vec::new(),
        }
    }

    /// Sends `bytes` and leaves the server time to hand them to the service
    /// before the next ones arrive.
    fn send(&mut self, bytes: &[u8]) {
        self.sock.write_all(bytes).expect("send");
        std::thread::sleep(Duration::from_millis(30));
    }

    /// Reads until each of `streams` ended.
    fn finish(&mut self, streams: &[u32]) {
        let until = Instant::now() + Duration::from_secs(15);
        let mut chunk = [0u8; 16 * 1024];
        while !streams.iter().all(|s| self.ended.contains(s)) {
            assert!(Instant::now() < until, "ended: {:?}", self.ended);
            match self.sock.read(&mut chunk) {
                Ok(0) => panic!("closed; ended: {:?}", self.ended),
                Ok(n) => self.input.extend(&chunk[..n]),
                Err(_) => continue,
            }
            while self.input.len() >= 9 {
                let len = u32::from_be_bytes([0, self.input[0], self.input[1], self.input[2]]);
                let end = 9 + len as usize;
                if self.input.len() < end {
                    break;
                }
                let whole: Vec<u8> = self.input.drain(..end).collect();
                self.take(&whole);
            }
        }
    }

    fn take(&mut self, whole: &[u8]) {
        let (kind, flags) = (whole[3], whole[4]);
        let stream = u32::from_be_bytes([whole[5], whole[6], whole[7], whole[8]]);
        match kind {
            DATA => self.bodies.entry(stream).or_default().extend(&whole[9..]),
            SETTINGS if flags & 1 == 0 => {
                let _ = self.sock.write_all(&frame(SETTINGS, 1, 0, &[]));
            }
            _ => {}
        }
        let ends = matches!(kind, DATA | HEADERS) && flags & END_STREAM != 0;
        if ends || kind == RESET {
            self.ended.push(stream);
        }
    }

    fn body(&self, stream: u32) -> String {
        String::from_utf8_lossy(self.bodies.get(&stream).map_or(&[][..], |b| b)).into_owned()
    }
}

#[test]
fn test_requests_sharing_a_connection_are_each_forwarded_whole_and_once() {
    let (_up, up, seen) = upstream();
    let (proxy, _) = proxy_to(up);
    let (_server, addr) = front(&proxy);
    let mut c = Client::connect(addr);
    c.send(&head(1, "POST", "/a"));
    c.send(&head(3, "POST", "/b"));
    c.send(&frame(DATA, 0, 1, b"one-"));
    c.send(&frame(DATA, 0, 3, b"three-"));
    c.send(&frame(DATA, END_STREAM, 1, b"ONE"));
    c.send(&frame(DATA, END_STREAM, 3, b"THREE"));
    c.finish(&[1, 3]);

    for (stream, line, letter) in [(1, "POST /a one-ONE", "a"), (3, "POST /b three-THREE", "b")] {
        let want = format!("{line}\n{}", letter.repeat(FILLER));
        let got = c.body(stream);
        assert!(
            got == want,
            "stream {stream}: {} bytes, starting {:?}",
            got.len(),
            got.get(..40)
        );
    }
    let mut seen = seen.lock().expect("log").clone();
    seen.sort();
    assert_eq!(seen, ["POST /a one-ONE", "POST /b three-THREE"]);
}

#[test]
fn test_a_body_without_a_length_is_refused_where_none_is_allowed() {
    let (_up, up, seen) = upstream();
    let (proxy, refused) = proxy_to(up);
    let (_server, addr) = front(&proxy);
    let mut c = Client::connect(addr);
    c.send(&head(1, "GET", "/a"));
    c.send(&frame(DATA, END_STREAM, 1, b"smuggled"));
    c.finish(&[1]);
    let body = ErrorClass::Refused(RefusalKind::BodyNotAllowed);
    assert_eq!(*refused.0.lock().expect("log"), [body]);
    assert!(seen.lock().expect("log").is_empty());

    // A request that ends with its head passes.
    let mut c = Client::connect(addr);
    let mut whole = head(1, "GET", "/a");
    whole[4] |= END_STREAM;
    c.send(&whole);
    c.finish(&[1]);
    assert!(c.body(1).starts_with("GET /a \n"));
}

/// A stand-in for TLS: the bytes pass as they are, and the handshake says
/// the client chose `h2`.
struct ChoseH2;

#[derive(Default)]
struct Plain {
    started: bool,
}

impl TlsAcceptor for ChoseH2 {
    type Session = Plain;
    fn session(&self, _info: &ConnectionInfo) -> Result<Plain, TlsError> {
        Ok(Plain::default())
    }
}

impl TlsSession for Plain {
    fn step<'i>(
        &mut self,
        input: &'i mut [u8],
        _output: &mut [u8],
    ) -> Result<TlsProgress<'i>, TlsError> {
        let (consumed, event) = if input.is_empty() {
            (0, TlsEvent::NeedInput)
        } else if !self.started {
            self.started = true;
            (0, TlsEvent::HandshakeComplete)
        } else {
            (input.len(), TlsEvent::Data(input))
        };
        Ok(TlsProgress {
            consumed,
            written: 0,
            event,
        })
    }

    fn encrypt(&mut self, plaintext: &[u8], output: &mut [u8]) -> Result<usize, TlsError> {
        let room = output.get_mut(..plaintext.len());
        room.ok_or(TlsError::new(TlsFailure::OutputFull, 1, None))?
            .copy_from_slice(plaintext);
        Ok(plaintext.len())
    }

    fn close(&mut self, _output: &mut [u8]) -> Result<usize, TlsError> {
        Ok(0)
    }

    fn on_transport_closed(&mut self) -> TlsCloseKind {
        TlsCloseKind::Clean
    }

    fn info(&self) -> Option<TlsInfo> {
        self.started
            .then(|| TlsInfo::new(None, Some(b"h2"), 0x0304, 0x1301))
            .flatten()
    }

    fn input_capacity_required(&self) -> usize {
        1
    }
}

#[test]
fn test_http2_chosen_in_the_handshake_is_refused() {
    let (_up, up, seen) = upstream();
    let (proxy, refused) = proxy_to(up);
    let server = Server::builder()
        .listener(ListenerSpec::tcp("secure", "127.0.0.1:0").ingress(Ingress::DirectTls))
        .profile(Profile::new(ProfileId(0)).engine(EngineChoice::Http1OrH2ByAlpn))
        .tls(ChoseH2)
        .workers(Workers::blocking(16))
        .serve(proxy.service())
        .expect("serve");
    let mut c = Client::connect(server.local_addr().expect("addr"));
    // Two requests at once, their pieces taking turns.
    let mut both = head(1, "POST", "/a");
    both.extend(head(3, "POST", "/b"));
    both.extend(frame(DATA, 0, 1, b"one-"));
    both.extend(frame(DATA, 0, 3, b"three-"));
    both.extend(frame(DATA, END_STREAM, 1, b"ONE"));
    both.extend(frame(DATA, END_STREAM, 3, b"THREE"));
    c.send(&both);
    c.finish(&[1, 3]);

    let http2 = ErrorClass::Refused(RefusalKind::Protocol);
    assert_eq!(*refused.0.lock().expect("log"), [http2, http2]);
    assert!(seen.lock().expect("log").is_empty());
}
