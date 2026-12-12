//! The outgoing half: one new connection from the public interface, and
//! bytes copied both ways without being looked at.

use crate::config::Config;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn connect(cfg: &Config, target: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = if target.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    if let Some(iface) = &cfg.public_iface {
        // Out through the public interface only, whatever the routing table
        // would have chosen.
        socket.bind_device(Some(iface.as_bytes()))?;
    }
    match tokio::time::timeout(CONNECT_TIMEOUT, socket.connect(target)).await {
        Ok(result) => result,
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

/// Copy until both sides are done, or nothing moves for `idle`. `first` is
/// what was already read from the client while finding the name. Returns
/// (bytes client → upstream, bytes upstream → client).
pub async fn relay(
    mut client: TcpStream,
    mut upstream: TcpStream,
    first: &[u8],
    idle: Duration,
) -> (u64, u64) {
    let (mut out, mut back) = (0u64, 0u64);
    if upstream.write_all(first).await.is_err() {
        return (out, back);
    }
    out += first.len() as u64;

    let (mut client_r, mut client_w) = client.split();
    let (mut up_r, mut up_w) = upstream.split();
    let (mut a, mut b) = (vec![0u8; 16 * 1024], vec![0u8; 16 * 1024]);
    let (mut client_open, mut up_open) = (true, true);

    while client_open || up_open {
        tokio::select! {
            read = client_r.read(&mut a), if client_open => match read {
                Ok(n) if n > 0 => {
                    if up_w.write_all(&a[..n]).await.is_err() { break; }
                    out += n as u64;
                }
                _ => {
                    client_open = false;
                    let _ = up_w.shutdown().await;
                }
            },
            read = up_r.read(&mut b), if up_open => match read {
                Ok(n) if n > 0 => {
                    if client_w.write_all(&b[..n]).await.is_err() { break; }
                    back += n as u64;
                }
                _ => {
                    up_open = false;
                    let _ = client_w.shutdown().await;
                }
            },
            _ = tokio::time::sleep(idle) => break,
        }
    }
    (out, back)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// client ⇄ (accepted, relay, dialled) ⇄ upstream, all on loopback.
    async fn pair() -> (TcpStream, TcpStream, TcpStream, TcpStream) {
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let back = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(front.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = front.accept().await.unwrap();
        let dialled = TcpStream::connect(back.local_addr().unwrap())
            .await
            .unwrap();
        let (upstream, _) = back.accept().await.unwrap();
        (client, accepted, dialled, upstream)
    }

    #[tokio::test]
    async fn bytes_go_both_ways_and_are_counted() {
        let (mut client, accepted, dialled, mut upstream) = pair().await;
        let relay = tokio::spawn(relay(accepted, dialled, b"hello ", Duration::from_secs(5)));

        client.write_all(b"world").await.unwrap();
        let mut got = [0u8; 11];
        upstream.read_exact(&mut got).await.unwrap();
        assert_eq!(
            &got, b"hello world",
            "the first bytes are sent on ahead of the rest"
        );

        upstream.write_all(b"response!").await.unwrap();
        let mut got = [0u8; 9];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"response!");

        drop(client);
        drop(upstream);
        assert_eq!(relay.await.unwrap(), (11, 9));
    }

    #[tokio::test]
    async fn a_half_close_lets_the_answer_finish() {
        let (mut client, accepted, dialled, mut upstream) = pair().await;
        let relay = tokio::spawn(relay(accepted, dialled, b"", Duration::from_secs(5)));

        client.write_all(b"request").await.unwrap();
        client.shutdown().await.unwrap(); // done sending, still reading
        let mut req = Vec::new();
        upstream.read_to_end(&mut req).await.unwrap();
        assert_eq!(req, b"request");

        upstream.write_all(b"late answer").await.unwrap();
        drop(upstream);
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"late answer");
        assert_eq!(relay.await.unwrap(), (7, 11));
    }

    #[tokio::test]
    async fn an_idle_relay_is_closed() {
        let (mut client, accepted, dialled, _upstream) = pair().await;
        let relay = tokio::spawn(relay(accepted, dialled, b"", Duration::from_millis(100)));
        assert_eq!(relay.await.unwrap(), (0, 0));
        let mut buf = [0u8; 1];
        assert_eq!(
            client.read(&mut buf).await.unwrap(),
            0,
            "the client sees the close"
        );
    }
}
