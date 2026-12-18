// SPDX-License-Identifier: GPL-3.0-only

//! TCP connections that do not hang on a broken address family.
//!
//! A host often has both an IPv6 and an IPv4 address while only one of them answers: a home
//! router forwarding the port in IPv4 but firewalling IPv6, for instance. Trying the addresses one
//! after the other, as `TcpStream::connect` does, waits for the dead one to time out (about 20 s
//! on Windows) before trying the next. Browsers race them instead ("Happy Eyeballs", RFC 8305);
//! so does this.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use log::debug;
use tokio::net::TcpStream;

/// Delay before starting the attempt on the next address while earlier ones are still pending
/// (RFC 8305 recommends 250 ms).
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);
/// Give up after this, whatever is still pending.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Connects to `host:port`, racing its addresses: IPv6 and IPv4 alternate, a new attempt starts
/// every [`ATTEMPT_DELAY`] or as soon as one fails, and the first connection wins.
pub async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, race(host, port))
        .await
        .map_err(|_| anyhow!("no address of {host}:{port} answered within {CONNECT_TIMEOUT:?}"))?
}

async fn race(host: &str, port: u16) -> Result<TcpStream> {
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("cannot resolve {host}"))?
        .collect();
    let mut pending = interleave(resolved).into_iter();
    let mut attempts = FuturesUnordered::new();
    let mut last_error = None;
    loop {
        if attempts.is_empty() {
            let Some(addr) = pending.next() else { break };
            attempts.push(attempt(addr));
        }
        tokio::select! {
            Some((addr, result)) = attempts.next() => match result {
                Ok(stream) => {
                    debug!("connected to {addr}");
                    return Ok(stream);
                }
                Err(e) => {
                    debug!("{addr}: {e}");
                    last_error = Some(anyhow!(e).context(format!("cannot connect to {addr}")));
                    // A failure starts the next attempt at once.
                    if let Some(addr) = pending.next() {
                        attempts.push(attempt(addr));
                    }
                }
            },
            _ = tokio::time::sleep(ATTEMPT_DELAY), if pending.len() > 0 => {
                if let Some(addr) = pending.next() {
                    attempts.push(attempt(addr));
                }
            }
        }
    }
    match last_error {
        Some(e) => Err(e),
        None => bail!("{host} has no address"),
    }
}

async fn attempt(addr: SocketAddr) -> (SocketAddr, std::io::Result<TcpStream>) {
    (addr, TcpStream::connect(addr).await)
}

/// IPv6 first, then alternating families, keeping the resolver's order within each.
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let (v6, v4): (Vec<_>, Vec<_>) = addrs.into_iter().partition(SocketAddr::is_ipv6);
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let (mut v6, mut v4) = (v6.into_iter(), v4.into_iter());
    loop {
        match (v6.next(), v4.next()) {
            (None, None) => return out,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn families_alternate_ipv6_first() {
        let a: Vec<SocketAddr> = ["1.1.1.1:1", "[::1]:1", "2.2.2.2:1", "[::2]:1", "3.3.3.3:1"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let order: Vec<String> = interleave(a).iter().map(ToString::to_string).collect();
        assert_eq!(
            order,
            ["[::1]:1", "1.1.1.1:1", "[::2]:1", "2.2.2.2:1", "3.3.3.3:1"]
        );
    }

    /// An address that never answers must not delay a working one.
    #[tokio::test]
    async fn a_dead_address_does_not_block() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // 192.0.2.0/24 is reserved for documentation: nothing answers there.
        let dead: SocketAddr = format!("192.0.2.1:{port}").parse().unwrap();
        let live: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let start = std::time::Instant::now();
        let mut pending = vec![dead, live].into_iter();
        let mut attempts = FuturesUnordered::new();
        attempts.push(attempt(pending.next().unwrap()));
        tokio::time::sleep(ATTEMPT_DELAY).await;
        attempts.push(attempt(pending.next().unwrap()));
        let (addr, result) = attempts.next().await.unwrap();
        assert_eq!(addr, live);
        assert!(result.is_ok());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
