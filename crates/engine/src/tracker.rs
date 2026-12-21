//! Tracker announces over HTTP(S) (BEP 3, BEP 23) and UDP (BEP 15).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use ferrite_bencode::Value;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::Error;
use crate::metainfo::InfoHash;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    None,
    Started,
    Stopped,
    Completed,
}

#[derive(Debug, Clone)]
pub struct AnnounceParams {
    pub info_hash: InfoHash,
    pub peer_id: [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub event: Event,
}

#[derive(Debug, Default)]
pub struct AnnounceResponse {
    pub interval: u32,
    pub peers: Vec<SocketAddr>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
}

/// How one tracker of a torrent is doing, for the user to read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackerStatus {
    pub url: String,
    /// "waiting" before the first answer, then "working" or "error".
    pub state: &'static str,
    /// When an announce was last sent, and when the next one is due.
    pub last_announce: Option<std::time::SystemTime>,
    pub next_announce: Option<std::time::SystemTime>,
    /// What went wrong the last time, in the tracker's own words if it gave any.
    pub error: Option<String>,
    /// Peers in the last answer, and the swarm as the tracker counts it.
    pub peers: usize,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
}

fn err(msg: impl Into<String>) -> Error {
    Error::Tracker(msg.into())
}

pub async fn announce(
    http: &reqwest::Client,
    url: &str,
    p: &AnnounceParams,
) -> Result<AnnounceResponse, Error> {
    if url.starts_with("http://") || url.starts_with("https://") {
        http_announce(http, url, p).await
    } else if url.starts_with("udp://") {
        udp_announce(url, p).await
    } else {
        Err(err("unsupported tracker scheme"))
    }
}

pub(crate) fn percent_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

pub(crate) fn parse_compact_v4(b: &[u8], out: &mut Vec<SocketAddr>) {
    for c in b.chunks_exact(6) {
        let ip = Ipv4Addr::new(c[0], c[1], c[2], c[3]);
        out.push(SocketAddr::new(IpAddr::V4(ip), u16::from_be_bytes([c[4], c[5]])));
    }
}

pub(crate) fn parse_compact_v6(b: &[u8], out: &mut Vec<SocketAddr>) {
    for c in b.chunks_exact(18) {
        let ip: [u8; 16] = c[..16].try_into().unwrap();
        out.push(SocketAddr::new(
            IpAddr::V6(Ipv6Addr::from(ip)),
            u16::from_be_bytes([c[16], c[17]]),
        ));
    }
}

async fn http_announce(
    http: &reqwest::Client,
    url: &str,
    p: &AnnounceParams,
) -> Result<AnnounceResponse, Error> {
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut full = format!(
        "{url}{sep}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant=200",
        percent_encode(&p.info_hash),
        percent_encode(&p.peer_id),
        p.port,
        p.uploaded,
        p.downloaded,
        p.left
    );
    match p.event {
        Event::None => {}
        Event::Started => full.push_str("&event=started"),
        Event::Stopped => full.push_str("&event=stopped"),
        Event::Completed => full.push_str("&event=completed"),
    }
    let resp = http.get(&full).send().await.map_err(|e| err(request_error(&e)))?;
    let status = resp.status();
    let body = resp.bytes().await.map_err(|e| err(request_error(&e)))?;
    // A tracker that refuses says why in a bencoded body, whatever the status.
    match parse_http_response(&body) {
        Err(_) if !status.is_success() => Err(err(format!("the tracker answered HTTP {status}"))),
        other => other,
    }
}

/// reqwest's message without the URL, which holds the user's passkey.
fn request_error(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    if e.is_timeout() {
        return "the tracker did not answer in time".into();
    }
    let mut cause = e.source();
    let mut last = None;
    while let Some(c) = cause {
        last = Some(c.to_string());
        cause = c.source();
    }
    match last {
        Some(why) if e.is_connect() => format!("could not connect: {why}"),
        Some(why) => why,
        None if e.is_connect() => "could not connect".into(),
        None => "the request failed".into(),
    }
}

fn parse_http_response(body: &[u8]) -> Result<AnnounceResponse, Error> {
    let (v, _) = ferrite_bencode::decode_prefix(body).map_err(|_| err("tracker sent invalid data"))?;
    if let Some(reason) = v.get(b"failure reason").and_then(Value::as_bytes) {
        return Err(err(String::from_utf8_lossy(reason)));
    }
    let mut out = AnnounceResponse {
        interval: v.get(b"interval").and_then(Value::as_int).unwrap_or(1800).clamp(0, 86400) as u32,
        seeders: v.get(b"complete").and_then(Value::as_int).map(|n| n.max(0) as u32),
        leechers: v.get(b"incomplete").and_then(Value::as_int).map(|n| n.max(0) as u32),
        peers: Vec::new(),
    };
    match v.get(b"peers") {
        Some(Value::Bytes(b)) => parse_compact_v4(b, &mut out.peers),
        Some(Value::List(list)) => {
            for peer in list {
                let ip = peer.get(b"ip").and_then(Value::as_str).and_then(|s| s.parse::<IpAddr>().ok());
                let port = peer.get(b"port").and_then(Value::as_int);
                if let (Some(ip), Some(port)) = (ip, port) {
                    if let Ok(port) = u16::try_from(port) {
                        out.peers.push(SocketAddr::new(ip, port));
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(b) = v.get(b"peers6").and_then(Value::as_bytes) {
        parse_compact_v6(b, &mut out.peers);
    }
    Ok(out)
}

/// Send `req` and wait for a reply carrying our transaction id, retrying once.
async fn udp_exchange(sock: &UdpSocket, req: &[u8], tx: u32) -> Result<Vec<u8>, Error> {
    let mut buf = vec![0u8; 4096];
    for attempt in 0..2u32 {
        sock.send(req).await?;
        let deadline = Duration::from_secs(8 * (attempt as u64 + 1));
        let recv = async {
            loop {
                let n = sock.recv(&mut buf).await?;
                if n >= 8 && buf[4..8] == tx.to_be_bytes() {
                    return Ok::<usize, std::io::Error>(n);
                }
            }
        };
        if let Ok(res) = timeout(deadline, recv).await {
            let n = res?;
            buf.truncate(n);
            return Ok(buf);
        }
    }
    Err(err("tracker timed out"))
}

async fn udp_announce(url: &str, p: &AnnounceParams) -> Result<AnnounceResponse, Error> {
    let parsed = reqwest::Url::parse(url).map_err(|e| err(e.to_string()))?;
    let host = parsed.host_str().ok_or_else(|| err("tracker URL has no host"))?;
    let port = parsed.port().ok_or_else(|| err("tracker URL has no port"))?;
    let addr = tokio::net::lookup_host((host, port))
        .await?
        .next()
        .ok_or_else(|| err("tracker host did not resolve"))?;
    let bind: SocketAddr =
        if addr.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
    let sock = UdpSocket::bind(bind).await?;
    sock.connect(addr).await?;

    let tx = fastrand::u32(..);
    let mut req = Vec::with_capacity(16);
    req.extend_from_slice(&0x0417_2710_1980u64.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes());
    req.extend_from_slice(&tx.to_be_bytes());
    let resp = udp_exchange(&sock, &req, tx).await?;
    if resp.len() < 16 || resp[..4] != 0u32.to_be_bytes() {
        return Err(err("bad connect response"));
    }
    let conn_id = &resp[8..16];

    let tx = fastrand::u32(..);
    let event: u32 = match p.event {
        Event::None => 0,
        Event::Completed => 1,
        Event::Started => 2,
        Event::Stopped => 3,
    };
    let mut req = Vec::with_capacity(98);
    req.extend_from_slice(conn_id);
    req.extend_from_slice(&1u32.to_be_bytes());
    req.extend_from_slice(&tx.to_be_bytes());
    req.extend_from_slice(&p.info_hash);
    req.extend_from_slice(&p.peer_id);
    req.extend_from_slice(&p.downloaded.to_be_bytes());
    req.extend_from_slice(&p.left.to_be_bytes());
    req.extend_from_slice(&p.uploaded.to_be_bytes());
    req.extend_from_slice(&event.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes()); // IP: let the tracker use the source address
    req.extend_from_slice(&fastrand::u32(..).to_be_bytes()); // key
    req.extend_from_slice(&(-1i32).to_be_bytes()); // numwant: default
    req.extend_from_slice(&p.port.to_be_bytes());
    let resp = udp_exchange(&sock, &req, tx).await?;

    let action = u32::from_be_bytes(resp[..4].try_into().unwrap());
    if action == 3 {
        return Err(err(String::from_utf8_lossy(&resp[8..])));
    }
    if action != 1 || resp.len() < 20 {
        return Err(err("bad announce response"));
    }
    let word = |i: usize| u32::from_be_bytes(resp[i..i + 4].try_into().unwrap());
    let mut out = AnnounceResponse {
        interval: word(8),
        leechers: Some(word(12)),
        seeders: Some(word(16)),
        peers: Vec::new(),
    };
    if addr.is_ipv4() {
        parse_compact_v4(&resp[20..], &mut out.peers);
    } else {
        parse_compact_v6(&resp[20..], &mut out.peers);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compact_and_failure() {
        let r = parse_http_response(b"d8:intervali900e5:peers6:\x7f\x00\x00\x01\x1a\xe1e").unwrap();
        assert_eq!(r.interval, 900);
        assert_eq!(r.peers, vec!["127.0.0.1:6881".parse().unwrap()]);
        assert!(parse_http_response(b"d14:failure reason3:bade").is_err());
    }

    #[test]
    fn encodes_binary() {
        assert_eq!(percent_encode(&[0x00, b'a', 0xFF, b'~']), "%00a%FF~");
    }
}

/// One-off announce for diagnostics: what does this tracker answer?
pub async fn probe(url: &str, info_hash: InfoHash, left: u64) -> Result<AnnounceResponse, Error> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| err(format!("{e:?}")))?;
    let p = AnnounceParams {
        info_hash,
        peer_id: *b"-FE0001-probe0000000",
        port: 6881,
        uploaded: 0,
        downloaded: 0,
        left,
        event: Event::Started,
    };
    announce(&http, url, &p).await
}
