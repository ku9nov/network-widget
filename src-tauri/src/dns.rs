use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

const TIMEOUT: Duration = Duration::from_secs(2);

// A fresh random name each time keeps the router's cache out of the answer, so a resolver
// whose upstream is gone cannot hide behind cached entries. NXDOMAIN still proves the
// whole chain answered.
pub async fn probe(server: IpAddr, iface: u32) -> Option<f64> {
    let id: u16 = rand::random();
    let name = format!("nw-{:016x}.example.com", rand::random::<u64>());
    let sock = socket(iface).ok()?;
    let start = Instant::now();
    sock.send_to(&query(id, &name), SocketAddr::new(server, 53)).await.ok()?;
    let mut buf = [0u8; 512];
    let ok = tokio::time::timeout(TIMEOUT, async {
        loop {
            let (n, from) = sock.recv_from(&mut buf).await.ok()?;
            if from.ip() != server {
                continue;
            }
            if let Some(ok) = verdict(&buf[..n], id) {
                return Some(ok);
            }
        }
    })
    .await
    .ok()
    .flatten()?;
    ok.then(|| start.elapsed().as_secs_f64() * 1000.0)
}

fn socket(iface: u32) -> io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
    s.bind_device_by_index_v4(std::num::NonZeroU32::new(iface))?;
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    let _ = iface;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
    UdpSocket::from_std(s.into())
}

pub fn query(id: u16, name: &str) -> Vec<u8> {
    let mut q = Vec::with_capacity(17 + name.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    q
}

// None: not a response to this query. Some(false): the resolver answered with a failure
// (SERVFAIL, REFUSED), which is what a forwarder with a dead or missing upstream returns.
pub fn verdict(resp: &[u8], id: u16) -> Option<bool> {
    if resp.len() < 12 || resp[..2] != id.to_be_bytes() || resp[2] & 0x80 == 0 {
        return None;
    }
    Some(matches!(resp[3] & 0x0f, 0 | 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_encoding() {
        let q = query(0xabcd, "a.bc");
        assert_eq!(q, [0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 2, b'b', b'c', 0, 0, 1, 0, 1]);
    }

    fn resp(id: u16, flags: [u8; 2]) -> Vec<u8> {
        let mut r = id.to_be_bytes().to_vec();
        r.extend_from_slice(&flags);
        r.extend_from_slice(&[0; 8]);
        r
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict(&resp(7, [0x81, 0x80]), 7), Some(true), "NOERROR");
        assert_eq!(verdict(&resp(7, [0x81, 0x83]), 7), Some(true), "NXDOMAIN");
        assert_eq!(verdict(&resp(7, [0x81, 0x82]), 7), Some(false), "SERVFAIL");
        assert_eq!(verdict(&resp(7, [0x81, 0x85]), 7), Some(false), "REFUSED");
        assert_eq!(verdict(&resp(8, [0x81, 0x80]), 7), None, "other id");
        assert_eq!(verdict(&resp(7, [0x01, 0x00]), 7), None, "a query, not a response");
        assert_eq!(verdict(&[0, 7], 7), None, "truncated");
    }

    #[tokio::test]
    #[ignore = "hits the real network"]
    async fn live_router_and_public() {
        let l = crate::monitor::physical_link().expect("link");
        let r = probe(l.gateway, l.index).await;
        let p = probe(crate::monitor::CLOUDFLARE, l.index).await;
        println!("router {} {r:?} | 1.1.1.1 {p:?}", l.gateway);
        assert!(r.is_some() || p.is_some());
    }
}
