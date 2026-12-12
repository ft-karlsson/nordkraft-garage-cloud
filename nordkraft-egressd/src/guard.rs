//! Where a name really points, and whether that is on the internet.
//!
//! Every sandbox gets this server's address for every name, so the real
//! lookup happens here, once, and the relay connects to exactly the address
//! that was checked. A name that resolves to a private address (the
//! installation's own network, the provider's metadata service, another
//! sandbox) is refused: the way out leads out, never back in.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn in_v4(ip: Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    u32::from(ip) & mask == u32::from(Ipv4Addr::from(net)) & mask
}

/// True for an address a sandbox must never reach through the way out.
pub fn is_refused(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_refused_v4(v4),
        IpAddr::V6(v6) => is_refused_v6(v6),
    }
}

fn is_refused_v4(ip: Ipv4Addr) -> bool {
    const NETS: &[([u8; 4], u32)] = &[
        ([0, 0, 0, 0], 8),      // "this network"
        ([10, 0, 0, 0], 8),     // private (the installation's own network)
        ([100, 64, 0, 0], 10),  // carrier-grade NAT
        ([127, 0, 0, 0], 8),    // loopback
        ([169, 254, 0, 0], 16), // link-local, incl. the metadata address
        ([172, 16, 0, 0], 12),  // private (WireGuard and sandbox ranges)
        ([192, 0, 0, 0], 24),   // protocol assignments
        ([192, 168, 0, 0], 16), // private
        ([198, 18, 0, 0], 15),  // benchmarking
        ([224, 0, 0, 0], 4),    // multicast
        ([240, 0, 0, 0], 4),    // reserved, incl. broadcast
    ];
    NETS.iter().any(|(net, prefix)| in_v4(ip, *net, *prefix))
}

fn is_refused_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_refused_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
        || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (first == 0x0064 && ip.segments()[1] == 0xff9b) // NAT64: an IPv4 address in disguise
}

/// From what a name resolved to, the address to connect to: the first that
/// is on the internet, IPv4 before IPv6. None when there is none, which is
/// refused rather than retried.
pub fn pick_public(resolved: impl IntoIterator<Item = IpAddr>) -> Option<IpAddr> {
    let public: Vec<IpAddr> = resolved.into_iter().filter(|ip| !is_refused(*ip)).collect();
    public
        .iter()
        .find(|ip| ip.is_ipv4())
        .or_else(|| public.first())
        .copied()
}

/// A hostname as the proxy accepts it: lower case, no trailing dot, and only
/// what a DNS name can hold. None for anything else, including an address
/// literal, which names nothing.
pub fn clean_host(raw: &str) -> Option<String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if host.is_empty() || host.len() > 253 || !host.split('.').all(label_ok) {
        return None;
    }
    if host.parse::<IpAddr>().is_ok() || !host.contains('.') {
        return None;
    }
    Some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn private_and_special_addresses_are_refused() {
        for a in [
            "127.0.0.1",
            "10.0.2.20",    // the controller
            "172.20.0.254", // the API on the VPN
            "172.21.3.11",  // another sandbox
            "192.168.1.1",
            "169.254.169.254", // metadata
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.2.20", // a private IPv4 address written as IPv6
            "64:ff9b::a00:214",
            "::",
        ] {
            assert!(is_refused(ip(a)), "{a} must be refused");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for a in [
            "1.1.1.1",
            "93.184.216.34",
            "172.32.0.1",
            "2606:4700:4700::1111",
        ] {
            assert!(!is_refused(ip(a)), "{a} is public");
        }
    }

    #[test]
    fn one_public_address_is_picked_ipv4_first() {
        assert_eq!(
            pick_public([ip("2606:4700::1"), ip("10.0.0.1"), ip("1.1.1.1")]),
            Some(ip("1.1.1.1"))
        );
        assert_eq!(pick_public([ip("2606:4700::1")]), Some(ip("2606:4700::1")));
        // a name that points both out and in is used for its public address only
        assert_eq!(
            pick_public([ip("10.0.2.20"), ip("8.8.8.8")]),
            Some(ip("8.8.8.8"))
        );
        assert_eq!(pick_public([ip("10.0.2.20"), ip("169.254.169.254")]), None);
        assert_eq!(pick_public([]), None);
    }

    #[test]
    fn hostnames_are_cleaned_and_address_literals_are_not_names() {
        assert_eq!(clean_host("Example.COM.").as_deref(), Some("example.com"));
        assert_eq!(
            clean_host(" a-b.example.org ").as_deref(),
            Some("a-b.example.org")
        );
        for bad in [
            "",
            "localhost",
            "10.0.2.20",
            "::1",
            "exa mple.com",
            "-a.com",
            "a..b",
            "a/b.com",
        ] {
            assert_eq!(clean_host(bad), None, "{bad:?}");
        }
        assert_eq!(clean_host(&format!("{}.com", "a".repeat(64))), None);
    }
}
