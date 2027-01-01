//! The writer in use against the one of 0.9.2, over a large random set of
//! requests, responses, and configurations.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use parse_net::forwarded::{Element, Node, NodePort, Proto};
use parse_net::{Host, HostPort};

use super::{BodyFacts, ForwardFacts, HOP_BY_HOP, is_hop_by_hop, reference};
use crate::core::fields::FieldList;
use crate::core::hash::mix;
use crate::{
    ByNode, Config, Endpoint, Forwarded, HeaderRule, HostHeader, Pool, ProxyBuilder, Route,
};

/// A repeatable source of choices.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        mix(self.0)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 8) as usize % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn of<'a, T: ?Sized>(&mut self, all: &[&'a T]) -> &'a T {
        all[self.below(all.len())]
    }

    fn bytes(&mut self, most: usize) -> Vec<u8> {
        let n = self.below(most + 1);
        (0..n).map(|_| self.next() as u8).collect()
    }
}

const NAMES: &[&str] = &[
    "Host",
    "Accept",
    "ACCEPT",
    "Cookie",
    "User-Agent",
    "Connection",
    "connection",
    "Keep-Alive",
    "Proxy-Connection",
    "TE",
    "Transfer-Encoding",
    "Upgrade",
    "Trailer",
    "Proxy-Authenticate",
    "Proxy-Authorization",
    "Content-Length",
    "Expect",
    "Via",
    "Forwarded",
    "forwarded",
    "X-Forwarded-For",
    "x-forwarded-for",
    "X-Forwarded-Proto",
    "X-Forwarded-Host",
    "X-Real-IP",
    "X-Original-Forwarded-For",
    "Proxy-Frame",
    "X-Secret",
    "X-Strip",
    "X-Env",
    "X-Request-Id",
    "close",
    "Date",
    "",
    "n\u{e9}",
    "a",
    "x-a",
    "x-b",
    "x-c",
    "x-d",
    "x-e",
    "x-f",
];

const VALUES: &[&[u8]] = &[
    b"",
    b"*/*",
    b"close",
    b"keep-alive",
    b"keep-alive, X-Secret",
    b"x-a,x-b, x-c ,x-d,x-e,x-f",
    b"close, te, upgrade",
    b"Host, Via, Accept, cookie",
    b"\"open",
    b"a,,,,b",
    b"x-a\r\nx: y",
    b"100-continue",
    b" 100-Continue\t",
    b"other",
    b"1.1 edge",
    b"1.0 cdn, 1.1 Edge (x)",
    b"1.1 proxy-net",
    b"HTTP/1.1  edge-1",
    b"(edge",
    b"for=192.0.2.1",
    b"for=\"[2001:db8::1]:80\"",
    b"for=192.0.2.1;host=a.example;by=_hid;proto=https, for=unknown",
    b"for=192.0.2.1;proto=wss, for=_a;proto=ftp",
    b"for=192.0.2.1;x=1;x=2",
    b"for=_a, for=_b;host=\"h:1\"",
    b"for=1.1.1.1, for=2.2.2.2, for=3.3.3.3, for=4.4.4.4, for=5.5.5.5, for=6.6.6.6",
    b"for=",
    b"10.0.0.1",
    b"10.0.0.1, 2001:db8::2, ::ffff:10.0.0.3",
    b"10.0.0.1:80, junk",
    b"id-1",
    b"bad id",
    b"\xff\xfe",
    b"Connection",
    b"forwarded, x-forwarded-for, proxy-frame, x-env",
];

const HOSTS: &[&[u8]] = &[
    b"",
    b"example.com",
    b"Example.COM.",
    b"example.com:8080",
    b"example.com:",
    b"[2001:db8::1]",
    b"[2001:DB8:0:0::1]:443",
    b"[::ffff:192.0.2.1]",
    b"[v1.x:y]",
    b"192.0.2.9",
    b"192.0.2.9:80",
    b"x,proto=https",
    b"a;b",
    b"a=b",
    b"(a)",
    b"a\"b",
    b"a b",
    b"a\r\nx: y",
    b"%41.example",
    b"bad host:99999",
    b"h:0",
    b"[::1",
    b"\xc3\xa9",
];

const TARGETS: &[&[u8]] = &[b"/", b"/v1/a?b=c", b"/v1", b"*", b"", b"/v1//x", b"/v10"];

fn configs() -> Vec<Config> {
    let styles = [
        Forwarded::both(),
        Forwarded::both().append_trusted(),
        Forwarded::standard().by(ByNode::Listener).append_trusted(),
        Forwarded::both().by(ByNode::Obfuscated("_edge".into())),
        Forwarded::x_forwarded().append_trusted(),
        Forwarded::x_forwarded(),
        Forwarded::off(),
    ];
    let hosts = [
        HostHeader::Preserve,
        HostHeader::Endpoint,
        HostHeader::fixed("in.example:81"),
    ];
    let mut all = Vec::new();
    for (i, style) in styles.into_iter().enumerate() {
        for (j, host) in hosts.iter().enumerate() {
            let route = Route::any()
                .path("/v1")
                .to("p")
                .strip_prefix("/v1")
                .host_header(host.clone())
                .request_header(HeaderRule::set("X-Env", "set"))
                .request_header(HeaderRule::add("x-a", "added"))
                .request_header(HeaderRule::remove("cookie"))
                .response_header(HeaderRule::remove("x-b"))
                .response_header(HeaderRule::set("x-c", "set"));
            let mut b = ProxyBuilder::new()
                .pool("p", Pool::new(["10.0.0.1:80"]))
                .route(route)
                .route(Route::any().to("p").host_header(host.clone()))
                .forwarded(style.clone())
                .frame_facts(j == 1);
            b = match (i + j) % 3 {
                0 => b.via("edge"),
                1 => b.no_via(),
                _ => b,
            };
            if i % 2 == 0 {
                b = b.request_id("x-request-id").strip_header("X-Strip");
            }
            all.push(b.config().expect("config"));
        }
    }
    all
}

fn address(r: &mut Random) -> SocketAddr {
    let (a, b) = (r.next(), r.next());
    let port = a as u16;
    match r.below(4) {
        0 | 1 => SocketAddr::from(((b as u32).to_be_bytes(), port)),
        2 => SocketAddr::from((((u128::from(a) << 64) | u128::from(b)).to_be_bytes(), port)),
        _ => SocketAddr::from(([0x2001, 0xdb8, 0, 0, b as u16, 0, 0, 1], port)),
    }
}

type Pairs = Vec<(String, Vec<u8>)>;

fn fields(r: &mut Random) -> Pairs {
    (0..r.below(12))
        .map(|_| {
            let name = if r.one_in(12) {
                format!("x-{}", r.below(1000))
            } else {
                String::from(r.of(NAMES))
            };
            let value = if r.one_in(12) {
                r.bytes(20)
            } else {
                r.of(VALUES).to_vec()
            };
            (name, value)
        })
        .collect()
}

fn pairs<'a>(fields: impl Iterator<Item = (&'a str, &'a [u8])>) -> Pairs {
    fields.map(|(n, v)| (n.into(), v.to_vec())).collect()
}

/// A head goes out as it did through http-net's `Request`: the same bytes, or
/// the same refusal with nothing written. True when it was written.
#[cfg(feature = "client")]
fn sends_alike(list: &FieldList, target: &[u8], body: BodyFacts, i: i32) -> bool {
    use http_net::{ClientConn, Request};
    let target = core::str::from_utf8(target).expect("text");
    let mut request = Request::new("POST", target);
    for (name, value) in list.iter() {
        request = request.header(name, value);
    }
    request = match body {
        BodyFacts::Length(n) => request.content_length(n),
        BodyFacts::Chunked => request.chunked(),
        BodyFacts::None => request,
    };
    let (mut was_out, mut out) = (Vec::new(), Vec::new());
    let (mut was_conn, mut conn) = (ClientConn::new(), ClientConn::new());
    let was = was_conn.send_request(&request, &mut was_out);
    let new = crate::client::forward::write_head(&mut conn, "POST", target, list, body, &mut out);
    assert_eq!(new, was, "head {i}");
    assert_eq!(out, was_out, "head {i}");
    assert!(new.is_ok() || out.is_empty(), "head {i}");
    // Both connections now take the same body.
    for data in [&b"abc"[..], b""] {
        let was = was_conn.send_body(data, &mut was_out);
        assert_eq!(conn.send_body(data, &mut out), was, "body {i}");
    }
    assert_eq!(
        conn.end_body(&mut out),
        was_conn.end_body(&mut was_out),
        "end {i}"
    );
    assert_eq!(out, was_out, "body {i}");
    new.is_ok()
}

#[cfg(feature = "client")]
#[test]
fn test_more_fields_than_fit_in_place_all_go_out() {
    for n in [30usize, 31, 32, 33, 200] {
        let mut list = FieldList::new();
        list.push("host", b"a");
        for i in 1..n {
            list.push(&format!("x-{i}"), b"v");
        }
        assert!(sends_alike(&list, b"/", BodyFacts::None, 0), "{n}");
    }
}

#[test]
fn test_heads_are_written_with_the_same_bytes_as_in_0_9_2() {
    let configs = configs();
    let endpoints = [
        "10.0.0.1:80",
        "10.0.0.1:443",
        "[2001:db8::5]:8080",
        "up.internal:81",
    ]
    .map(|e| Endpoint::parse(e).expect("endpoint"));
    let named = Endpoint::parse("10.0.0.2:443")
        .expect("endpoint")
        .server_name("up.example")
        .expect("name");
    let mut r = Random(20_270_101);
    let (mut out, mut target) = (FieldList::new(), Vec::new());
    let (mut old, mut old_target) = (reference::FieldList::new(), Vec::new());
    #[cfg(feature = "client")]
    let mut sent = 0u32;
    let (mut written, mut refused, mut trusted) = (0u32, 0u32, 0u32);
    for i in 0..400_000i32 {
        let config = &configs[r.below(configs.len())];
        let route = config.routes().get(r.below(2)).expect("route");
        let input = fields(&mut r);
        let input: Vec<(&str, &[u8])> = input.iter().map(|(n, v)| (&**n, &**v)).collect();
        let host = if r.one_in(20) {
            r.bytes(12)
        } else {
            r.of(HOSTS).to_vec()
        };
        let endpoint = endpoints.get(r.below(5)).unwrap_or(&named);
        let body = match r.below(3) {
            0 => BodyFacts::None,
            1 => BodyFacts::Length(r.next() >> r.below(64)),
            _ => BodyFacts::Chunked,
        };
        let some = |r: &mut Random| (!r.one_in(4)).then(|| address(r));
        let hops = [0, 0, 1, 2, 3, 20][r.below(6)];
        let facts = ForwardFacts::new(b"GET", r.of(TARGETS), &host, endpoint)
            .client(some(&mut r))
            .https(r.one_in(2))
            .listener(some(&mut r))
            .upstream_tls(r.one_in(2))
            .chain(some(&mut r), hops)
            .request_id(r.one_in(2).then_some(&b"new-id"[..]))
            .body(body);
        let new = super::request_fields(&*input, &facts, route, config, &mut out, &mut target);
        let was =
            reference::request_fields_in(&*input, &facts, route, config, &mut old, &mut old_target);
        assert_eq!(new, was, "request {i}: {input:?} {facts:?}");
        if new.is_ok() {
            written += 1;
            trusted += u32::from(hops > 0);
            assert_eq!(
                pairs(out.iter()),
                pairs(old.iter()),
                "request {i}: {input:?} {facts:?}"
            );
            assert_eq!(target, old_target, "request {i}");
            #[cfg(feature = "client")]
            if i % 4 == 0 {
                sent += u32::from(sends_alike(&out, &target, body, i));
            }
        } else {
            refused += 1;
        }
        let new = super::response_fields(&*input, route, config, &mut out);
        let was = reference::response_fields_in(&*input, route, config, &mut old);
        assert_eq!(new, was, "response {i}: {input:?}");
        if new.is_ok() {
            assert_eq!(
                pairs(out.iter()),
                pairs(old.iter()),
                "response {i}: {input:?}"
            );
        }
    }
    #[cfg(feature = "client")]
    assert!(sent > 30_000, "sent {sent}");
    // The set holds enough of each kind to mean something.
    assert!(
        written > 300_000 && refused > 10_000 && trusted > 200_000,
        "written {written}, refused {refused}, trusted {trusted}"
    );
}

#[test]
fn test_elements_are_written_with_the_same_bytes_as_in_0_9_2() {
    // Hosts built by hand, so also those parse-net would have refused.
    let names: [&[u8]; 10] = [
        b"",
        b"h",
        b"a b",
        b"a\"b",
        b"a\\b",
        b"a\r\nx: y",
        b"\x7f",
        b"\xff",
        b"a,b;c=d",
        b"(a)",
    ];
    let v6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
    let mut hosts: Vec<Option<Host<'_>>> = names.iter().map(|n| Some(Host::Name(n))).collect();
    hosts.extend(names.iter().map(|n| Some(Host::Future(n))));
    hosts.extend([
        None,
        Some(Host::V4(Ipv4Addr::new(192, 0, 2, 1))),
        Some(Host::V6(v6)),
    ]);
    let ip = IpAddr::from([192, 0, 2, 7]);
    let nodes = [
        None,
        Some(Node::Unknown(None)),
        Some(Node::Unknown(Some(NodePort::Number(80)))),
        Some(Node::Addr(ip, None)),
        Some(Node::Addr(ip, Some(NodePort::Number(65_535)))),
        Some(Node::Addr(v6.into(), None)),
        Some(Node::Obfuscated(b"_ok", Some(NodePort::Obfuscated(b"_p")))),
        Some(Node::Obfuscated(b"bad", None)),
    ];
    let mut refused = 0;
    for host in &hosts {
        for port in [None, Some(0), Some(443)] {
            for (for_, by) in nodes
                .iter()
                .flat_map(|f| nodes.iter().map(move |b| (*f, *b)))
            {
                for proto in [None, Some(Proto::Http), Some(Proto::Https)] {
                    let host = host.map(|host| HostPort {
                        host,
                        port,
                        empty_port: false,
                    });
                    let e = Element {
                        for_,
                        by,
                        host,
                        proto,
                    };
                    let (mut new, mut general, mut old) =
                        (b"x, ".to_vec(), b"x, ".to_vec(), b"x, ".to_vec());
                    let was = reference::write_element(&e, &mut old);
                    assert_eq!(super::write_this_hop(&e, &mut new), was, "{e:?}");
                    assert_eq!(super::write_element(&e, &mut general), was, "{e:?}");
                    assert_eq!((&new, &general), (&old, &old), "{e:?}");
                    refused += u32::from(was.is_err());
                }
            }
        }
    }
    assert!(refused > 1_000, "{refused}");
}

#[test]
fn test_the_length_check_misses_no_hop_by_hop_field() {
    for name in HOP_BY_HOP {
        assert!(is_hop_by_hop(name.as_bytes()), "{name}");
        assert!(
            is_hop_by_hop(name.to_ascii_uppercase().as_bytes()),
            "{name}"
        );
    }
    assert!(!is_hop_by_hop(b"close") && !is_hop_by_hop(b"xe"));
}
