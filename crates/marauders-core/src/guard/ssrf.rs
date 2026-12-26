//! SSRF guard: refused address classes (PLAN 4.9.1) and resolution (4.9.2).

use std::net::{IpAddr, Ipv4Addr};

use url::{Host, Url};

use crate::error::Error;
use crate::resolver::Resolver;

/// Result of checking the addresses of one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Every address is outside the refused classes.
    Allowed(Vec<IpAddr>),
    /// At least one address is refused; the first such address is named.
    Refused(IpAddr),
}

/// Checks the host of `url` (4.9.2). IP literals are checked directly; names
/// are resolved and every result must be allowed.
///
/// # Errors
/// [`Error::Network`] if resolution fails or returns nothing.
/// [`Error::InvalidUrl`] if the URL has no host.
pub(crate) fn validate(url: &Url, resolver: &dyn Resolver) -> Result<Verdict, Error> {
    match url.host() {
        Some(Host::Ipv4(a)) => Ok(verdict_for(&[IpAddr::V4(a)])),
        Some(Host::Ipv6(a)) => Ok(verdict_for(&[IpAddr::V6(a)])),
        Some(Host::Domain(name)) => {
            // `host.` and `host` name the same DNS entry.
            let name = name.trim_end_matches('.');
            let addrs = resolver.resolve(name)?;
            if addrs.is_empty() {
                return Err(Error::Network(format!("no addresses for {name}")));
            }
            Ok(verdict_for(&addrs))
        }
        None => Err(Error::InvalidUrl("URL has no host".to_owned())),
    }
}

fn verdict_for(addrs: &[IpAddr]) -> Verdict {
    match addrs.iter().find(|addr| is_refused(**addr)) {
        Some(addr) => Verdict::Refused(*addr),
        None => Verdict::Allowed(addrs.to_vec()),
    }
}

/// `true` if the address is in a refused class (4.9.1).
pub(crate) fn is_refused(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => refused_v4(v4),
        IpAddr::V6(v6) => refused_v6(v6),
    }
}

/// Refused IPv4 classes, as (network, prefix length).
const REFUSED_V4: [(Ipv4Addr, u32); 12] = [
    (Ipv4Addr::UNSPECIFIED, 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::BROADCAST, 32),
];

fn refused_v4(addr: Ipv4Addr) -> bool {
    let n = u32::from(addr);
    REFUSED_V4.iter().any(|&(net, len)| {
        let mask = u32::MAX << (32 - len);
        (n & mask) == (u32::from(net) & mask)
    })
}

fn refused_v6(addr: std::net::Ipv6Addr) -> bool {
    let s = addr.segments();
    // Embedded IPv4 address in the low 32 bits.
    let embedded = |hi: u16, lo: u16| {
        Ipv4Addr::new(
            (hi >> 8) as u8,
            (hi & 0xff) as u8,
            (lo >> 8) as u8,
            (lo & 0xff) as u8,
        )
    };
    // ::/96 (IPv4-compatible) and ::ffff:0:0/96 (IPv4-mapped). Refusing all of
    // ::/96 is the conservative choice (DECISIONS.md); ::/128 and ::1/128 fall
    // here too.
    if s[..5].iter().all(|&x| x == 0) && (s[5] == 0 || s[5] == 0xffff) {
        return refused_v4(embedded(s[6], s[7]));
    }
    // 64:ff9b::/96 (NAT64).
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6].iter().all(|&x| x == 0) {
        return refused_v4(embedded(s[6], s[7]));
    }
    // 2002::/16 (6to4): IPv4 address in bits 16 to 48.
    if s[0] == 0x2002 {
        return refused_v4(embedded(s[1], s[2]));
    }
    // ::ffff:0:0:0/96 (SIIT translated form): IPv4 in the low 32 bits (fix round 1).
    if s[..4].iter().all(|&x| x == 0) && s[4] == 0xffff && s[5] == 0 {
        return refused_v4(embedded(s[6], s[7]));
    }
    // fc00::/7, fe80::/10, ff00::/8, 2001:db8::/32. Refused by ruling with no
    // embedded check: 64:ff9b:1::/48 (local-use NAT64) and fec0::/10
    // (deprecated site-local).
    (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        || (s[0] & 0xff00) == 0xff00
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use url::Url;

    use super::{Verdict, is_refused, validate};
    use crate::error::Error;
    use crate::test_support::MapResolver;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn refuses_each_ipv4_class() {
        for s in [
            "0.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(is_refused(ip(s)), "{s} must be refused");
        }
        for s in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "93.184.216.34"] {
            assert!(!is_refused(ip(s)), "{s} must be allowed");
        }
    }

    #[test]
    fn refuses_each_ipv6_class() {
        for s in [
            "::",
            "::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
        ] {
            assert!(is_refused(ip(s)), "{s} must be refused");
        }
        assert!(!is_refused(ip("2606:4700::1111")));
    }

    #[test]
    fn refuses_ipv4_mapped_private() {
        for s in [
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:192.168.0.1",
        ] {
            assert!(is_refused(ip(s)), "{s} must be refused");
        }
        assert!(!is_refused(ip("::ffff:93.184.216.34")));
    }

    #[test]
    fn nat64_and_6to4_embedded_private_refused() {
        for s in [
            "64:ff9b::10.0.0.1",
            "64:ff9b::7f00:1",
            "2002:0a00:0001::",
            "2002:c0a8:0101::",
        ] {
            assert!(is_refused(ip(s)), "{s} must be refused");
        }
        for s in ["64:ff9b::8.8.8.8", "2002:5db8:d822::"] {
            assert!(!is_refused(ip(s)), "{s} must be allowed");
        }
    }

    #[test]
    fn extra_ranges_refused_by_ruling() {
        // Translated form, local-use NAT64 and site-local.
        for s in [
            "::ffff:0:10.0.0.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b:1::1",
            "64:ff9b:1:ffff::8.8.8.8",
            "fec0::1",
            "feff::1",
        ] {
            assert!(is_refused(ip(s)), "{s} must be refused");
        }
        assert!(!is_refused(ip("::ffff:0:8.8.8.8")));
        assert!(!is_refused(ip("64:ff9b::8.8.8.8")));
    }

    #[test]
    fn refuses_host_resolving_public_and_private() {
        let resolver = MapResolver::default().with("mixed.test", &["93.184.216.34", "10.0.0.5"]);
        let url = Url::parse("https://mixed.test/").unwrap();
        assert_eq!(
            validate(&url, &resolver).unwrap(),
            Verdict::Refused(ip("10.0.0.5"))
        );
    }

    #[test]
    fn resolution_failure_is_network_error() {
        let resolver = MapResolver::default();
        let url = Url::parse("https://missing.test/").unwrap();
        assert!(matches!(validate(&url, &resolver), Err(Error::Network(_))));
    }

    #[test]
    fn ip_literal_checked_directly() {
        // An empty resolver proves the literal is not resolved.
        let resolver = MapResolver::default();
        let private = Url::parse("http://127.0.0.1:8080/").unwrap();
        assert_eq!(
            validate(&private, &resolver).unwrap(),
            Verdict::Refused(ip("127.0.0.1"))
        );
        let v6 = Url::parse("http://[fd00:ec2::254]/").unwrap();
        assert_eq!(
            validate(&v6, &resolver).unwrap(),
            Verdict::Refused(ip("fd00:ec2::254"))
        );
        let public = Url::parse("http://[2606:4700::1111]/").unwrap();
        assert_eq!(
            validate(&public, &resolver).unwrap(),
            Verdict::Allowed(vec![ip("2606:4700::1111")])
        );
        assert_eq!(resolver.calls(), 0);
    }
}
