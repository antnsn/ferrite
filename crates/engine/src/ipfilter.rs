//! Addresses the session refuses to talk to.
//!
//! Ranges are kept sorted and merged, so a lookup is one binary search no
//! matter how long the blocklist is.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IpFilter {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl IpFilter {
    pub fn new() -> IpFilter {
        IpFilter::default()
    }

    /// Read a blocklist. Understands the common formats, one entry a line:
    ///
    /// * eMule `ipfilter.dat`: `1.2.3.0 - 1.2.3.255 , 100 , name`; entries
    ///   with an access level above 127 are allowed, not blocked
    /// * PeerGuardian P2P: `name:1.2.3.0-1.2.3.255`
    /// * plain: `1.2.3.4`, `1.2.3.0/24`, `1.2.3.0-1.2.3.255`, also IPv6
    ///
    /// Blank lines and lines starting with `#` or `//` are skipped. Returns
    /// the filter and how many lines could not be understood.
    pub fn parse(text: &str) -> (IpFilter, usize) {
        let mut filter = IpFilter::new();
        let mut bad = 0;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }
            match parse_line(line) {
                Some(Some((from, to))) => filter.push(from, to),
                Some(None) => {}
                None => bad += 1,
            }
        }
        filter.finish();
        (filter, bad)
    }

    /// Block one entry in the plain format: an address, a CIDR block or a
    /// `from-to` range. Returns false if it is none of those.
    pub fn block(&mut self, entry: &str) -> bool {
        let Some((from, to)) = parse_range(entry.trim()) else { return false };
        self.push(from, to);
        self.finish();
        true
    }

    /// Add everything `other` blocks.
    pub fn extend(&mut self, other: &IpFilter) {
        self.v4.extend_from_slice(&other.v4);
        self.v6.extend_from_slice(&other.v6);
        self.finish();
    }

    fn push(&mut self, from: IpAddr, to: IpAddr) {
        match (plain(from), plain(to)) {
            (IpAddr::V4(a), IpAddr::V4(b)) => self.v4.push((u32::from(a).min(b.into()), u32::from(a).max(b.into()))),
            (IpAddr::V6(a), IpAddr::V6(b)) => self.v6.push((u128::from(a).min(b.into()), u128::from(a).max(b.into()))),
            _ => {}
        }
    }

    fn finish(&mut self) {
        merge(&mut self.v4, |n| n.checked_add(1));
        merge(&mut self.v6, |n| n.checked_add(1));
    }

    pub fn blocks(&self, ip: IpAddr) -> bool {
        match plain(ip) {
            IpAddr::V4(a) => within(&self.v4, u32::from(a)),
            IpAddr::V6(a) => within(&self.v6, u128::from(a)),
        }
    }

    /// Number of separate ranges after merging.
    pub fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// An IPv4 address wrapped in IPv6 (`::ffff:1.2.3.4`) is that IPv4 address.
fn plain(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn within<T: Ord + Copy>(ranges: &[(T, T)], ip: T) -> bool {
    let after = ranges.partition_point(|r| r.0 <= ip);
    after > 0 && ip <= ranges[after - 1].1
}

/// Sort, then join ranges that overlap or touch.
fn merge<T: Ord + Copy>(ranges: &mut Vec<(T, T)>, next: impl Fn(T) -> Option<T>) {
    ranges.sort_unstable();
    let mut out: Vec<(T, T)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if next(last.1).is_none_or(|n| from <= n) => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// `None`: not understood. `Some(None)`: understood, but not a block.
fn parse_line(line: &str) -> Option<Option<(IpAddr, IpAddr)>> {
    // eMule: range , level , description
    if let Some((range, rest)) = line.split_once(',') {
        let level = rest.split(',').next().unwrap_or("").trim();
        let range = parse_range(range.trim())?;
        return Some(match level.parse::<u32>() {
            Ok(level) if level > 127 => None,
            _ => Some(range),
        });
    }
    if let Some(range) = parse_range(line) {
        return Some(Some(range));
    }
    // P2P: the name may itself contain colons, the range never does (IPv4).
    let (_, range) = line.rsplit_once(':')?;
    parse_range(range.trim()).map(Some)
}

fn parse_range(text: &str) -> Option<(IpAddr, IpAddr)> {
    if let Some((addr, bits)) = text.split_once('/') {
        let bits: u32 = bits.trim().parse().ok()?;
        return match parse_ip(addr)? {
            IpAddr::V4(a) if bits <= 32 => {
                let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                let base = u32::from(a) & mask;
                Some((Ipv4Addr::from(base).into(), Ipv4Addr::from(base | !mask).into()))
            }
            IpAddr::V6(a) if bits <= 128 => {
                let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
                let base = u128::from(a) & mask;
                Some((Ipv6Addr::from(base).into(), Ipv6Addr::from(base | !mask).into()))
            }
            _ => None,
        };
    }
    if let Some((from, to)) = text.split_once('-') {
        let (from, to) = (parse_ip(from)?, parse_ip(to)?);
        return (from.is_ipv4() == to.is_ipv4()).then_some((from, to));
    }
    let ip = parse_ip(text)?;
    Some((ip, ip))
}

/// Blocklists pad octets with zeros (`001.002.003.004`), which the standard
/// parser rightly refuses, so IPv4 is read by hand.
fn parse_ip(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    if text.contains(':') {
        return text.parse::<Ipv6Addr>().ok().map(IpAddr::V6);
    }
    let mut octets = [0u8; 4];
    let mut parts = text.split('.');
    for o in &mut octets {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *o = part.parse::<u16>().ok().filter(|n| *n <= 255)? as u8;
    }
    parts.next().is_none().then(|| IpAddr::V4(Ipv4Addr::from(octets)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn reads_the_common_formats() {
        let text = "\
# a comment
001.002.003.000 - 001.002.003.255 , 000 , Some org
5.5.5.0 - 5.5.5.255 , 200 , allowed, with a comma
Bad Guys: Inc:10.0.0.0-10.0.0.255
192.168.7.9
172.16.0.0/12
2001:db8::/32
2001:dead::1-2001:dead::ff

nonsense here
1.2.3.4-banana
";
        let (f, bad) = IpFilter::parse(text);
        assert_eq!(bad, 2);
        for blocked in ["1.2.3.0", "1.2.3.77", "1.2.3.255", "10.0.0.9", "192.168.7.9", "172.16.0.0", "172.31.255.255", "2001:db8:1::5", "2001:dead::80", "::ffff:10.0.0.9"] {
            assert!(f.blocks(ip(blocked)), "{blocked}");
        }
        for open in ["1.2.2.255", "1.2.4.0", "5.5.5.5", "192.168.7.8", "192.168.7.10", "172.32.0.0", "172.15.255.255", "2001:db9::1", "2001:dead::100", "::1"] {
            assert!(!f.blocks(ip(open)), "{open}");
        }
        assert!(!IpFilter::new().blocks(ip("1.2.3.4")));
    }

    #[test]
    fn merges_and_handles_the_edges() {
        let mut f = IpFilter::new();
        assert!(f.block("10.0.0.0-10.0.0.9"));
        assert!(f.block("10.0.0.10-10.0.0.20")); // touches
        assert!(f.block("10.0.0.5-10.0.0.7")); // inside
        assert!(f.block("10.0.0.30 - 10.0.0.25")); // backwards
        assert!(f.block("255.255.255.255"));
        assert!(f.block("0.0.0.0"));
        assert!(!f.block("10.0.0.1-::1"));
        assert!(!f.block("10.0.0.1/33"));
        assert!(!f.block("1.2.3"));
        assert_eq!(f.len(), 4);
        assert!(f.blocks(ip("10.0.0.20")) && !f.blocks(ip("10.0.0.21")) && f.blocks(ip("10.0.0.27")));
        assert!(f.blocks(ip("255.255.255.255")) && f.blocks(ip("0.0.0.0")) && !f.blocks(ip("0.0.0.1")));

        let mut all = IpFilter::new();
        assert!(all.block("0.0.0.0/0"));
        all.extend(&f);
        assert_eq!(all.len(), 1);
        assert!(all.blocks(ip("8.8.8.8")) && !all.blocks(ip("::2")));
    }
}
