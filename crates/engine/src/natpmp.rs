//! NAT-PMP port forwarding (RFC 6886), for routers without UPnP: a few
//! small UDP messages to the default gateway on port 5351.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::timeout;

pub const PORT: u16 = 5351;
const UDP: u8 = 1;
const TCP: u8 = 2;

/// Send `request` and wait for the answer to that operation, retrying with
/// a doubling delay as the RFC asks (shortened: the gateway is on the LAN).
async fn exchange(sock: &UdpSocket, request: &[u8], reply_len: usize) -> Result<Vec<u8>, String> {
    let mut wait = Duration::from_millis(250);
    for _ in 0..3 {
        sock.send(request).await.map_err(|e| e.to_string())?;
        let mut buf = [0u8; 32];
        if let Ok(Ok(n)) = timeout(wait, sock.recv(&mut buf)).await {
            if n >= 4 && buf[0] == 0 && buf[1] == request[1] + 128 {
                let result = u16::from_be_bytes([buf[2], buf[3]]);
                if result != 0 {
                    let why = match result {
                        1 => "unsupported version",
                        2 => "not allowed (port mapping is turned off on the router)",
                        3 => "the router has no connection",
                        4 => "out of resources",
                        5 => "unsupported operation",
                        _ => "unknown error",
                    };
                    return Err(format!("router refused: {why}"));
                }
                if n < reply_len {
                    return Err("short answer from the router".into());
                }
                return Ok(buf[..n].to_vec());
            }
        }
        wait *= 2;
    }
    Err("no answer".into())
}

async fn socket(gateway: SocketAddr) -> Result<UdpSocket, String> {
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await.map_err(|e| e.to_string())?;
    // Connected: answers from anyone but the gateway are dropped by the OS.
    sock.connect(gateway).await.map_err(|e| e.to_string())?;
    Ok(sock)
}

/// The router's public address.
pub async fn external_ip(gateway: SocketAddr) -> Result<IpAddr, String> {
    let sock = socket(gateway).await?;
    let reply = exchange(&sock, &[0, 0], 12).await?;
    Ok(IpAddr::V4(Ipv4Addr::new(reply[8], reply[9], reply[10], reply[11])))
}

async fn request(sock: &UdpSocket, op: u8, port: u16, external: u16, lifetime: u32) -> Result<(u16, u32), String> {
    let mut msg = vec![0, op, 0, 0];
    msg.extend_from_slice(&port.to_be_bytes());
    msg.extend_from_slice(&external.to_be_bytes());
    msg.extend_from_slice(&lifetime.to_be_bytes());
    let reply = exchange(sock, &msg, 16).await?;
    Ok((u16::from_be_bytes([reply[10], reply[11]]), u32::from_be_bytes([reply[12], reply[13], reply[14], reply[15]])))
}

/// Forward `port` to this machine under the same number outside. A router
/// that can only offer a different outside port is of no use, since the
/// port we announce to trackers and the DHT is this one, so that mapping
/// is given back and reported as a failure.
pub async fn add_mapping(gateway: SocketAddr, tcp: bool, port: u16, lifetime: u32) -> Result<(), String> {
    let sock = socket(gateway).await?;
    let op = if tcp { TCP } else { UDP };
    let (external, _) = request(&sock, op, port, port, lifetime).await?;
    if external != port {
        let _ = request(&sock, op, port, 0, 0).await;
        return Err(format!("the router offered port {external} instead of {port}"));
    }
    Ok(())
}

pub async fn delete_mapping(gateway: SocketAddr, tcp: bool, port: u16) -> Result<(), String> {
    let sock = socket(gateway).await?;
    request(&sock, if tcp { TCP } else { UDP }, port, 0, 0).await.map(drop)
}

/// Addresses the default gateway is likely to have, best first.
///
/// On Linux the routing table says exactly. Elsewhere there is no portable
/// way to ask without extra dependencies, so this falls back on what nearly
/// every home network uses: the first or the last address of our subnet.
/// A wrong guess costs one unanswered datagram on the local network.
pub fn gateways() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    if let Ok(table) = std::fs::read_to_string("/proc/net/route") {
        found.extend(default_routes(&table));
    }
    // Our address on the interface with the default route; nothing is sent.
    let local = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok().and_then(|s| {
        s.connect(("192.0.2.1", 9)).ok()?;
        match s.local_addr().ok()? {
            SocketAddr::V4(a) => Some(*a.ip()),
            _ => None,
        }
    });
    if let Some(local) = local.filter(|ip| ip.is_private()) {
        let [a, b, c, d] = local.octets();
        for last in [1, 254] {
            let guess = Ipv4Addr::new(a, b, c, last);
            if last != d && !found.contains(&guess) {
                found.push(guess);
            }
        }
    }
    found
}

/// Gateways of the default routes in Linux's `/proc/net/route`.
fn default_routes(table: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for line in table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // Iface Destination Gateway Flags ...; addresses are little-endian hex.
        let (Some(dest), Some(gw), Some(flags)) = (cols.get(1), cols.get(2), cols.get(3)) else { continue };
        let (Ok(dest), Ok(gw), Ok(flags)) = (u32::from_str_radix(dest, 16), u32::from_str_radix(gw, 16), u32::from_str_radix(flags, 16)) else {
            continue;
        };
        const RTF_GATEWAY: u32 = 2;
        if dest == 0 && gw != 0 && flags & RTF_GATEWAY != 0 {
            let ip = Ipv4Addr::from(gw.swap_bytes());
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in router: answers address and mapping requests, and records
    /// the mappings it holds as (tcp, internal port).
    async fn router(offer_other_port: bool) -> (SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<(bool, u16)>>>) {
        let sock = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = sock.local_addr().unwrap();
        let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let maps = held.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let mut dropped_first = false;
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf).await else { return };
                // Lose one datagram, to exercise the retry.
                if !dropped_first {
                    dropped_first = true;
                    continue;
                }
                let op = buf[1];
                let mut reply = vec![0, op + 128, 0, 0, 0, 0, 0, 7];
                match (op, n) {
                    (0, 2) => reply.extend_from_slice(&[203, 0, 113, 9]),
                    (1 | 2, 12) => {
                        let internal = u16::from_be_bytes([buf[4], buf[5]]);
                        let lifetime = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
                        let key = (op == 2, internal);
                        let mut maps = maps.lock().unwrap();
                        maps.retain(|m| *m != key);
                        let external = if lifetime == 0 {
                            0
                        } else {
                            maps.push(key);
                            if offer_other_port { internal + 1 } else { internal }
                        };
                        reply.extend_from_slice(&internal.to_be_bytes());
                        reply.extend_from_slice(&external.to_be_bytes());
                        reply.extend_from_slice(&lifetime.to_be_bytes());
                    }
                    _ => reply[3] = 5,
                }
                let _ = sock.send_to(&reply, from).await;
            }
        });
        (addr, held)
    }

    #[tokio::test]
    async fn maps_and_unmaps() {
        let (gw, held) = router(false).await;
        assert_eq!(external_ip(gw).await.unwrap(), "203.0.113.9".parse::<IpAddr>().unwrap());
        add_mapping(gw, true, 13003, 3600).await.unwrap();
        add_mapping(gw, false, 13003, 3600).await.unwrap();
        add_mapping(gw, true, 13003, 3600).await.unwrap(); // a renewal
        assert_eq!(*held.lock().unwrap(), [(false, 13003), (true, 13003)]);
        delete_mapping(gw, true, 13003).await.unwrap();
        assert_eq!(*held.lock().unwrap(), [(false, 13003)]);

        // Another outside port is no use: refused and handed back.
        let (gw, held) = router(true).await;
        let e = add_mapping(gw, true, 13003, 3600).await.unwrap_err();
        assert!(e.contains("13004"), "{e}");
        assert!(held.lock().unwrap().is_empty());

        // Nothing listening: gives up after the retries.
        let silent = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let e = external_ip(silent.local_addr().unwrap()).await.unwrap_err();
        assert!(e.contains("no answer") || e.contains("refused") || e.contains("reset"), "{e}");
    }

    #[test]
    fn reads_the_linux_routing_table() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                     eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
                     wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n";
        assert_eq!(default_routes(table), [Ipv4Addr::new(192, 168, 1, 1)]);
        assert!(default_routes("").is_empty());
    }
}
