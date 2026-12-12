//! The listener every sandbox connection lands on, and the reading of the
//! one thing the proxy needs from it: the name.
//!
//! One nft rule rewrites every TCP port a sandbox dials on the egress
//! address to this listener (`config::render_redirect`). The port the
//! sandbox meant is read back with SO_ORIGINAL_DST. The name comes from the
//! first bytes: the SNI of a TLS ClientHello, or the Host line of a plain
//! HTTP request on port 80. Nothing else is read, and TLS is never opened.

use crate::audit::{self, Record};
use crate::config::Config;
use crate::guard;
use crate::policy::{self, Verdict};
use crate::relay;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

/// A ClientHello fits in one TLS record; a request head is cut off here.
const MAX_FIRST_BYTES: usize = 16 * 1024 + 5;
const FIRST_BYTES_TIMEOUT: Duration = Duration::from_secs(5);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the first bytes of a connection say about where it wants to go.
#[derive(Debug, PartialEq, Eq)]
pub enum Sniff {
    /// A TLS ClientHello naming this host.
    Tls(String),
    /// A plain HTTP request with this Host.
    Plain(String),
    /// Not enough bytes yet to tell.
    NeedMore,
    /// Nothing the proxy can route by.
    Nothing,
}

pub fn sniff(buf: &[u8], port: u16) -> Sniff {
    match buf.first() {
        None => Sniff::NeedMore,
        Some(0x16) => match sni(buf) {
            Ok(Some(name)) => Sniff::Tls(name),
            Ok(None) => Sniff::Nothing,
            Err(Incomplete) => Sniff::NeedMore,
        },
        Some(_) if port == 80 => match http_host(buf) {
            Ok(Some(name)) => Sniff::Plain(name),
            Ok(None) => Sniff::Nothing,
            Err(Incomplete) => Sniff::NeedMore,
        },
        Some(_) => Sniff::Nothing,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Incomplete;

/// A cursor over bytes that turns "ran off the end" into None.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<usize> {
        self.take(1).map(|b| b[0] as usize)
    }
    fn u16(&mut self) -> Option<usize> {
        self.take(2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
    }
}

/// The server name in a TLS ClientHello. Err when the record has not fully
/// arrived; Ok(None) when the bytes are not a ClientHello or carry no name.
pub fn sni(buf: &[u8]) -> Result<Option<String>, Incomplete> {
    if buf.len() < 5 {
        return Err(Incomplete);
    }
    if buf[0] != 0x16 || buf[1] != 0x03 {
        return Ok(None);
    }
    let record_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if record_len > 16 * 1024 {
        return Ok(None);
    }
    if buf.len() < 5 + record_len {
        return Err(Incomplete);
    }
    Ok(sni_in_handshake(&buf[5..5 + record_len]))
}

fn sni_in_handshake(record: &[u8]) -> Option<String> {
    let mut b = Bytes(record);
    if b.u8()? != 0x01 {
        return None; // not a ClientHello
    }
    b.take(3)?; // handshake length
    b.take(2)?; // client version
    b.take(32)?; // random
    let n = b.u8()?;
    b.take(n)?; // session id
    let n = b.u16()?;
    b.take(n)?; // cipher suites
    let n = b.u8()?;
    b.take(n)?; // compression methods
    let n = b.u16()?;
    let mut exts = Bytes(b.take(n)?);
    while !exts.0.is_empty() {
        let ext_type = exts.u16()?;
        let n = exts.u16()?;
        let mut data = Bytes(exts.take(n)?);
        if ext_type != 0 {
            continue;
        }
        let n = data.u16()?;
        let mut names = Bytes(data.take(n)?);
        while !names.0.is_empty() {
            let name_type = names.u8()?;
            let n = names.u16()?;
            let name = names.take(n)?;
            if name_type == 0 {
                return std::str::from_utf8(name).ok().map(str::to_string);
            }
        }
        return None;
    }
    None
}

/// The Host of a plain HTTP/1 request. Err while the header block has not
/// ended; Ok(None) when this is not HTTP or has no Host line. Only the
/// request line's shape and the Host line are looked at.
pub fn http_host(buf: &[u8]) -> Result<Option<String>, Incomplete> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() >= 8 * 1024 {
            Ok(None)
        } else {
            Err(Incomplete)
        };
    };
    let Ok(head) = std::str::from_utf8(&buf[..end]) else {
        return Ok(None);
    };
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or("");
    let mut parts = request.split(' ');
    let (method, version) = (parts.next().unwrap_or(""), parts.nth(1).unwrap_or(""));
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !version.starts_with("HTTP/1.")
    {
        return Ok(None);
    }
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("host") {
            let value = value.trim();
            // "example.com:8080" names example.com; "[::1]:80" names nothing.
            let host = match value.rsplit_once(':') {
                Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
                _ => value,
            };
            return Ok(Some(host.to_string()));
        }
    }
    Ok(None)
}

/// The address a redirected connection was dialled to (SO_ORIGINAL_DST).
/// None for a connection that came straight to the listener.
fn original_dst(stream: &TcpStream) -> Option<SocketAddr> {
    const SO_ORIGINAL_DST: libc::c_int = 80;
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `addr` and `len` are valid for the call and sized for an IPv4
    // socket address, which is what the kernel writes for an IPv4 socket.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_IP,
            SO_ORIGINAL_DST,
            &mut addr as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
    Some(SocketAddr::new(IpAddr::V4(ip), u16::from_be(addr.sin_port)))
}

pub async fn serve(cfg: Arc<Config>) -> std::io::Result<()> {
    let listener = TcpListener::bind((cfg.listen, cfg.proxy_port)).await?;
    loop {
        let (stream, peer) = listener.accept().await?;
        let IpAddr::V4(source) = peer.ip() else {
            continue;
        };
        // The port the sandbox dialled. A direct connection to the listener
        // has none, and its own port matches no rule.
        let port = original_dst(&stream).map_or(cfg.proxy_port, |a| a.port());
        let cfg = Arc::clone(&cfg);
        tokio::spawn(async move { handle(&cfg, stream, source, port).await });
    }
}

/// One connection from accept to audit line.
pub async fn handle(cfg: &Config, mut client: TcpStream, source: Ipv4Addr, port: u16) {
    let started = Instant::now();
    let mut record = Record {
        src: source,
        host: None,
        port,
        mode: None,
        verdict: Verdict::NoPolicy,
        bytes_out: 0,
        bytes_in: 0,
        ms: 0,
    };
    let mut host_name: Option<String> = None;
    let mut first = Vec::new();

    'conn: {
        // An unknown source is not read from at all.
        if !cfg.allows_source(source) {
            break 'conn;
        }

        let sniffed = read_first_bytes(&mut client, &mut first, port).await;
        let (name, mode) = match sniffed {
            Sniff::Tls(n) => (guard::clean_host(&n), Some("tls")),
            Sniff::Plain(n) => (guard::clean_host(&n), Some("plain")),
            Sniff::NeedMore | Sniff::Nothing => (None, None),
        };
        record.mode = name.as_ref().and(mode);
        host_name = name;

        record.verdict = policy::decide(cfg, source, host_name.as_deref(), port);
        if record.verdict != Verdict::Allowed {
            break 'conn;
        }
        let host = host_name.as_deref().expect("allowed implies a name");

        let resolved: Vec<IpAddr> = match tokio::time::timeout(
            RESOLVE_TIMEOUT,
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            Ok(Ok(addrs)) => addrs.map(|a| a.ip()).collect(),
            _ => Vec::new(),
        };
        if resolved.is_empty() {
            record.verdict = Verdict::UpstreamUnreachable;
            break 'conn;
        }
        // Connect to exactly the address that was checked, never the name again.
        let Some(target) = guard::pick_public(resolved) else {
            record.verdict = Verdict::PrivateAddressRefused;
            break 'conn;
        };

        let Ok(upstream) = relay::connect(cfg, SocketAddr::new(target, port)).await else {
            record.verdict = Verdict::UpstreamUnreachable;
            break 'conn;
        };
        let (out, back) = relay::relay(client, upstream, &first, cfg.idle).await;
        record.bytes_out = out;
        record.bytes_in = back;
        record.host = host_name.as_deref();
        record.ms = started.elapsed().as_millis() as u64;
        audit::write(&record);
        return;
    }

    record.host = host_name.as_deref();
    record.ms = started.elapsed().as_millis() as u64;
    audit::write(&record);
}

/// Read until the first bytes say where the connection wants to go, or
/// until it is clear they never will.
async fn read_first_bytes(client: &mut TcpStream, first: &mut Vec<u8>, port: u16) -> Sniff {
    let read = async {
        let mut chunk = [0u8; 4096];
        loop {
            match client.read(&mut chunk).await {
                Ok(0) | Err(_) => return Sniff::Nothing,
                Ok(n) => first.extend_from_slice(&chunk[..n]),
            }
            match sniff(first, port) {
                Sniff::NeedMore if first.len() < MAX_FIRST_BYTES => continue,
                Sniff::NeedMore => return Sniff::Nothing,
                decided => return decided,
            }
        }
    };
    tokio::time::timeout(FIRST_BYTES_TIMEOUT, read)
        .await
        .unwrap_or(Sniff::Nothing)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal but well-formed TLS 1.2-style ClientHello with the given
    /// extensions (type, data).
    fn client_hello(exts: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut ext_bytes = Vec::new();
        for (t, data) in exts {
            ext_bytes.extend_from_slice(&t.to_be_bytes());
            ext_bytes.extend_from_slice(&(data.len() as u16).to_be_bytes());
            ext_bytes.extend_from_slice(data);
        }
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[7u8; 32]);
        body.push(0); // session id
        body.extend_from_slice(&[0, 2, 0x13, 0x01]); // one cipher suite
        body.extend_from_slice(&[1, 0]); // null compression
        body.extend_from_slice(&(ext_bytes.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext_bytes);

        let mut hs = vec![0x01, 0, (body.len() >> 8) as u8, body.len() as u8];
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 0x03, 0x01, (hs.len() >> 8) as u8, hs.len() as u8];
        rec.extend_from_slice(&hs);
        rec
    }

    fn sni_ext(name: &str) -> (u16, Vec<u8>) {
        let mut entry = vec![0u8];
        entry.extend_from_slice(&(name.len() as u16).to_be_bytes());
        entry.extend_from_slice(name.as_bytes());
        let mut data = (entry.len() as u16).to_be_bytes().to_vec();
        data.extend_from_slice(&entry);
        (0, data)
    }

    #[test]
    fn sni_is_read_wherever_the_extension_sits() {
        let hello = client_hello(&[
            (0x002b, vec![2, 3, 4]),
            sni_ext("registry.npmjs.org"),
            (0x0010, vec![0, 3, 2, b'h', b'2']),
        ]);
        assert_eq!(sni(&hello), Ok(Some("registry.npmjs.org".to_string())));
        assert_eq!(
            sniff(&hello, 443),
            Sniff::Tls("registry.npmjs.org".to_string())
        );
        // TLS is recognised by its first bytes, not by the port
        assert_eq!(
            sniff(&hello, 80),
            Sniff::Tls("registry.npmjs.org".to_string())
        );
    }

    #[test]
    fn a_hello_that_has_not_fully_arrived_asks_for_more() {
        let hello = client_hello(&[sni_ext("example.com")]);
        for n in 1..hello.len() {
            assert_eq!(sni(&hello[..n]), Err(Incomplete), "prefix of {n} bytes");
        }
        assert_eq!(sniff(&[], 443), Sniff::NeedMore);
    }

    #[test]
    fn hellos_without_a_name_and_garbage_are_nothing() {
        assert_eq!(sni(&client_hello(&[(0x002b, vec![2, 3, 4])])), Ok(None));
        assert_eq!(sni(&client_hello(&[])), Ok(None));
        // a record that claims to be longer than TLS allows
        assert_eq!(sni(&[0x16, 0x03, 0x01, 0xff, 0xff, 1, 2, 3]), Ok(None));
        // TLS-looking header, then lengths that run off the end: never a panic
        let mut broken = client_hello(&[sni_ext("example.com")]);
        let len = broken.len();
        broken[len - 12] = 0xff;
        let _ = sni(&broken);
        // SSH on 22, and anything that is not TLS on 443
        assert_eq!(sniff(b"SSH-2.0-OpenSSH_9.6\r\n", 22), Sniff::Nothing);
        assert_eq!(
            sniff(b"GET / HTTP/1.1\r\nHost: a.example\r\n\r\n", 443),
            Sniff::Nothing
        );
    }

    #[test]
    fn host_line_is_read_from_a_plain_request() {
        let req = b"GET /simple/ HTTP/1.1\r\nUser-Agent: pip\r\nhOsT:  Pypi.Org:80 \r\nAccept: */*\r\n\r\n";
        assert_eq!(http_host(req), Ok(Some("Pypi.Org".to_string())));
        assert_eq!(sniff(req, 80), Sniff::Plain("Pypi.Org".to_string()));
        assert_eq!(
            http_host(b"POST /x HTTP/1.0\r\nHost: [::1]:80\r\n\r\n"),
            Ok(Some("[::1]".to_string())),
            "an address literal is passed on as written; guard::clean_host refuses it"
        );
    }

    #[test]
    fn plain_requests_without_a_usable_host_are_nothing() {
        assert_eq!(
            http_host(b"GET / HTTP/1.1\r\nAccept: */*\r\n\r\n"),
            Ok(None)
        );
        assert_eq!(http_host(b"hello there\r\n\r\n"), Ok(None));
        assert_eq!(
            http_host(b"GET / HTTP/1.1\r\nHost: a.exam"),
            Err(Incomplete)
        );
        assert_eq!(
            http_host(&vec![b'a'; 9000]),
            Ok(None),
            "a header block that never ends"
        );
    }
}
