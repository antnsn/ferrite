//! Per-torrent state: piece picker, peer bookkeeping, tracker and
//! connection management loops.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrite_bencode::Value;
use sha1::{Digest, Sha1};
use tokio::sync::{broadcast, watch};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use crate::bitfield::Bitfield;
use crate::metainfo::Metainfo;
use crate::settings::Limiter;
use crate::storage::Storage;
use crate::tracker::{self, AnnounceParams, Event};
use crate::{BLOCK_SIZE, hex, peer};

/// A block requested from one peer may be re-requested from another after this long.
const STEAL_AFTER: Duration = Duration::from_secs(20);
/// Same, once every remaining block is already requested (endgame).
const ENDGAME_STEAL_AFTER: Duration = Duration::from_secs(3);
const MAX_CONNECTS_PER_TICK: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Control {
    Run,
    /// Stopped by the user (or a seeding limit); survives restarts.
    Pause,
    /// Waiting for a free slot in the session's queue. Tasks treat it like
    /// `Pause`; only the session's queue manager sets and clears it.
    Queued,
    Stop,
}

/// Session-wide values every torrent task needs.
pub(crate) struct Ctx {
    pub peer_id: [u8; 20],
    pub port: u16,
    pub http: reqwest::Client,
    pub live: crate::settings::Live,
    pub state_dir: Option<PathBuf>,
    pub dht: Option<crate::dht::Dht>,
    pub utp: Option<crate::utp::Utp>,
    pub port_forward: Mutex<crate::upnp::PortForward>,
}

impl Ctx {
    /// Announce to a tracker, by way of the proxy if one is set.
    pub async fn announce(&self, url: &str, params: &tracker::AnnounceParams) -> Result<tracker::AnnounceResponse, crate::Error> {
        if self.live.proxy_only() && url.starts_with("udp://") {
            return Err(crate::Error::Tracker("UDP trackers are off while everything must go through the proxy".into()));
        }
        let http = self.live.tracker_http(&self.http).map_err(crate::Error::Tracker)?;
        tracker::announce(&http, url, params).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PieceStatus {
    Missing,
    Partial,
    Verifying,
    Have,
}

#[derive(Clone, Copy)]
enum Block {
    Missing,
    Requested { conn: u64, at: Instant },
    Done,
}

struct Partial {
    data: Vec<u8>,
    blocks: Vec<Block>,
    done: usize,
}

pub(crate) enum BlockResult {
    Ignored,
    Accepted,
    /// The piece's last block arrived; the buffer needs hashing.
    Complete(Vec<u8>),
}

pub(crate) struct PeerEntry {
    pub addr: SocketAddr,
    /// Address the peer accepts connections on, if known; shared via PEX.
    pub listen: Option<SocketAddr>,
    pub seed: bool,
    /// The program at the other end, as far as it has said.
    pub client: String,
    /// We dialed it, rather than it us.
    pub outgoing: bool,
    pub encrypted: bool,
    /// Kept by the connection's own task, read for the peer list.
    pub stats: Arc<PeerStats>,
}

/// Running figures of one connection.
#[derive(Default)]
pub(crate) struct PeerStats {
    pub downloaded: AtomicU64,
    pub uploaded: AtomicU64,
    /// Bytes a second, smoothed.
    pub down_rate: AtomicU64,
    pub up_rate: AtomicU64,
    /// Pieces the peer has.
    pub pieces: std::sync::atomic::AtomicU32,
}

/// A connected peer, for the user to read.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerInfo {
    pub addr: SocketAddr,
    pub client: String,
    /// 0.0 to 1.0 of the torrent.
    pub progress: f64,
    pub down_rate: u64,
    pub up_rate: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    pub outgoing: bool,
    pub encrypted: bool,
}

/// Name a client from its peer id: `-qB5030-…` is qBittorrent 5.0.3.
pub(crate) fn client_name(peer_id: &[u8; 20]) -> String {
    let known = |code: &[u8]| {
        Some(match code {
            b"FE" => "Ferrite",
            b"qB" => "qBittorrent",
            b"TR" => "Transmission",
            b"DE" => "Deluge",
            b"lt" | b"LT" => "libtorrent",
            b"UT" => "µTorrent",
            b"BT" => "BitTorrent",
            b"AZ" => "Vuze",
            b"BI" => "BiglyBT",
            b"TX" => "Tixati",
            b"FD" => "Free Download Manager",
            b"KT" => "KTorrent",
            b"WW" => "WebTorrent",
            b"XL" => "Xunlei",
            _ => return None,
        })
    };
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some((b - b'0') as u32),
        b'A'..=b'Z' => Some((b - b'A') as u32 + 10),
        b'a'..=b'z' => Some((b - b'a') as u32 + 10),
        _ => None,
    };
    if peer_id[0] == b'-' && peer_id[7] == b'-' {
        let code = &peer_id[1..3];
        let name = known(code).map(str::to_string).unwrap_or_else(|| String::from_utf8_lossy(code).into_owned());
        if let (Some(a), Some(b), Some(c)) = (digit(peer_id[3]), digit(peer_id[4]), digit(peer_id[5])) {
            return format!("{name} {a}.{b}.{c}");
        }
        return name;
    }
    let text: String = peer_id.iter().take_while(|b| b.is_ascii_graphic()).map(|b| *b as char).collect();
    if text.len() >= 2 { text } else { "Unknown".into() }
}

pub(crate) struct State {
    pub have: Bitfield,
    pub have_bytes: u64,
    /// Per file: excluded from the download.
    pub skip: Vec<bool>,
    /// Per piece: part of at least one file that is not skipped.
    wanted: Vec<bool>,
    /// Size of the wanted pieces, and how much of that is verified.
    pub wanted_bytes: u64,
    pub wanted_have: u64,
    /// Wanted pieces still missing.
    wanted_left: u32,
    status: Vec<PieceStatus>,
    /// How many connected peers have each piece.
    pub availability: Vec<u16>,
    partial: HashMap<u32, Partial>,
    pub peers: HashMap<u64, PeerEntry>,
    pub candidates: VecDeque<SocketAddr>,
    /// Addresses that are queued, connecting or connected.
    pub known: HashSet<SocketAddr>,
    pub connecting: usize,
    pub checking: bool,
    pub checked: u32,
    pub error: Option<String>,
    /// Resume data on disk is stale.
    pub dirty: bool,
    next_conn: u64,
}

impl State {
    pub fn new(meta: &Metainfo, have: Option<Bitfield>, checking: bool) -> Self {
        let n = meta.piece_count();
        let have = have.unwrap_or_else(|| Bitfield::new(n));
        let mut status = vec![PieceStatus::Missing; n as usize];
        let mut have_bytes = 0;
        for i in 0..n {
            if have.get(i) {
                status[i as usize] = PieceStatus::Have;
                have_bytes += meta.piece_size(i) as u64;
            }
        }
        let mut state = State {
            have,
            have_bytes,
            skip: vec![false; meta.files.len()],
            wanted: vec![true; n as usize],
            wanted_bytes: meta.total_length,
            wanted_have: have_bytes,
            wanted_left: 0,
            status,
            availability: vec![0; n as usize],
            partial: HashMap::new(),
            peers: HashMap::new(),
            candidates: VecDeque::new(),
            known: HashSet::new(),
            connecting: 0,
            checking,
            checked: 0,
            error: None,
            dirty: true,
            next_conn: 0,
        };
        state.wanted_left = n - state.have.count();
        state
    }

    /// Every wanted piece is verified: nothing left to download.
    pub fn is_done(&self) -> bool {
        self.wanted_left == 0
    }

    /// Choose which files to download. A piece shared with a wanted file is
    /// still fetched, so a skipped file next to it may be partly written.
    pub fn set_skip(&mut self, meta: &Metainfo, skip: &[bool]) {
        let n = meta.piece_count();
        self.skip = (0..meta.files.len()).map(|i| skip.get(i).copied().unwrap_or(false)).collect();
        self.wanted = vec![false; n as usize];
        let piece = meta.piece_length as u64;
        for (f, _) in meta.files.iter().zip(&self.skip).filter(|(f, skip)| !**skip && f.length > 0) {
            for i in f.offset / piece..=(f.offset + f.length - 1) / piece {
                self.wanted[i as usize] = true;
            }
        }
        (self.wanted_bytes, self.wanted_have, self.wanted_left) = (0, 0, 0);
        for i in (0..n).filter(|&i| self.wanted[i as usize]) {
            let size = meta.piece_size(i) as u64;
            self.wanted_bytes += size;
            if self.have.get(i) {
                self.wanted_have += size;
            } else {
                self.wanted_left += 1;
            }
        }
        self.dirty = true;
    }

    /// Whether a peer with these pieces has something we still want.
    pub fn interesting(&self, peer: &Bitfield) -> bool {
        !self.is_done() && (0..self.wanted.len() as u32).any(|i| self.wanted[i as usize] && !self.have.get(i) && peer.get(i))
    }

    pub fn wants(&self, index: u32) -> bool {
        self.wanted[index as usize] && !self.have.get(index)
    }

    pub fn register_peer(&mut self, addr: SocketAddr, outgoing: bool, encrypted: bool, client: String) -> (u64, Arc<PeerStats>) {
        let id = self.next_conn;
        self.next_conn += 1;
        let stats = Arc::new(PeerStats::default());
        // Only an address we dialed is known to accept connections.
        let listen = outgoing.then_some(addr);
        self.peers.insert(id, PeerEntry { addr, listen, seed: false, client, outgoing, encrypted, stats: stats.clone() });
        (id, stats)
    }

    /// The connected peers, fastest first.
    pub fn peer_list(&self, pieces: u32) -> Vec<PeerInfo> {
        let mut list: Vec<PeerInfo> = self
            .peers
            .values()
            .map(|p| PeerInfo {
                addr: p.addr,
                client: p.client.clone(),
                progress: if pieces == 0 { 0.0 } else { p.stats.pieces.load(Ordering::Relaxed) as f64 / pieces as f64 },
                down_rate: p.stats.down_rate.load(Ordering::Relaxed),
                up_rate: p.stats.up_rate.load(Ordering::Relaxed),
                downloaded: p.stats.downloaded.load(Ordering::Relaxed),
                uploaded: p.stats.uploaded.load(Ordering::Relaxed),
                outgoing: p.outgoing,
                encrypted: p.encrypted,
            })
            .collect();
        list.sort_by(|a, b| (b.down_rate + b.up_rate).cmp(&(a.down_rate + a.up_rate)).then(a.addr.cmp(&b.addr)));
        list
    }

    pub fn add_candidates(&mut self, addrs: impl IntoIterator<Item = SocketAddr>) {
        for a in addrs {
            if a.port() != 0 && self.known.insert(a) {
                self.candidates.push_back(a);
            }
        }
    }

    pub fn mark_have(&mut self, index: u32, meta: &Metainfo) {
        self.status[index as usize] = PieceStatus::Have;
        if self.have.set(index) {
            let size = meta.piece_size(index) as u64;
            self.have_bytes += size;
            if self.wanted[index as usize] {
                self.wanted_have += size;
                self.wanted_left -= 1;
            }
        }
        self.dirty = true;
    }

    /// A piece failed its hash check (or could not be written): download it again.
    pub fn mark_failed(&mut self, index: u32) {
        if self.status[index as usize] == PieceStatus::Verifying {
            self.status[index as usize] = PieceStatus::Missing;
        }
    }

    /// Rarest piece the peer has that nobody is working on; ties broken randomly.
    fn pick_new_piece(&self, peer: &Bitfield) -> Option<u32> {
        let mut best: Option<(u16, u32)> = None;
        let mut ties = 0u32;
        for (i, s) in self.status.iter().enumerate() {
            let i = i as u32;
            if *s != PieceStatus::Missing || !peer.get(i) || !self.wanted[i as usize] {
                continue;
            }
            let avail = self.availability[i as usize];
            match best {
                Some((b, _)) if avail > b => {}
                Some((b, _)) if avail == b => {
                    ties += 1;
                    if fastrand::u32(..ties) == 0 {
                        best = Some((avail, i));
                    }
                }
                _ => {
                    best = Some((avail, i));
                    ties = 1;
                }
            }
        }
        best.map(|(_, i)| i)
    }

    /// Choose up to `want` blocks for connection `conn` to request, as
    /// `(piece, begin, length)`. Finishes started pieces before opening new ones.
    pub fn pick(
        &mut self,
        meta: &Metainfo,
        peer: &Bitfield,
        conn: u64,
        want: usize,
        out: &mut Vec<(u32, u32, u32)>,
    ) {
        let now = Instant::now();
        self.pick_partial(meta, peer, conn, want, now, STEAL_AFTER, out);
        while out.len() < want {
            let Some(index) = self.pick_new_piece(peer) else { break };
            let size = meta.piece_size(index);
            let blocks = size.div_ceil(BLOCK_SIZE) as usize;
            self.status[index as usize] = PieceStatus::Partial;
            self.partial.insert(
                index,
                Partial { data: vec![0; size as usize], blocks: vec![Block::Missing; blocks], done: 0 },
            );
            self.pick_partial(meta, peer, conn, want, now, STEAL_AFTER, out);
        }
        if out.is_empty() {
            // Everything left is already requested elsewhere: endgame.
            self.pick_partial(meta, peer, conn, want, now, ENDGAME_STEAL_AFTER, out);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pick_partial(
        &mut self,
        meta: &Metainfo,
        peer: &Bitfield,
        conn: u64,
        want: usize,
        now: Instant,
        steal_after: Duration,
        out: &mut Vec<(u32, u32, u32)>,
    ) {
        for (&index, p) in self.partial.iter_mut() {
            if !peer.get(index) {
                continue;
            }
            let size = meta.piece_size(index);
            for (bi, b) in p.blocks.iter_mut().enumerate() {
                if out.len() >= want {
                    return;
                }
                let take = match *b {
                    Block::Missing => true,
                    Block::Requested { conn: c, at } => {
                        c != conn && now.duration_since(at) > steal_after
                    }
                    Block::Done => false,
                };
                if take {
                    *b = Block::Requested { conn, at: now };
                    let begin = bi as u32 * BLOCK_SIZE;
                    out.push((index, begin, (size - begin).min(BLOCK_SIZE)));
                }
            }
        }
    }

    /// Give back every block `conn` has outstanding (choke, snub, disconnect).
    pub fn release_conn(&mut self, conn: u64) {
        let mut idle = Vec::new();
        for (&index, p) in self.partial.iter_mut() {
            let mut busy = p.done > 0;
            for b in p.blocks.iter_mut() {
                match *b {
                    Block::Requested { conn: c, .. } if c == conn => *b = Block::Missing,
                    Block::Requested { .. } => busy = true,
                    _ => {}
                }
            }
            if !busy {
                idle.push(index);
            }
        }
        // Pieces with no data and no requests only hold memory; drop them.
        for index in idle {
            self.partial.remove(&index);
            self.status[index as usize] = PieceStatus::Missing;
        }
    }

    pub fn on_block(&mut self, meta: &Metainfo, index: u32, begin: u32, data: &[u8]) -> BlockResult {
        let Some(p) = self.partial.get_mut(&index) else { return BlockResult::Ignored };
        let size = meta.piece_size(index);
        if begin % BLOCK_SIZE != 0 || begin >= size {
            return BlockResult::Ignored;
        }
        if data.len() as u32 != (size - begin).min(BLOCK_SIZE) {
            return BlockResult::Ignored;
        }
        let bi = (begin / BLOCK_SIZE) as usize;
        if matches!(p.blocks[bi], Block::Done) {
            return BlockResult::Ignored;
        }
        p.data[begin as usize..begin as usize + data.len()].copy_from_slice(data);
        p.blocks[bi] = Block::Done;
        p.done += 1;
        if p.done < p.blocks.len() {
            return BlockResult::Accepted;
        }
        let p = self.partial.remove(&index).unwrap();
        self.status[index as usize] = PieceStatus::Verifying;
        BlockResult::Complete(p.data)
    }
}

pub(crate) struct Torrent {
    pub meta: Metainfo,
    pub storage: Storage,
    pub save_dir: PathBuf,
    pub state: Mutex<State>,
    pub control: watch::Sender<Control>,
    /// Whether the resume data last said paused. `Control::Stop` takes the
    /// place of `Pause` in `control`, and this is what remembers it.
    paused: AtomicBool,
    /// Flips to true when the last piece is verified.
    pub complete: watch::Sender<bool>,
    /// Indices of newly verified pieces, fanned out to every peer task.
    pub have_tx: broadcast::Sender<u32>,
    pub removed: AtomicBool,
    /// One entry per tracker in `meta.trackers`, kept by its `tracker_loop`.
    pub trackers: Mutex<Vec<tracker::TrackerStatus>>,
    /// Held while resume data is written, so that a removal cannot slip in
    /// between the check of `removed` and the write.
    pub saving: Mutex<()>,
    pub downloaded: AtomicU64,
    pub uploaded: AtomicU64,
    pub down_rate: AtomicU64,
    pub up_rate: AtomicU64,
    /// Seconds spent seeding, across restarts.
    pub seed_secs: AtomicU64,
    /// Per-torrent seeding limits, overriding the session's: -2 follows the
    /// session, -1 means no limit. Ratio in thousandths, time in seconds.
    pub ratio_limit: AtomicI64,
    pub seed_limit: AtomicI64,
    /// This torrent's own speed limits, on top of the session's.
    pub down_limit: Limiter,
    pub up_limit: Limiter,
    /// Seeding stopped because a share limit was reached; cleared on resume.
    pub limit_reached: AtomicBool,
    /// Its files are being moved; a replacement takes over when that ends.
    pub moving: AtomicBool,
    /// When it was added and when its download finished, in Unix seconds;
    /// 0 when that is not known.
    pub added: AtomicU64,
    pub completed_at: AtomicU64,
    /// When payload last went either way, this session.
    pub active_at: AtomicU64,
    /// Newly added, not restored: complete data found by the first check
    /// counts as finishing now.
    pub fresh: bool,
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// What we persist per torrent besides the `.torrent` itself.
pub(crate) struct Resume {
    pub save_dir: PathBuf,
    pub paused: bool,
    /// Verified-piece bitfield; absent means "recheck on load".
    pub have: Option<Vec<u8>>,
    /// Payload bytes uploaded over the torrent's lifetime (for share ratios).
    pub uploaded: u64,
    /// Seconds spent seeding.
    pub seed_secs: u64,
    /// Indices of files excluded from the download.
    pub skip: Vec<usize>,
    /// When it was added and when it finished, in Unix seconds; 0 = unknown.
    pub added: u64,
    pub completed: u64,
}

impl Resume {
    pub fn decode(buf: &[u8]) -> Option<Resume> {
        let v = ferrite_bencode::decode(buf).ok()?;
        Some(Resume {
            save_dir: PathBuf::from(v.get(b"save_path")?.as_str()?),
            paused: v.get(b"paused").and_then(Value::as_int) == Some(1),
            have: v.get(b"have").and_then(Value::as_bytes).map(<[u8]>::to_vec),
            uploaded: v.get(b"uploaded").and_then(Value::as_int).map_or(0, |n| n.max(0) as u64),
            seed_secs: v.get(b"seed_time").and_then(Value::as_int).map_or(0, |n| n.max(0) as u64),
            skip: v
                .get(b"skip")
                .and_then(Value::as_list)
                .map(|l| l.iter().filter_map(|v| usize::try_from(v.as_int()?).ok()).collect())
                .unwrap_or_default(),
            added: v.get(b"added").and_then(Value::as_int).map_or(0, |n| n.max(0) as u64),
            completed: v.get(b"completed").and_then(Value::as_int).map_or(0, |n| n.max(0) as u64),
        })
    }
}

impl Torrent {
    /// From now on this torrent writes no resume data. Returns once any
    /// write already under way has finished.
    pub fn retire(&self) {
        let _saving = self.saving.lock().unwrap();
        self.removed.store(true, Ordering::Relaxed);
    }

    pub fn new(meta: Metainfo, save_dir: PathBuf, have: Option<Bitfield>, paused: bool, uploaded: u64) -> (Self, bool) {
        let need_check = have.is_none();
        let state = State::new(&meta, have, need_check);
        let complete = state.is_done();
        let trackers = meta.trackers.iter().map(|url| tracker::TrackerStatus { url: url.clone(), state: "waiting", ..Default::default() }).collect();
        let t = Torrent {
            trackers: Mutex::new(trackers),
            storage: Storage::new(&save_dir, &meta),
            meta,
            save_dir,
            state: Mutex::new(state),
            control: watch::Sender::new(if paused { Control::Pause } else { Control::Run }),
            paused: AtomicBool::new(paused),
            complete: watch::Sender::new(complete),
            have_tx: broadcast::channel(1024).0,
            removed: AtomicBool::new(false),
            saving: Mutex::new(()),
            downloaded: AtomicU64::new(0),
            uploaded: AtomicU64::new(uploaded),
            down_rate: AtomicU64::new(0),
            up_rate: AtomicU64::new(0),
            seed_secs: AtomicU64::new(0),
            ratio_limit: AtomicI64::new(-2),
            seed_limit: AtomicI64::new(-2),
            down_limit: Limiter::new(),
            up_limit: Limiter::new(),
            limit_reached: AtomicBool::new(false),
            moving: AtomicBool::new(false),
            added: AtomicU64::new(0),
            completed_at: AtomicU64::new(0),
            active_at: AtomicU64::new(0),
            fresh: false,
        };
        (t, need_check)
    }

    pub fn save_resume(&self, ctx: &Ctx) {
        let Some(dir) = &ctx.state_dir else { return };
        let _saving = self.saving.lock().unwrap();
        if self.removed.load(Ordering::Relaxed) {
            return;
        }
        let mut d: BTreeMap<Vec<u8>, Value> = BTreeMap::new();
        {
            let mut st = self.state.lock().unwrap();
            st.dirty = false;
            if !st.checking {
                d.insert(b"have".to_vec(), Value::Bytes(st.have.as_bytes().to_vec()));
            }
            let skip: Vec<Value> =
                st.skip.iter().enumerate().filter(|(_, s)| **s).map(|(i, _)| Value::Int(i as i64)).collect();
            if !skip.is_empty() {
                d.insert(b"skip".to_vec(), Value::List(skip));
            }
        }
        d.insert(b"save_path".to_vec(), self.save_dir.to_string_lossy().as_ref().into());
        // Stopping ends the task, at shutdown for one; it is not the user
        // pausing or resuming, and the save that follows it must not forget
        // a pause. Every such choice is saved when it is made.
        let paused = match *self.control.borrow() {
            Control::Stop => self.paused.load(Ordering::Relaxed),
            control => {
                let paused = control == Control::Pause;
                self.paused.store(paused, Ordering::Relaxed);
                paused
            }
        };
        d.insert(b"paused".to_vec(), Value::Int(paused as i64));
        d.insert(b"uploaded".to_vec(), Value::Int(self.uploaded.load(Ordering::Relaxed) as i64));
        d.insert(b"seed_time".to_vec(), Value::Int(self.seed_secs.load(Ordering::Relaxed) as i64));
        for (key, at) in [(&b"added"[..], &self.added), (b"completed", &self.completed_at)] {
            let at = at.load(Ordering::Relaxed);
            if at > 0 {
                d.insert(key.to_vec(), Value::Int(at as i64));
            }
        }
        let path = dir.join(format!("{}.resume", hex(&self.meta.info_hash)));
        let tmp = path.with_extension("resume.tmp");
        if std::fs::write(&tmp, ferrite_bencode::encode(&Value::Dict(d))).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    fn announce_params(&self, ctx: &Ctx, event: Event) -> AnnounceParams {
        let left = {
            let st = self.state.lock().unwrap();
            st.wanted_bytes - st.wanted_have
        };
        AnnounceParams {
            info_hash: self.meta.info_hash,
            peer_id: ctx.peer_id,
            port: ctx.port,
            uploaded: self.uploaded.load(Ordering::Relaxed),
            downloaded: self.downloaded.load(Ordering::Relaxed),
            left,
            event,
        }
    }
}

/// Hash whatever is already on disk and mark the pieces that verify.
/// Pieces are claimed in order by a few worker threads, so the disk still
/// sees a mostly sequential read while SHA-1 runs on several cores.
async fn check(t: &Arc<Torrent>) {
    let t = t.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if !t.storage.any_file_exists() {
            return;
        }
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8);
        let next = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let mut buf = vec![0u8; t.meta.piece_length as usize];
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= t.meta.piece_count() || *t.control.borrow() == Control::Stop {
                            return;
                        }
                        let size = t.meta.piece_size(i) as usize;
                        let ok = t.storage.read(t.meta.piece_offset(i), &mut buf[..size]).is_ok()
                            && <[u8; 20]>::from(Sha1::digest(&buf[..size])) == t.meta.pieces[i as usize];
                        let mut st = t.state.lock().unwrap();
                        st.checked += 1;
                        if ok {
                            st.mark_have(i, &t.meta);
                        }
                    }
                });
            }
        });
    })
    .await;
}

pub(crate) async fn run(t: Arc<Torrent>, ctx: Arc<Ctx>, need_check: bool) {
    if need_check {
        check(&t).await;
    }
    let complete = {
        let mut st = t.state.lock().unwrap();
        st.checking = false;
        // The check may have found pieces: recount what is left to fetch.
        let skip = st.skip.clone();
        st.set_skip(&t.meta, &skip);
        st.is_done()
    };
    if complete {
        t.complete.send_replace(true);
        // Complete from the start: that is when it finished, unless it is a
        // restored torrent that never recorded when.
        if (t.fresh || need_check) && t.completed_at.load(Ordering::Relaxed) == 0 {
            t.completed_at.store(unix_now(), Ordering::Relaxed);
        }
    }
    let mut was_complete = complete;
    {
        let t2 = t.clone();
        let skip = t.state.lock().unwrap().skip.clone();
        let res = tokio::task::spawn_blocking(move || t2.storage.create_empty_files(&skip)).await;
        if let Ok(Err(e)) = res {
            t.state.lock().unwrap().error = Some(e.to_string());
        }
    }
    t.save_resume(&ctx);

    if !t.meta.private {
        tokio::spawn(dht_loop(t.clone(), ctx.clone()));
    }
    for (index, url) in t.meta.trackers.iter().enumerate() {
        tokio::spawn(tracker_loop(t.clone(), ctx.clone(), index, url.clone()));
    }

    let mut ctl = t.control.subscribe();
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (mut last_down, mut last_up) = (0u64, t.uploaded.load(Ordering::Relaxed));
    let mut ticks = 0u32;
    loop {
        let ticked = tokio::select! {
            _ = tick.tick() => true,
            r = ctl.changed() => {
                if r.is_err() { break; }
                false
            }
        };
        let control = *ctl.borrow();
        if control == Control::Stop {
            break;
        }
        if ticked {
            ticks += 1;
            let down = t.downloaded.load(Ordering::Relaxed);
            let up = t.uploaded.load(Ordering::Relaxed);
            let smooth = |old: u64, delta: u64| (old * 7 + delta * 3) / 10;
            t.down_rate.store(smooth(t.down_rate.load(Ordering::Relaxed), down - last_down), Ordering::Relaxed);
            t.up_rate.store(smooth(t.up_rate.load(Ordering::Relaxed), up - last_up), Ordering::Relaxed);
            if down != last_down || up != last_up {
                t.active_at.store(unix_now(), Ordering::Relaxed);
            }
            (last_down, last_up) = (down, up);
            let complete = *t.complete.borrow();
            // The download just finished (not: was already complete when added).
            if !complete {
                was_complete = false; // more files were selected after it finished
            }
            if complete && !was_complete {
                was_complete = true;
                if t.completed_at.load(Ordering::Relaxed) == 0 {
                    t.completed_at.store(unix_now(), Ordering::Relaxed);
                    t.save_resume(&ctx);
                }
                let command = ctx.live.settings.lock().unwrap().on_finished.clone();
                if let Some(command) = command {
                    let info = crate::hooks::HookInfo::new(&t.meta, &t.save_dir);
                    tokio::task::spawn_blocking(move || crate::hooks::run(&command, &info));
                }
            }
            let seeding = complete && control == Control::Run;
            if seeding {
                t.seed_secs.fetch_add(1, Ordering::Relaxed);
            }
            // Share ratio or seeding time reached: stop seeding.
            // The torrent's own limits win over the session's; 0 means none.
            let pick = |own: i64, session: u64| match own {
                -2 => session,
                n if n < 0 => 0,
                n => (n as u64).max(1),
            };
            let ratio = pick(t.ratio_limit.load(Ordering::Relaxed), ctx.live.ratio_limit_milli.load(Ordering::Relaxed));
            let time = pick(t.seed_limit.load(Ordering::Relaxed), ctx.live.seed_time_limit_secs.load(Ordering::Relaxed));
            if seeding
                && ((ratio > 0 && up.saturating_mul(1000) / t.meta.total_length.max(1) >= ratio)
                    || (time > 0 && t.seed_secs.load(Ordering::Relaxed) >= time))
            {
                t.limit_reached.store(true, Ordering::Relaxed);
                t.control.send_replace(Control::Pause);
                t.save_resume(&ctx);
                continue;
            }
            if ticks % 10 == 0 && t.state.lock().unwrap().dirty {
                t.save_resume(&ctx);
            }
        }
        if control == Control::Run {
            connect_more(&t, &ctx);
        }
    }
    t.save_resume(&ctx);
}

fn connect_more(t: &Arc<Torrent>, ctx: &Arc<Ctx>) {
    let mut addrs = Vec::new();
    {
        let mut st = t.state.lock().unwrap();
        while ctx.live.has_room(st.peers.len() + st.connecting) && addrs.len() < MAX_CONNECTS_PER_TICK {
            let Some(a) = st.candidates.pop_front() else { break };
            st.connecting += 1;
            addrs.push(a);
        }
    }
    for a in addrs {
        tokio::spawn(peer::connect_outgoing(t.clone(), ctx.clone(), a));
    }
}

async fn tracker_loop(t: Arc<Torrent>, ctx: Arc<Ctx>, index: usize, url: String) {
    let note = |change: &dyn Fn(&mut tracker::TrackerStatus)| {
        if let Some(status) = t.trackers.lock().unwrap().get_mut(index) {
            change(status);
        }
    };
    let mut ctl = t.control.subscribe();
    let mut complete = t.complete.subscribe();
    let mut event = Event::Started;
    let mut announced = false;
    loop {
        // Sit out pauses; leave on stop.
        loop {
            let c = *ctl.borrow_and_update();
            match c {
                Control::Run => break,
                Control::Stop => return,
                Control::Pause | Control::Queued => {
                    if ctl.changed().await.is_err() {
                        return;
                    }
                }
            }
        }

        let params = t.announce_params(&ctx, event);
        let sent = std::time::SystemTime::now();
        let res = timeout(Duration::from_secs(45), ctx.announce(&url, &params)).await;
        let wait = match res {
            Ok(Ok(resp)) => {
                announced = true;
                event = Event::None;
                note(&|s| {
                    (s.state, s.error) = ("working", None);
                    (s.peers, s.seeders, s.leechers) = (resp.peers.len(), resp.seeders, resp.leechers);
                });
                t.state.lock().unwrap().add_candidates(resp.peers);
                Duration::from_secs(resp.interval.clamp(60, 3600) as u64)
            }
            failed => {
                let why = match failed {
                    Ok(Err(crate::Error::Tracker(why))) => why,
                    Ok(Err(other)) => other.to_string(),
                    _ => "the tracker did not answer in time".into(),
                };
                note(&|s| (s.state, s.error, s.peers) = ("error", Some(why.clone()), 0));
                Duration::from_secs(120)
            }
        };
        note(&|s| (s.last_announce, s.next_announce) = (Some(sent), Some(std::time::SystemTime::now() + wait)));

        tokio::select! {
            _ = sleep(wait) => {}
            r = complete.changed() => {
                if r.is_ok() && *complete.borrow() {
                    event = Event::Completed;
                }
            }
            r = ctl.changed() => {
                let c = if r.is_ok() { *ctl.borrow() } else { Control::Stop };
                if c != Control::Run {
                    if announced {
                        let params = t.announce_params(&ctx, Event::Stopped);
                        let _ = timeout(
                            Duration::from_secs(5),
                            ctx.announce(&url, &params),
                        )
                        .await;
                        announced = false;
                    }
                    event = Event::Started;
                }
            }
        }
    }
}

/// Periodically look the torrent up in the DHT and announce ourselves there.
async fn dht_loop(t: Arc<Torrent>, ctx: Arc<Ctx>) {
    let Some(dht) = ctx.dht.clone() else { return };
    let mut ctl = t.control.subscribe();
    let mut wait = Duration::from_secs(5);
    loop {
        loop {
            let c = *ctl.borrow_and_update();
            match c {
                Control::Run => break,
                Control::Stop => return,
                Control::Pause | Control::Queued => {
                    if ctl.changed().await.is_err() {
                        return;
                    }
                }
            }
        }
        let mut rx = dht.get_peers(t.meta.info_hash, Some(ctx.port));
        let mut found = 0;
        while let Some(peers) = rx.recv().await {
            found += peers.len();
            t.state.lock().unwrap().add_candidates(peers);
        }
        // Retry quickly while the DHT is still warming up, then settle down.
        wait = if found == 0 { (wait * 2).min(Duration::from_secs(300)) } else { Duration::from_secs(300) };
        tokio::select! {
            _ = sleep(wait) => {}
            _ = ctl.changed() => {}
        }
    }
}

impl Resume {
    pub fn encode(&self) -> Vec<u8> {
        let mut d: BTreeMap<Vec<u8>, Value> = BTreeMap::new();
        d.insert(b"save_path".to_vec(), self.save_dir.to_string_lossy().as_ref().into());
        d.insert(b"paused".to_vec(), Value::Int(self.paused as i64));
        d.insert(b"uploaded".to_vec(), Value::Int(self.uploaded as i64));
        d.insert(b"seed_time".to_vec(), Value::Int(self.seed_secs as i64));
        if self.added > 0 {
            d.insert(b"added".to_vec(), Value::Int(self.added as i64));
        }
        if self.completed > 0 {
            d.insert(b"completed".to_vec(), Value::Int(self.completed as i64));
        }
        if !self.skip.is_empty() {
            d.insert(b"skip".to_vec(), Value::List(self.skip.iter().map(|&i| Value::Int(i as i64)).collect()));
        }
        if let Some(have) = &self.have {
            d.insert(b"have".to_vec(), Value::Bytes(have.clone()));
        }
        ferrite_bencode::encode(&Value::Dict(d))
    }
}
