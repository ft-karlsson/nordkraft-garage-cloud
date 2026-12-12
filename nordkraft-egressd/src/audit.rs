//! One line per finished connection, as JSON on stdout (the journal).

use crate::policy::Verdict;
use serde::Serialize;
use std::net::Ipv4Addr;

#[derive(Debug, Serialize)]
pub struct Line<'a> {
    pub ts: String,
    pub src: Ipv4Addr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<&'a str>,
    pub port: u16,
    /// "tls" (name from the SNI) or "plain" (name from the Host line).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'static str>,
    pub verdict: &'static str,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub ms: u64,
}

pub struct Record<'a> {
    pub src: Ipv4Addr,
    pub host: Option<&'a str>,
    pub port: u16,
    pub mode: Option<&'static str>,
    pub verdict: Verdict,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub ms: u64,
}

pub fn render(r: &Record<'_>, ts: chrono::DateTime<chrono::Utc>) -> String {
    serde_json::to_string(&Line {
        ts: ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        src: r.src,
        host: r.host,
        port: r.port,
        mode: r.mode,
        verdict: r.verdict.as_str(),
        bytes_out: r.bytes_out,
        bytes_in: r.bytes_in,
        ms: r.ms,
    })
    .expect("plain data")
}

pub fn write(r: &Record<'_>) {
    println!("{}", render(r, chrono::Utc::now()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn the_line_has_the_shape_of_the_design() {
        let ts = chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 10, 14, 3)
            .unwrap();
        let line = render(
            &Record {
                src: "172.21.2.12".parse().unwrap(),
                host: Some("example.com"),
                port: 443,
                mode: Some("tls"),
                verdict: Verdict::Allowed,
                bytes_out: 412,
                bytes_in: 1830,
                ms: 96,
            },
            ts,
        );
        assert_eq!(
            line,
            r#"{"ts":"2026-12-20T10:14:03Z","src":"172.21.2.12","host":"example.com","port":443,"mode":"tls","verdict":"allowed","bytes_out":412,"bytes_in":1830,"ms":96}"#
        );
    }

    #[test]
    fn a_refusal_without_a_name_leaves_host_and_mode_out() {
        let ts = chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 10, 14, 3)
            .unwrap();
        let line = render(
            &Record {
                src: "172.21.2.12".parse().unwrap(),
                host: None,
                port: 22,
                mode: None,
                verdict: Verdict::NoRule,
                bytes_out: 0,
                bytes_in: 0,
                ms: 3,
            },
            ts,
        );
        assert!(!line.contains("host") && !line.contains("mode"));
        assert!(line.contains(r#""verdict":"no_rule""#));
    }
}
