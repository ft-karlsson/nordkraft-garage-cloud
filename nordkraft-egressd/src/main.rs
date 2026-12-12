//! nordkraft-egressd — the one way out of a Nordkraft installation.
//!
//! The miniature: the real daemon in its final place, with almost
//! everything left out. A sandbox's resolver is this server, and every name
//! resolves to this server (`dns`). Its connection is redirected to one
//! listener, which reads the name it wants from the first bytes (`accept`),
//! asks whether that is allowed (`policy`: yes, for a known source, on the
//! web ports), looks the name up for real and refuses anything that is not
//! on the internet (`guard`), then copies the bytes unopened (`relay`) and
//! writes one line about it (`audit`).
//!
//! What comes later adds files and fills in `policy::decide`: state from the
//! controller instead of an environment file, policy layers, `tcp` rules,
//! and TLS termination for secrets. See egressd-design.md.

mod accept;
mod audit;
mod config;
mod dns;
mod guard;
mod policy;
mod relay;

use std::sync::Arc;

const USAGE: &str = "\
nordkraft-egressd — the one way out of a Nordkraft installation

  nordkraft-egressd              run (configuration from the environment)
  nordkraft-egressd --print-nft  print the nft rules that redirect sandbox
                                 connections to the listener, and exit
  nordkraft-egressd --version

Environment
  EGRESS_LISTEN        this server's address on the private network (required)
  EGRESS_SOURCES       who may use the way out, e.g. 172.21.0.0/16,10.0.2.30 (required)
  EGRESS_PUBLIC_IFACE  outgoing connections leave through this interface only
  EGRESS_PROXY_PORT    the listener (default 15001)
  EGRESS_IDLE_SECS     close a relay after this long without a byte (default 300)
";

#[tokio::main]
async fn main() {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version") => {
            println!("nordkraft-egressd {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("-h" | "--help") => {
            print!("{USAGE}");
            return;
        }
        Some("--print-nft") | None => {}
        Some(other) => {
            eprintln!("unknown argument: {other}\n\n{USAGE}");
            std::process::exit(2);
        }
    }

    let cfg = match config::Config::from_env() {
        Ok(cfg) => Arc::new(cfg),
        Err(e) => {
            eprintln!("FATAL: {e}");
            std::process::exit(1);
        }
    };
    if arg.as_deref() == Some("--print-nft") {
        print!("{}", config::render_redirect(&cfg));
        return;
    }

    eprintln!(
        "nordkraft-egressd {}: DNS on {}:53, proxy on {}:{}, {} source range(s), out via {}",
        env!("CARGO_PKG_VERSION"),
        cfg.listen,
        cfg.listen,
        cfg.proxy_port,
        cfg.sources.len(),
        cfg.public_iface.as_deref().unwrap_or("the routing table")
    );
    eprintln!("miniature: every public destination is allowed on ports 80 and 443, and logged");

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("signal handler");
    let failed = tokio::select! {
        r = dns::serve_udp(Arc::clone(&cfg)) => ("DNS (UDP 53)", r),
        r = dns::serve_tcp(Arc::clone(&cfg)) => ("DNS (TCP 53)", r),
        r = accept::serve(Arc::clone(&cfg)) => ("proxy listener", r),
        _ = term.recv() => return,
        _ = tokio::signal::ctrl_c() => return,
    };
    if let (what, Err(e)) = failed {
        eprintln!("FATAL: {what}: {e}");
    }
    std::process::exit(1);
}
