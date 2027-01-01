//! The head rewriting as released in 0.9.2, kept for the tests: the writer in
//! use must give the same bytes for every request.

use alloc::vec::Vec;
use core::net::IpAddr;

use parse_net::forwarded::{Element, Node, NodePort, Proto};

use super::{BodyFacts, FRAME_FIELD, ForwardFacts, HOP_BY_HOP, leave_room, rewrite_target};
use crate::config::{ByNode, Config, ForwardedStyle};
use crate::core::class::{ErrorClass, RefusalKind};
use crate::core::fields::FieldSource;
use crate::core::route::CompiledRoute;
use crate::endpoint::EndpointAddr;
use crate::rewrite::{HeaderRule, HostHeader};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FieldList {
    bytes: Vec<u8>,
    spans: Vec<(u32, u32, u32)>,
}

impl FieldList {
    pub(super) fn new() -> FieldList {
        FieldList::default()
    }

    pub(super) fn clear(&mut self) {
        self.bytes.clear();
        self.spans.clear();
    }

    pub(super) fn push(&mut self, name: &str, value: &[u8]) {
        let start = self.bytes.len();
        self.bytes
            .extend(name.bytes().map(|b| b.to_ascii_lowercase()));
        let mid = self.bytes.len();
        self.bytes.extend_from_slice(value);
        let end = self.bytes.len();
        self.spans.push((start as u32, mid as u32, end as u32));
    }

    pub(super) fn push_with(&mut self, name: &str, write: impl FnOnce(&mut Vec<u8>)) {
        let start = self.bytes.len();
        self.bytes
            .extend(name.bytes().map(|b| b.to_ascii_lowercase()));
        let mid = self.bytes.len();
        write(&mut self.bytes);
        if self.bytes.len() < mid {
            // `write` cut into the name: the field is not added.
            self.bytes.truncate(start);
            return;
        }
        let end = self.bytes.len();
        self.spans.push((start as u32, mid as u32, end as u32));
    }

    pub(super) fn remove(&mut self, name: &str) {
        let bytes = &self.bytes;
        self.spans.retain(|&(s, m, _)| {
            !bytes[s as usize..m as usize].eq_ignore_ascii_case(name.as_bytes())
        });
    }

    pub(super) fn set(&mut self, name: &str, value: &[u8]) {
        self.remove(name);
        self.push(name, value);
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.spans.iter().map(|&(s, m, e)| {
            let name = core::str::from_utf8(&self.bytes[s as usize..m as usize]).unwrap_or("");
            (name, &self.bytes[m as usize..e as usize])
        })
    }

    pub(super) fn get(&self, name: &str) -> Option<&[u8]> {
        self.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }

    pub(super) fn len(&self) -> usize {
        self.spans.len()
    }
}

fn detect_loop<'v, I>(via_values: I, pseudonym: &str) -> bool
where
    I: IntoIterator<Item = &'v [u8]>,
{
    via_values.into_iter().any(|value| {
        elements(value).any(|element| {
            let mut parts = element
                .split(|b| *b == b' ' || *b == b'\t')
                .filter(|p| !p.is_empty());
            let _protocol = parts.next();
            parts
                .next()
                .is_some_and(|by| by.eq_ignore_ascii_case(pseudonym.as_bytes()))
        })
    })
}

/// `core::fmt::Write` over a byte buffer: addresses and numbers are written
/// in place instead of through a `String`.
struct Bytes<'a>(&'a mut Vec<u8>);

impl core::fmt::Write for Bytes<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

/// The elements of a comma-separated list value, through parse-net; a value
/// that is not a valid list is split at every comma (only used for matching,
/// never written).
fn elements(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    let parsed: Vec<&[u8]> = match parse_net::list(value) {
        Ok(list) => list.iter().collect(),
        Err(_) => value
            .split(|b| *b == b',')
            .map(trim)
            .filter(|e| !e.is_empty())
            .collect(),
    };
    parsed.into_iter()
}

fn trim(s: &[u8]) -> &[u8] {
    let s = match s.iter().position(|b| *b != b' ' && *b != b'\t') {
        Some(i) => &s[i..],
        None => return &[],
    };
    match s.iter().rposition(|b| *b != b' ' && *b != b'\t') {
        Some(i) => &s[..=i],
        None => &[],
    }
}

/// The tokens every `Connection` field names, lowercase-compared later.
fn connection_options<F: FieldSource + ?Sized>(fields: &F) -> Result<Vec<&[u8]>, ErrorClass> {
    let mut out = Vec::new();
    for (name, value) in fields.fields() {
        if name.eq_ignore_ascii_case("connection") {
            let list = parse_net::list(value)
                .map_err(|_| ErrorClass::Refused(RefusalKind::InvalidField))?;
            out.extend(list.iter());
        }
    }
    Ok(out)
}

fn dropped(name: &str, options: &[&[u8]]) -> bool {
    HOP_BY_HOP.iter().any(|h| h.eq_ignore_ascii_case(name))
        || options
            .iter()
            .any(|o| o.eq_ignore_ascii_case(name.as_bytes()))
}

fn apply_rules(rules: &[HeaderRule], out: &mut FieldList) {
    for rule in rules {
        match rule {
            HeaderRule::Set(n, v) => out.set(n, v.as_bytes()),
            HeaderRule::Add(n, v) => out.push(n, v.as_bytes()),
            HeaderRule::Remove(n) => out.remove(n),
        }
    }
}

pub(super) fn request_fields_in<F: FieldSource + ?Sized>(
    fields: &F,
    facts: &ForwardFacts<'_>,
    route: &CompiledRoute,
    config: &Config,
    out: &mut FieldList,
    target: &mut Vec<u8>,
) -> Result<(), ErrorClass> {
    out.clear();
    if let Some(p) = config.via() {
        let via = fields
            .fields()
            .filter(|(n, _)| n.eq_ignore_ascii_case("via"))
            .map(|(_, v)| v);
        if detect_loop(via, p) {
            return Err(ErrorClass::Loop);
        }
    }
    let options = connection_options(fields)?;
    push_host(facts, route, out);
    for (name, value) in fields.fields() {
        let stripped = config
            .stripped_headers()
            .any(|s| s.eq_ignore_ascii_case(name));
        let expect_continue = name.eq_ignore_ascii_case("expect")
            && trim(value).eq_ignore_ascii_case(b"100-continue");
        if dropped(name, &options)
            || stripped
            || expect_continue
            || name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case(FRAME_FIELD)
        {
            continue;
        }
        out.push(name, value);
    }
    apply_rules(route.request_rules(), out);
    if let (Some(name), Some(id)) = (config.request_id(), facts.request_id) {
        let kept = out.get(name).is_some_and(|v| {
            (1..=64).contains(&v.len()) && v.iter().all(|&b| crate::syntax::is_tchar(b))
        });
        if !kept {
            out.set(name, id);
        }
    }
    push_forwarding(fields, facts, config, out);
    if let Some(p) = config.via() {
        push_via(p, out);
    }
    if config.frame_facts() {
        push_frame_facts(facts, out);
    }
    rewrite_target(facts.target, route.rewrite(), target);
    Ok(())
}

fn push_host(facts: &ForwardFacts<'_>, route: &CompiledRoute, out: &mut FieldList) {
    use core::fmt::Write;
    match route.host_header() {
        HostHeader::Fixed(h) => out.push("host", h.as_bytes()),
        HostHeader::Endpoint => {
            let default = if facts.upstream_tls { 443 } else { 80 };
            let e = facts.endpoint;
            let port = e.addr().port();
            out.push_with("host", |v| {
                match (e.server_name_value(), e.addr()) {
                    (Some(name), _) => v.extend_from_slice(name.as_bytes()),
                    (None, EndpointAddr::Ip(a)) => match a.ip() {
                        IpAddr::V4(ip) => {
                            let _ = write!(Bytes(v), "{ip}");
                        }
                        IpAddr::V6(ip) => {
                            let _ = write!(Bytes(v), "[{ip}]");
                        }
                    },
                    (None, EndpointAddr::Name { host, .. }) => v.extend_from_slice(host.as_bytes()),
                    (None, EndpointAddr::Unix(_)) => v.extend_from_slice(b"localhost"),
                }
                if port != default && !matches!(e.addr(), EndpointAddr::Unix(_)) {
                    let _ = write!(Bytes(v), ":{port}");
                }
            });
        }
        _ => out.push("host", facts.host),
    }
}

/// `Via: 1.1 <pseudonym>`.
fn push_via(pseudonym: &str, out: &mut FieldList) {
    out.push_with("via", |v| {
        v.extend_from_slice(b"1.1 ");
        v.extend_from_slice(pseudonym.as_bytes());
    });
}

/// Writes one `Forwarded` element: `for`, `proto`, and `by` through
/// parse-net, then `host` here, quoted unless it is a token.
///
/// parse-net 0.7 writes a host name bare. A `reg-name` may be empty or hold
/// `,`, `;`, `=`, `(`, and `)`; written bare, the value does not parse, or a
/// client's `Host` such as `x,proto=https` ends the pair and forges an element
/// of its own. Nothing is left in `out` on `Err`, which is also returned for
/// a host holding a byte no quoted string may carry unescaped (no valid host
/// does).
pub(super) fn write_element(e: &Element<'_>, out: &mut Vec<u8>) -> Result<(), ()> {
    let start = out.len();
    let rest = Element { host: None, ..*e };
    if parse_net::forwarded::write_element(&rest, out).is_err() {
        out.truncate(start);
        return Err(());
    }
    let Some(h) = &e.host else {
        return Ok(());
    };
    if out.len() > start {
        out.push(b';');
    }
    out.extend_from_slice(b"host=");
    let at = out.len();
    if h.write_to(out).is_err()
        || out[at..]
            .iter()
            .any(|&b| b == b'"' || b == b'\\' || !(0x21..0x7f).contains(&b))
    {
        out.truncate(start);
        return Err(());
    }
    if !crate::syntax::is_token(&out[at..]) {
        out.insert(at, b'"');
        out.push(b'"');
    }
    Ok(())
}

/// The elements of the incoming chain added by trusted proxies: the last
/// `hops` of `Forwarded` (re-serialized) and of `X-Forwarded-For`. `None`
/// when either does not parse (the chain is then replaced, as when it is not
/// trusted).
fn trusted_chain<F: FieldSource + ?Sized>(
    fields: &F,
    hops: u8,
) -> Option<(Vec<Vec<u8>>, Vec<IpAddr>)> {
    let lines = |name: &str| -> Vec<&[u8]> {
        fields
            .fields()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
            .collect()
    };
    let limits = parse_net::Limits::DEFAULT;
    let fwd = lines("forwarded");
    let mut elements = Vec::new();
    if !fwd.is_empty() {
        let parsed = parse_net::forwarded::parse(&fwd, &limits).ok()?;
        let all: Vec<_> = parsed.iter().collect();
        let kept = &all[all.len().saturating_sub(usize::from(hops))..];
        for e in leave_room(kept) {
            let mut v = Vec::new();
            write_element(&e, &mut v).ok()?;
            elements.push(v);
        }
    }
    let xff = lines("x-forwarded-for");
    let mut addrs = Vec::new();
    if !xff.is_empty() {
        let parsed = parse_net::forwarded::parse_x_forwarded_for(&xff, &limits).ok()?;
        let all: Vec<IpAddr> = parsed.iter().map(|(ip, _)| ip).collect();
        addrs.extend(leave_room(
            &all[all.len().saturating_sub(usize::from(hops))..],
        ));
    }
    Some((elements, addrs))
}

fn push_forwarding<F: FieldSource + ?Sized>(
    fields: &F,
    facts: &ForwardFacts<'_>,
    config: &Config,
    out: &mut FieldList,
) {
    let forwarded = config.forwarded();
    let style = forwarded.style();
    let proto = if facts.https { "https" } else { "http" };
    // Append mode: keep what trusted proxies added and add this hop, whose
    // client is the socket peer.
    let chain = if forwarded.appends_trusted() && facts.hops > 0 {
        trusted_chain(fields, facts.hops)
    } else {
        None
    };
    let this_client = match (&chain, facts.peer) {
        (Some(_), Some(peer)) => Some(peer),
        _ => facts.client,
    };
    if matches!(style, ForwardedStyle::Both | ForwardedStyle::Standard) {
        let host = parse_net::parse_host_port(facts.host).ok();
        let by = match forwarded.by_node() {
            ByNode::Listener => facts
                .listener
                .map(|l| Node::Addr(l.ip(), Some(NodePort::Number(l.port())))),
            ByNode::Obfuscated(name) => Some(Node::Obfuscated(name.as_bytes(), None)),
            _ => None,
        };
        let element = Element {
            for_: Some(match this_client {
                Some(c) => Node::Addr(c.ip(), None),
                None => Node::Unknown(None),
            }),
            by,
            host,
            proto: Some(if facts.https {
                Proto::Https
            } else {
                Proto::Http
            }),
        };
        out.push_with("forwarded", |value| {
            if let Some((elements, _)) = &chain {
                let elements: &Vec<Vec<u8>> = elements;
                let mut first = true;
                // A chain the inbound engine trusted but no Forwarded line
                // came with (PROXY protocol, X-Forwarded-For only): start
                // from the client.
                if elements.is_empty() {
                    if let Some(c) = facts.client {
                        let e = Element {
                            for_: Some(Node::Addr(c.ip(), None)),
                            by: None,
                            host: None,
                            proto: None,
                        };
                        let _ = parse_net::forwarded::write_element(&e, value);
                        first = false;
                    }
                }
                for e in elements {
                    if !first {
                        value.extend_from_slice(b", ");
                    }
                    value.extend_from_slice(e);
                    first = false;
                }
                if !first {
                    value.extend_from_slice(b", ");
                }
            }
            let start = value.len();
            if write_element(&element, value).is_err() {
                value.truncate(start);
                // The host could not be written: write the element without
                // it.
                let element = Element {
                    host: None,
                    ..element
                };
                let _ = parse_net::forwarded::write_element(&element, value);
            }
        });
    }
    if matches!(style, ForwardedStyle::Both | ForwardedStyle::XForwarded) {
        use core::fmt::Write;
        match (&chain, facts.peer) {
            (Some((_, addrs)), Some(peer)) => {
                out.push_with("x-forwarded-for", |v| {
                    let mut w = Bytes(v);
                    for a in addrs {
                        let _ = write!(w, "{a}, ");
                    }
                    if addrs.is_empty() {
                        if let Some(c) = facts.client {
                            let _ = write!(w, "{}, ", c.ip());
                        }
                    }
                    let _ = write!(w, "{}", peer.ip());
                });
            }
            _ => {
                if let Some(c) = facts.client {
                    out.push_with("x-forwarded-for", |v| {
                        let _ = write!(Bytes(v), "{}", c.ip());
                    });
                }
            }
        }
        out.push("x-forwarded-proto", proto.as_bytes());
        if !facts.host.is_empty() {
            out.push("x-forwarded-host", facts.host);
        }
    }
}

fn push_frame_facts(facts: &ForwardFacts<'_>, out: &mut FieldList) {
    use core::fmt::Write;
    let fields = out.len();
    out.push_with(FRAME_FIELD, |v| {
        let mut w = Bytes(v);
        let _ = match facts.body {
            BodyFacts::None => write!(w, "none; fields={fields}"),
            BodyFacts::Length(n) => write!(w, "length={n}; fields={fields}"),
            BodyFacts::Chunked => write!(w, "chunked; fields={fields}"),
        };
    });
}

pub(super) fn response_fields_in<F: FieldSource + ?Sized>(
    fields: &F,
    route: &CompiledRoute,
    config: &Config,
    out: &mut FieldList,
) -> Result<(), ErrorClass> {
    out.clear();
    let options = connection_options(fields).map_err(|_| ErrorClass::UpstreamProtocol)?;
    for (name, value) in fields.fields() {
        if !dropped(name, &options) {
            out.push(name, value);
        }
    }
    apply_rules(route.response_rules(), out);
    if let Some(p) = config.via() {
        push_via(p, out);
    }
    Ok(())
}
