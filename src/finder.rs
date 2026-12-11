//! Find Note 4s on the network: the bound one by its id when its IP has changed (DHCP), or all
//! of them for the device list in the settings strip.
//!
//! The device announces `_zectrix._udp` over mDNS with a TXT record `id=<12 hex>`. Multicast
//! only reaches the local network, but the device also answers a plain query sent straight to
//! its port 5353, and that crosses routers and VPNs. So: ask every address in the /24s worth
//! searching (and the mDNS group, for devices on this PC's own network) and read the ids.
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

const SERVICE: &str = "_zectrix._udp.local";
const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
// Sent all at once, the queries make the router ARP for 250 absent hosts in one go and the
// device's answer is often lost (3 in 10 got through, over the VPN). Spread out to one per
// 15 ms per /24, about 4 s a round, 7 in 8 rounds get an answer.
const PACE: Duration = Duration::from_millis(15);
const LISTEN: Duration = Duration::from_millis(1000);

/// Where the device with this id is now, searching the /24 around `near` (and the mDNS group).
/// Returns as soon as it answers; about 9 s when it isn't there.
pub async fn locate(id: &str, near: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
    let mut found = None;
    search(near.as_slice(), 2, |ip, got| {
        if got.eq_ignore_ascii_case(id) {
            found = Some(ip);
        }
        found.is_some()
    })
    .await;
    found
}

/// Every Note 4 that answers in the /24s around `near` and this PC's own: (IP, id), by IP.
/// One round, about 6 s: one that missed it shows up when searching again.
pub async fn scan(near: &[Ipv4Addr]) -> Vec<(Ipv4Addr, String)> {
    let mut nets: Vec<Ipv4Addr> = Vec::new();
    for ip in near.iter().copied().chain(own_ip()) {
        if !nets.iter().any(|n| n.octets()[..3] == ip.octets()[..3]) {
            nets.push(ip);
        }
    }
    let mut found = std::collections::BTreeMap::new();
    search(&nets, 1, |ip, id| {
        found.insert(ip, id.to_string());
        false
    })
    .await;
    found.into_iter().collect()
}

/// The network to search for an address as typed: an IPv4 address (with or without a port) or
/// just its first three numbers ("192.168.0" or "192.168.0.").
pub fn network_of(t: &str) -> Option<Ipv4Addr> {
    let t = t.trim();
    let host = t.parse::<std::net::SocketAddrV4>().map(|a| *a.ip()).or_else(|_| t.parse::<Ipv4Addr>());
    host.ok().or_else(|| format!("{}.1", t.trim_end_matches('.')).parse().ok())
}

/// This PC's address on the network its default route uses (no packet is sent).
fn own_ip() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() && !a.ip().is_loopback() => Some(*a.ip()),
        _ => None,
    }
}

/// Query the mDNS group and every host of the /24s around `nets`, `rounds` times, paced.
/// Each answer goes to `done` (IP, id); stops when it returns true.
async fn search(nets: &[Ipv4Addr], rounds: usize, mut done: impl FnMut(Ipv4Addr, &str) -> bool) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else { return };
    let query = query(SERVICE);
    // One query per network each tick: host .1 of every /24, then .2, … (Windows timers don't
    // go much below 15 ms, so the networks share a tick rather than splitting it.)
    let mut steps = vec![vec![MDNS_GROUP]];
    for d in 1..=254 {
        steps.push(nets.iter().map(|n| {
            let [a, b, c, _] = n.octets();
            Ipv4Addr::new(a, b, c, d)
        }).collect());
    }
    let total = steps.len() * rounds;
    let mut sent = 0;
    let mut tick = tokio::time::interval(PACE);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
    let mut buf = [0u8; 1500];
    loop {
        tokio::select! {
            _ = tick.tick(), if sent < total => {
                for ip in &steps[sent % steps.len()] {
                    let _ = sock.send_to(&query, (*ip, 5353)).await;
                }
                sent += 1;
                if sent == total {
                    deadline = tokio::time::Instant::now() + LISTEN;
                }
            }
            // Windows reports an ICMP "port unreachable" from some other host as an error on
            // the next receive: just keep listening.
            got = sock.recv_from(&mut buf) => {
                if let Ok((n, SocketAddr::V4(from))) = got {
                    if let Some(id) = txt_id(&buf[..n]) {
                        if done(*from.ip(), &id) {
                            return;
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => return,
        }
    }
}

/// A one-question mDNS query (PTR) for `name`.
fn query(name: &str) -> Vec<u8> {
    let mut q = vec![0x5a, 0x7c, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for part in name.split('.') {
        q.push(part.len() as u8);
        q.extend(part.as_bytes());
    }
    q.extend([0, 0, 12, 0, 1]);
    q
}

/// The device id from a reply's TXT record (`id=` and 12 hex digits), lower case.
fn txt_id(reply: &[u8]) -> Option<String> {
    if reply.len() < 12 || reply[2] & 0x80 == 0 {
        return None; // not a response
    }
    reply
        .windows(16)
        .find(|w| w[0] == 15 && &w[1..4] == b"id=" && w[4..].iter().all(u8::is_ascii_hexdigit))
        .map(|w| String::from_utf8_lossy(&w[4..]).to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_id_from_a_reply() {
        // A Note 4's answer, as captured (firmware 3.7.10), shortened to the TXT record.
        let mut r = vec![0x5a, 0x7c, 0x84, 0, 0, 0, 0, 3, 0, 0, 0, 1];
        r.extend(b"\x09version=1\x1bmodel=zectrix-s3-epaper-4.2\x0fid=A1B2C3D4E5F6\xc0T");
        assert_eq!(txt_id(&r).as_deref(), Some("a1b2c3d4e5f6"));
        r[2] = 0; // a query, not an answer
        assert_eq!(txt_id(&r), None);
        assert_eq!(txt_id(b"\x5a\x7c\x84\0\0\0\0\0\0\0\0\0\x0fid=a1b2c3d4e5"), None);
    }

    #[test]
    fn typed_networks() {
        let net = Some(Ipv4Addr::new(192, 168, 0, 1));
        assert_eq!(network_of("192.168.0."), net);
        assert_eq!(network_of("192.168.0"), net);
        assert_eq!(network_of(" 192.168.0.1:32342 "), net);
        assert_eq!(network_of("192.168.0.126"), Some(Ipv4Addr::new(192, 168, 0, 126)));
        assert_eq!(network_of(""), None);
        assert_eq!(network_of("a1b2c3d4e5f6"), None);
        assert_eq!(network_of("192.168"), None);
    }

    #[test]
    fn query_names_the_service() {
        let q = query(SERVICE);
        assert_eq!(&q[12..21], b"\x08_zectrix");
        assert!(q.ends_with(b"\x05local\0\0\x0c\0\x01"));
    }

    /// Needs a Note 4 on the network: `CC_MONITOR_FIND=<id>,<any IP in its /24> cargo test -- --ignored finds`
    #[tokio::test]
    #[ignore]
    async fn finds_a_real_device() {
        let v = std::env::var("CC_MONITOR_FIND").expect("CC_MONITOR_FIND=<id>,<ip>");
        let (id, near) = v.split_once(',').unwrap();
        let t = std::time::Instant::now();
        let ip = locate(id, near.parse().ok()).await;
        println!("{id} -> {ip:?} in {} ms", t.elapsed().as_millis());
        assert!(ip.is_some());
        let t = std::time::Instant::now();
        let all = scan(&[near.parse().unwrap()]).await;
        println!("scan: {all:?} in {} ms", t.elapsed().as_millis());
    }
}
