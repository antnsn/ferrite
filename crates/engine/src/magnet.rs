//! Magnet links (BEP 9): parsing, and fetching the info dictionary from
//! peers via the `ut_metadata` extension before a torrent can start.

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrite_bencode::Value;
use sha1::{Digest, Sha1};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use crate::dht::Dht;
use crate::metainfo::InfoHash;
use crate::torrent::{Control, Ctx};
use crate::tracker::{self, AnnounceParams, Event};
use crate::wire::{Handshake, Message};
use crate::{BLOCK_SIZE, Error};

/// Refuse absurd metadata sizes a malicious peer might advertise.
const MAX_METADATA: usize = 32 * 1024 * 1024;
const MAX_FETCHERS: usize = 30;

#[derive(Debug, Clone)]
pub struct Magnet {
    pub info_hash: InfoHash,
    pub name: Option<String>,
    pub trackers: Vec<String>,
    pub peers: Vec<SocketAddr>,
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        match b[i] {
            b'%' if i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() => {
                out.push(hex(b[i + 1]).unwrap() << 4 | hex(b[i + 2]).unwrap());
                i += 2;
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_hash(s: &str) -> Option<InfoHash> {
    let b = s.as_bytes();
    let mut out = [0u8; 20];
    if b.len() == 40 {
        for (i, pair) in b.chunks_exact(2).enumerate() {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            out[i] = (hi << 4 | lo) as u8;
        }
        Some(out)
    } else if b.len() == 32 {
        // Base32 (RFC 4648): 32 characters carry exactly 160 bits.
        let mut acc = 0u64;
        let mut bits = 0;
        let mut n = 0;
        for &c in b {
            let v = match c.to_ascii_uppercase() {
                c @ b'A'..=b'Z' => c - b'A',
                c @ b'2'..=b'7' => c - b'2' + 26,
                _ => return None,
            };
            acc = acc << 5 | v as u64;
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out[n] = (acc >> bits) as u8;
                n += 1;
            }
        }
        Some(out)
    } else {
        None
    }
}

impl Magnet {
    /// Parse a `magnet:?xt=urn:btih:...` URI. A bare 40-character hex or
    /// 32-character base32 info-hash is accepted too.
    pub fn parse(uri: &str) -> Result<Magnet, Error> {
        let uri = uri.trim();
        let bad = || Error::InvalidTorrent("not a valid magnet link".into());
        if let Some(info_hash) = parse_hash(uri) {
            return Ok(Magnet { info_hash, name: None, trackers: Vec::new(), peers: Vec::new() });
        }
        let query = uri
            .get(..8)
            .filter(|p| p.eq_ignore_ascii_case("magnet:?"))
            .map(|_| &uri[8..])
            .ok_or_else(bad)?;
        let (mut info_hash, mut name, mut trackers, mut peers) = (None, None, Vec::new(), Vec::new());
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else { continue };
            let value = percent_decode(value);
            match key.to_ascii_lowercase().as_str() {
                "xt" => {
                    let lower = value.to_ascii_lowercase();
                    if let Some(i) = lower.strip_prefix("urn:btih:").map(|_| 9) {
                        info_hash = info_hash.or(parse_hash(&value[i..]));
                    }
                }
                "dn" if !value.is_empty() => name = Some(value),
                "x.pe" => peers.extend(value.parse::<SocketAddr>().ok()),
                k if k == "tr" || k.starts_with("tr.") => {
                    let ok = ["http://", "https://", "udp://"].iter().any(|s| value.starts_with(s));
                    if ok && !trackers.contains(&value) {
                        trackers.push(value);
                    }
                }
                _ => {}
            }
        }
        Ok(Magnet { info_hash: info_hash.ok_or_else(bad)?, name, trackers, peers })
    }
}

/// Connect to one peer and download the whole info dictionary from it.
/// Returns it only if it hashes to `info_hash`.
async fn fetch_metadata(addr: SocketAddr, info_hash: InfoHash, peer_id: [u8; 20]) -> Option<Vec<u8>> {
    const UT_METADATA: u8 = 1;
    let exchange = async {
        let mut s = timeout(Duration::from_secs(8), TcpStream::connect(addr)).await.ok()?.ok()?;
        s.write_all(&Handshake::encode(&info_hash, &peer_id)).await.ok()?;
        let hs = Handshake::read(&mut s).await.ok()?;
        if hs.info_hash != info_hash || !hs.supports_extensions() {
            return None;
        }
        let mut out = Vec::new();
        Message::Extended { id: 0, payload: b"d1:md11:ut_metadatai1eee".to_vec() }.encode(&mut out);
        s.write_all(&out).await.ok()?;

        let mut buf: Vec<u8> = Vec::new();
        let mut got: Vec<bool> = Vec::new();
        loop {
            match Message::read(&mut s).await.ok()? {
                Message::Extended { id: 0, payload } if buf.is_empty() => {
                    let (d, _) = ferrite_bencode::decode_prefix(&payload).ok()?;
                    let their_id = d.get(b"m")?.get(b"ut_metadata")?.as_int().filter(|&i| i > 0 && i < 256)?;
                    let size = d.get(b"metadata_size")?.as_int().filter(|&n| n > 0)? as usize;
                    if size > MAX_METADATA {
                        return None;
                    }
                    buf = vec![0; size];
                    got = vec![false; size.div_ceil(BLOCK_SIZE as usize)];
                    out.clear();
                    for piece in 0..got.len() {
                        let payload = format!("d8:msg_typei0e5:piecei{piece}ee").into_bytes();
                        Message::Extended { id: their_id as u8, payload }.encode(&mut out);
                    }
                    s.write_all(&out).await.ok()?;
                }
                Message::Extended { id: UT_METADATA, payload } => {
                    let (d, used) = ferrite_bencode::decode_prefix(&payload).ok()?;
                    if d.get(b"msg_type")?.as_int()? != 1 {
                        return None; // rejected
                    }
                    let piece = usize::try_from(d.get(b"piece")?.as_int()?).ok()?;
                    let data = &payload[used..];
                    let start = piece.checked_mul(BLOCK_SIZE as usize)?;
                    let want = buf.len().checked_sub(start)?.min(BLOCK_SIZE as usize);
                    if piece >= got.len() || data.len() != want {
                        return None;
                    }
                    buf[start..start + want].copy_from_slice(data);
                    got[piece] = true;
                    if got.iter().all(|&g| g) {
                        let ok = <[u8; 20]>::from(Sha1::digest(&buf)) == info_hash;
                        return ok.then_some(buf);
                    }
                }
                _ => {}
            }
        }
    };
    timeout(Duration::from_secs(90), exchange).await.ok()?
}

pub(crate) struct MagnetState {
    pub candidates: VecDeque<SocketAddr>,
    pub known: HashSet<SocketAddr>,
    /// Peers we are currently asking for metadata.
    pub active: usize,
    pub error: Option<String>,
}

/// A torrent that so far is only an info-hash.
pub(crate) struct MagnetJob {
    pub magnet: Magnet,
    pub save_dir: PathBuf,
    pub control: watch::Sender<Control>,
    pub state: Mutex<MagnetState>,
}

impl MagnetJob {
    pub fn new(magnet: Magnet, save_dir: PathBuf, paused: bool) -> Self {
        let state = MagnetState { candidates: VecDeque::new(), known: HashSet::new(), active: 0, error: None };
        let job = MagnetJob {
            magnet,
            save_dir,
            control: watch::Sender::new(if paused { Control::Pause } else { Control::Run }),
            state: Mutex::new(state),
        };
        job.add_candidates(job.magnet.peers.clone());
        job
    }

    pub fn add_candidates(&self, addrs: impl IntoIterator<Item = SocketAddr>) {
        let mut st = self.state.lock().unwrap();
        for a in addrs {
            if a.port() != 0 && st.known.insert(a) {
                st.candidates.push_back(a);
            }
        }
    }
}

async fn tracker_discovery(job: Arc<MagnetJob>, ctx: Arc<Ctx>, url: String) {
    let mut event = Event::Started;
    loop {
        let params = AnnounceParams {
            info_hash: job.magnet.info_hash,
            peer_id: ctx.peer_id,
            port: ctx.port,
            uploaded: 0,
            downloaded: 0,
            left: 1 << 30, // size unknown; anything non-zero marks us a leecher
            event,
        };
        let res = timeout(Duration::from_secs(45), tracker::announce(&ctx.http, &url, &params)).await;
        let wait = match res {
            Ok(Ok(resp)) => {
                event = Event::None;
                job.add_candidates(resp.peers);
                resp.interval.clamp(60, 1800) as u64
            }
            _ => 120,
        };
        sleep(Duration::from_secs(wait)).await;
    }
}

async fn dht_discovery(job: Arc<MagnetJob>, dht: Dht) {
    let mut wait = Duration::from_secs(2);
    loop {
        let mut rx = dht.get_peers(job.magnet.info_hash, None);
        while let Some(peers) = rx.recv().await {
            job.add_candidates(peers);
        }
        sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(60));
    }
}

/// Find peers and fetch the metadata. Returns the verified info dictionary
/// and every peer address learned on the way, or `None` if stopped.
pub(crate) async fn run(job: Arc<MagnetJob>, ctx: Arc<Ctx>) -> Option<(Vec<u8>, Vec<SocketAddr>)> {
    let mut ctl = job.control.subscribe();
    let (done_tx, mut done_rx) = mpsc::channel::<Vec<u8>>(1);

    let mut discovery = Vec::new();
    for url in &job.magnet.trackers {
        discovery.push(tokio::spawn(tracker_discovery(job.clone(), ctx.clone(), url.clone())));
    }
    if let Some(dht) = &ctx.dht {
        discovery.push(tokio::spawn(dht_discovery(job.clone(), dht.clone())));
    }

    let mut tick = interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let info = loop {
        tokio::select! {
            Some(info) = done_rx.recv() => break Some(info),
            _ = tick.tick() => {
                if *ctl.borrow() != Control::Run {
                    continue;
                }
                let mut st = job.state.lock().unwrap();
                while st.active < MAX_FETCHERS {
                    let Some(addr) = st.candidates.pop_front() else { break };
                    if ctx.live.refuse(addr.ip()) {
                        continue;
                    }
                    st.active += 1;
                    let (job, ctx, done) = (job.clone(), ctx.clone(), done_tx.clone());
                    tokio::spawn(async move {
                        let got = fetch_metadata(addr, job.magnet.info_hash, ctx.peer_id).await;
                        {
                            let mut st = job.state.lock().unwrap();
                            st.active -= 1;
                            if got.is_none() {
                                // Let rediscovery offer this peer again later.
                                st.known.remove(&addr);
                            }
                        }
                        if let Some(info) = got {
                            let _ = done.try_send(info);
                        }
                    });
                }
            }
            r = ctl.changed() => {
                if r.is_err() || *ctl.borrow() == Control::Stop {
                    break None;
                }
            }
        }
    };
    for task in discovery {
        task.abort();
    }
    let peers = job.state.lock().unwrap().known.iter().copied().collect();
    info.map(|info| (info, peers))
}

/// Encode a `ut_metadata` data or reject message body (without the piece payload).
pub(crate) fn metadata_header(msg_type: i64, piece: i64, total_size: Option<usize>) -> Vec<u8> {
    let mut d = std::collections::BTreeMap::new();
    d.insert(b"msg_type".to_vec(), Value::Int(msg_type));
    d.insert(b"piece".to_vec(), Value::Int(piece));
    if let Some(n) = total_size {
        d.insert(b"total_size".to_vec(), Value::Int(n as i64));
    }
    ferrite_bencode::encode(&Value::Dict(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_magnets() {
        let m = Magnet::parse(
            "magnet:?xt=urn:btih:D38BFF48AE4427CC596C56CEB713947E1E502220&dn=ubuntu+26.10%20iso&tr=udp%3A%2F%2Ft.example%3A1337%2Fannounce&tr=ftp://x&x.pe=1.2.3.4:5",
        )
        .unwrap();
        assert_eq!(crate::hex(&m.info_hash), "d38bff48ae4427cc596c56ceb713947e1e502220");
        assert_eq!(m.name.as_deref(), Some("ubuntu 26.10 iso"));
        assert_eq!(m.trackers, vec!["udp://t.example:1337/announce"]);
        assert_eq!(m.peers.len(), 1);

        // Base32: all-zero and all-one hashes have obvious encodings.
        let b32 = Magnet::parse(&format!("magnet:?xt=urn:btih:{}", "7".repeat(32))).unwrap();
        assert_eq!(b32.info_hash, [0xFF; 20]);
        assert_eq!(Magnet::parse(&"a".repeat(32)).unwrap().info_hash, [0; 20]);
        assert!(Magnet::parse("d38bff48ae4427cc596c56ceb713947e1e502220").is_ok());
        assert!(Magnet::parse("magnet:?dn=nohash").is_err());
        assert!(Magnet::parse("https://example.com").is_err());
    }
}
