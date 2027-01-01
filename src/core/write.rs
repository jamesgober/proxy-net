//! Addresses and numbers written straight into a buffer, without
//! `core::fmt`.

use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// `n` in decimal.
pub(crate) fn push_decimal(n: u16, out: &mut Vec<u8>) {
    let mut digits = [0u8; 5];
    let mut at = digits.len();
    let mut n = n;
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

/// An address as `Display` writes it (IPv6 as RFC 5952 says, no brackets).
pub(crate) fn push_ip(ip: IpAddr, out: &mut Vec<u8>) {
    match ip {
        IpAddr::V4(ip) => push_v4(ip, out),
        IpAddr::V6(ip) => push_v6(ip, out),
    }
}

fn push_v4(ip: Ipv4Addr, out: &mut Vec<u8>) {
    let [a, b, c, d] = ip.octets();
    push_decimal(u16::from(a), out);
    for part in [b, c, d] {
        out.push(b'.');
        push_decimal(u16::from(part), out);
    }
}

fn push_v6(ip: Ipv6Addr, out: &mut Vec<u8>) {
    if let Some(v4) = ip.to_ipv4_mapped() {
        out.extend_from_slice(b"::ffff:");
        return push_v4(v4, out);
    }
    let parts = ip.segments();
    // The first of the longest runs of two or more zero groups becomes `::`.
    let (mut from, mut len) = (0, 0);
    let mut run = 0;
    for (i, part) in parts.iter().enumerate() {
        run = if *part == 0 { run + 1 } else { 0 };
        if run > len {
            (from, len) = (i + 1 - run, run);
        }
    }
    if len < 2 {
        return push_groups(&parts, out);
    }
    push_groups(&parts[..from], out);
    out.extend_from_slice(b"::");
    push_groups(&parts[from + len..], out);
}

fn push_groups(groups: &[u16], out: &mut Vec<u8>) {
    for (i, group) in groups.iter().enumerate() {
        if i > 0 {
            out.push(b':');
        }
        let mut shown = false;
        for shift in [12, 8, 4, 0] {
            let digit = usize::from((group >> shift) & 0xf);
            shown |= digit != 0 || shift == 0;
            if shown {
                out.push(b"0123456789abcdef"[digit]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn written(ip: IpAddr) -> Vec<u8> {
        let mut out = Vec::new();
        push_ip(ip, &mut out);
        out
    }

    #[test]
    fn test_every_number_is_written_as_display_does() {
        for n in 0..=u16::MAX {
            let mut out = Vec::new();
            push_decimal(n, &mut out);
            assert_eq!(out, n.to_string().into_bytes());
        }
    }

    #[test]
    fn test_addresses_are_written_as_display_does() {
        // Every pattern of zero and other groups, with groups of each length.
        for zeros in 0..=255u32 {
            for values in [[1, 0x20, 0x300, 0x4000], [0xffff; 4], [0xa, 0xffff, 0, 1]] {
                let mut groups = [0u16; 8];
                for (i, g) in groups.iter_mut().enumerate() {
                    if zeros & (1 << i) == 0 {
                        *g = values[i % 4];
                    }
                }
                let ip = IpAddr::from(groups);
                assert_eq!(written(ip), ip.to_string().into_bytes());
            }
        }
        for text in ["::", "::1", "::ffff:192.0.2.1", "::192.0.2.1", "::ffff:0:1"] {
            let ip: IpAddr = text.parse().expect("address");
            assert_eq!(written(ip), ip.to_string().into_bytes());
        }
        let mut seed = 1u64;
        for _ in 0..200_000 {
            seed = crate::core::hash::mix(seed.wrapping_add(1));
            let high = crate::core::hash::mix(seed);
            let v4 = IpAddr::from((seed as u32).to_be_bytes());
            assert_eq!(written(v4), v4.to_string().into_bytes());
            // Some groups are zeroed so that runs of them occur.
            let mut groups = Ipv6Addr::from((u128::from(seed) << 64) | u128::from(high)).segments();
            for (i, g) in groups.iter_mut().enumerate() {
                if high & (1 << i) != 0 {
                    *g = 0;
                }
            }
            let v6 = IpAddr::from(groups);
            assert_eq!(written(v6), v6.to_string().into_bytes());
        }
    }
}
