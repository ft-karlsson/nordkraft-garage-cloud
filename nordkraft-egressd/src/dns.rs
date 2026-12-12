//! DNS steering: every name a sandbox asks for is this server.
//!
//! A sandbox's resolver is the egress address. Each `A` question from an
//! allowed source is answered with that same address, so whatever the
//! sandbox connects to next arrives here, where the name is read again from
//! the connection itself (SNI or Host) and looked up for real. `AAAA` gets
//! an empty answer: there is no IPv6 path. Other sources get no answer.

use crate::config::Config;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

pub const TTL: u32 = 30;
const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;
const RCODE_FORMERR: u8 = 1;
const RCODE_NOTIMP: u8 = 4;

/// Build the reply to one DNS message, or None when the bytes are not a
/// query worth answering (too short, or already a response).
pub fn answer(query: &[u8], address: Ipv4Addr) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([query[2], query[3]]);
    if flags & 0x8000 != 0 {
        return None; // a response, not a question
    }
    let opcode = (flags >> 11) & 0xf;
    let qdcount = u16::from_be_bytes([query[4], query[5]]);

    // Header of the reply: same id, QR + RA, the asker's opcode and RD.
    let reply_header = |rcode: u8, qd: u16, an: u16| {
        let mut h = Vec::with_capacity(64);
        h.extend_from_slice(&query[0..2]);
        let out_flags = 0x8000 | (opcode << 11) | (flags & 0x0100) | 0x0080 | rcode as u16;
        h.extend_from_slice(&out_flags.to_be_bytes());
        h.extend_from_slice(&qd.to_be_bytes());
        h.extend_from_slice(&an.to_be_bytes());
        h.extend_from_slice(&[0, 0, 0, 0]);
        h
    };

    if opcode != 0 {
        return Some(reply_header(RCODE_NOTIMP, 0, 0));
    }
    if qdcount != 1 {
        return Some(reply_header(RCODE_FORMERR, 0, 0));
    }

    // The one question: labels up to the root, then type and class.
    let mut i = 12;
    loop {
        let len = *query.get(i)? as usize;
        if len == 0 {
            i += 1;
            break;
        }
        if len & 0xc0 != 0 {
            return Some(reply_header(RCODE_FORMERR, 0, 0)); // no pointers in a question
        }
        i += 1 + len;
        if i - 12 > 255 {
            return Some(reply_header(RCODE_FORMERR, 0, 0));
        }
    }
    let end = i + 4;
    if query.len() < end {
        return Some(reply_header(RCODE_FORMERR, 0, 0));
    }
    let qtype = u16::from_be_bytes([query[i], query[i + 1]]);
    let qclass = u16::from_be_bytes([query[i + 2], query[i + 3]]);
    let question = &query[12..end];

    let steer = qtype == TYPE_A && qclass == CLASS_IN;
    let mut out = reply_header(0, 1, steer as u16);
    out.extend_from_slice(question);
    if steer {
        out.extend_from_slice(&[0xc0, 0x0c]); // the name asked for
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&TTL.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&address.octets());
    }
    Some(out)
}

fn allowed(cfg: &Config, peer: SocketAddr) -> bool {
    matches!(peer.ip(), IpAddr::V4(ip) if cfg.allows_source(ip))
}

pub async fn serve_udp(cfg: Arc<Config>) -> std::io::Result<()> {
    let socket = UdpSocket::bind((cfg.listen, 53)).await?;
    let mut buf = [0u8; 1500];
    loop {
        let (n, peer) = socket.recv_from(&mut buf).await?;
        if !allowed(&cfg, peer) {
            continue;
        }
        if let Some(reply) = answer(&buf[..n], cfg.listen) {
            let _ = socket.send_to(&reply, peer).await;
        }
    }
}

pub async fn serve_tcp(cfg: Arc<Config>) -> std::io::Result<()> {
    let listener = TcpListener::bind((cfg.listen, 53)).await?;
    loop {
        let (mut stream, peer) = listener.accept().await?;
        if !allowed(&cfg, peer) {
            continue;
        }
        let address = cfg.listen;
        tokio::spawn(async move {
            let work = async {
                loop {
                    let len = stream.read_u16().await? as usize;
                    let mut msg = vec![0u8; len];
                    stream.read_exact(&mut msg).await?;
                    let Some(reply) = answer(&msg, address) else {
                        break;
                    };
                    stream.write_u16(reply.len() as u16).await?;
                    stream.write_all(&reply).await?;
                }
                Ok::<_, std::io::Error>(())
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), work).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 40);

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&CLASS_IN.to_be_bytes());
        q
    }

    #[test]
    fn every_a_question_is_answered_with_this_server() {
        let q = query("registry.npmjs.org", TYPE_A);
        let r = answer(&q, ME).unwrap();
        assert_eq!(&r[0..2], &[0xab, 0xcd], "same id");
        assert_eq!(r[2] & 0x80, 0x80, "a response");
        assert_eq!(r[3] & 0x0f, 0, "no error");
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1, "one answer");
        assert_eq!(&r[12..q.len()], &q[12..], "the question is echoed");
        assert_eq!(&r[r.len() - 4..], &[10, 0, 2, 40]);
        let ttl = u32::from_be_bytes(r[r.len() - 10..r.len() - 6].try_into().unwrap());
        assert_eq!(ttl, TTL);
    }

    #[test]
    fn aaaa_and_other_types_get_an_empty_answer() {
        for qtype in [28u16, 15, 16, 33] {
            let r = answer(&query("example.com", qtype), ME).unwrap();
            assert_eq!(r[3] & 0x0f, 0, "no error for type {qtype}");
            assert_eq!(
                u16::from_be_bytes([r[6], r[7]]),
                0,
                "no answer for type {qtype}"
            );
        }
    }

    #[test]
    fn malformed_messages_never_panic() {
        assert_eq!(answer(&[], ME), None);
        assert_eq!(answer(&[0; 11], ME), None);
        let mut response = query("example.com", TYPE_A);
        response[2] |= 0x80;
        assert_eq!(answer(&response, ME), None, "responses are ignored");

        let mut truncated = query("example.com", TYPE_A);
        truncated.truncate(20);
        assert_eq!(answer(&truncated, ME), None);

        let mut pointer = query("example.com", TYPE_A);
        pointer[12] = 0xc0;
        assert_eq!(answer(&pointer, ME).unwrap()[3] & 0x0f, RCODE_FORMERR);

        let mut two = query("example.com", TYPE_A);
        two[5] = 2;
        assert_eq!(answer(&two, ME).unwrap()[3] & 0x0f, RCODE_FORMERR);

        let mut update = query("example.com", TYPE_A);
        update[2] = 0x28; // opcode 5
        assert_eq!(answer(&update, ME).unwrap()[3] & 0x0f, RCODE_NOTIMP);

        // every prefix of a valid query
        let q = query("a.very.long.example.com", TYPE_A);
        for n in 0..q.len() {
            let _ = answer(&q[..n], ME);
        }
    }
}
