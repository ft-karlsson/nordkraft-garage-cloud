//! The one place a connection is allowed or refused by rule.
//!
//! In the miniature the rule is: a known source may go to any name on the
//! web ports. The policy layers of the full design (platform, installation,
//! tenant, sandbox) replace the body of `decide` and nothing else.

use crate::config::Config;
use std::net::Ipv4Addr;

/// The outcome of one connection, as it is written to the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    /// The source is not one this installation sends out.
    NoPolicy,
    /// No rule covers it: no name could be read, or a port other than 80/443.
    NoRule,
    /// The name resolves to an address that is not on the internet.
    PrivateAddressRefused,
    UpstreamUnreachable,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Allowed => "allowed",
            Verdict::NoPolicy => "no_policy",
            Verdict::NoRule => "no_rule",
            Verdict::PrivateAddressRefused => "private_address_refused",
            Verdict::UpstreamUnreachable => "upstream_unreachable",
        }
    }
}

/// May `source` open a connection to `host` on `port`? `host` is None when
/// no name could be read from the first bytes.
pub fn decide(cfg: &Config, source: Ipv4Addr, host: Option<&str>, port: u16) -> Verdict {
    if !cfg.allows_source(source) {
        return Verdict::NoPolicy;
    }
    match (host, port) {
        (Some(_), 80 | 443) => Verdict::Allowed,
        _ => Verdict::NoRule,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::from_lookup(|k| match k {
            "EGRESS_LISTEN" => Some("10.0.2.40".into()),
            "EGRESS_SOURCES" => Some("172.21.0.0/16,10.0.2.30".into()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn decisions() {
        let sandbox: Ipv4Addr = "172.21.2.12".parse().unwrap();
        let worker: Ipv4Addr = "10.0.2.30".parse().unwrap();
        let stranger: Ipv4Addr = "10.0.2.99".parse().unwrap();
        let cases = [
            (sandbox, Some("example.com"), 443, Verdict::Allowed),
            (sandbox, Some("example.com"), 80, Verdict::Allowed),
            (worker, Some("archive.ubuntu.com"), 80, Verdict::Allowed),
            (sandbox, None, 443, Verdict::NoRule),
            (sandbox, Some("example.com"), 22, Verdict::NoRule),
            (sandbox, Some("example.com"), 8443, Verdict::NoRule),
            (stranger, Some("example.com"), 443, Verdict::NoPolicy),
            (stranger, None, 22, Verdict::NoPolicy),
        ];
        for (src, host, port, want) in cases {
            assert_eq!(
                decide(&cfg(), src, host, port),
                want,
                "{src} {host:?} {port}"
            );
        }
    }
}
