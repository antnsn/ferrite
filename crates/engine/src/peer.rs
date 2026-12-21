//! One task per peer connection: wire protocol state machine, request
//! pipelining, uploads, and piece verification.

use std::collections::{BTreeMap, HashSet};
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ferrite_bencode::Value;
use sha1::{Digest, Sha1};
use crate::mse::{Secured, SecuredRead, SecuredWrite};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{MissedTickBehavior, interval, timeout};

use crate::BLOCK_SIZE;
use crate::bitfield::Bitfield;
use crate::magnet::metadata_header;
use crate::tracker::{parse_compact_v4, parse_compact_v6};
use crate::torrent::{BlockResult, Control, Ctx, Torrent};
use crate::wire::{Handshake, Message};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(150);
const SNUB_TIMEOUT: Duration = Duration::from_secs(30);
const KEEPALIVE_TICKS: u32 = 60;
const MIN_PIPELINE: usize = 4;
/// Upper bound on requests in flight; also capped by the peer's advertised queue.
const MAX_PIPELINE: usize = 250;
/// Request queue length assumed for peers that do not advertise one.
const DEFAULT_REQQ: usize = 250;
/// Largest block we serve; bigger requests are a protocol violation.
const MAX_REQUEST: u32 = 128 * 1024;

/// The connection must be closed.
struct Disconnect;
type Flow = Result<(), Disconnect>;

pub(crate) async fn connect_outgoing(t: Arc<Torrent>, ctx: Arc<Ctx>, addr: SocketAddr) {
    let attempt = if ctx.live.refuse(addr.ip()) {
        Err(std::io::ErrorKind::PermissionDenied.into())
    } else {
        crate::mse::connect(&ctx, addr, &t.meta.info_hash, CONNECT_TIMEOUT).await
    };
    t.state.lock().unwrap().connecting -= 1;
    if let Ok((stream, hs)) = attempt {
        if hs.info_hash == t.meta.info_hash && hs.peer_id != ctx.peer_id {
            run_peer(t.clone(), ctx.clone(), stream, addr, &hs, true).await;
        }
    }
    // Forget the address so a later announce can offer it again.
    t.state.lock().unwrap().known.remove(&addr);
}

async fn read_loop(rd: SecuredRead, tx: mpsc::Sender<Message>) {
    // Buffered: a 16 KiB block would otherwise cost two receive syscalls.
    let mut rd = tokio::io::BufReader::with_capacity(64 * 1024, rd);
    while let Ok(msg) = Message::read(&mut rd).await {
        if tx.send(msg).await.is_err() {
            break;
        }
    }
}

async fn write_loop(mut wr: SecuredWrite, mut rx: mpsc::Receiver<Message>) {
    let mut buf = Vec::with_capacity(32 * 1024);
    while let Some(msg) = rx.recv().await {
        buf.clear();
        msg.encode(&mut buf);
        // Coalesce whatever else is queued into one write.
        while buf.len() < 64 * 1024 {
            match rx.try_recv() {
                Ok(m) => m.encode(&mut buf),
                Err(_) => break,
            }
        }
        if wr.send(&mut buf).await.is_err() {
            break;
        }
    }
}

struct Peer {
    t: Arc<Torrent>,
    conn: u64,
    /// This connection's figures, for the peer list.
    stats: Arc<crate::torrent::PeerStats>,
    sent_this_tick: u64,
    up_rate: f64,
    addr: SocketAddr,
    /// Extension message ids the peer assigned (0 = unsupported).
    their_metadata_id: u8,
    their_pex_id: u8,
    pex_sent: HashSet<SocketAddrV4>,
    their_reqq: usize,
    out: mpsc::Sender<Message>,
    /// Pieces the remote side has.
    bits: Bitfield,
    am_choking: bool,
    am_interested: bool,
    peer_choking: bool,
    /// Requests sent and not yet answered.
    pending: usize,
    pipeline: usize,
    dht: Option<crate::dht::Dht>,
    ctx: Arc<Ctx>,
    rate: f64,
    bytes_this_tick: u64,
    last_recv: Instant,
    last_block: Instant,
    snubs: u32,
}

/// Drive an established, handshaken connection until it closes.
pub(crate) async fn run_peer(
    t: Arc<Torrent>,
    ctx: Arc<Ctx>,
    stream: Secured,
    addr: SocketAddr,
    hs: &Handshake,
    outgoing: bool,
) {
    ctx.live.connections.fetch_add(1, Ordering::Relaxed);
    let encrypted = stream.encrypted();
    let (rd, wr) = stream.split();
    let (out_tx, out_rx) = mpsc::channel::<Message>(256);
    let (in_tx, mut in_rx) = mpsc::channel::<Message>(64);
    let writer = tokio::spawn(write_loop(wr, out_rx));
    let reader = tokio::spawn(read_loop(rd, in_tx));

    let mut ctl = t.control.subscribe();
    // Subscribe before snapshotting our bitfield so no HAVE falls in between.
    let mut have_rx = t.have_tx.subscribe();
    let (conn, stats, our_bits) = {
        let mut st = t.state.lock().unwrap();
        let (conn, stats) = st.register_peer(addr, outgoing, encrypted, crate::torrent::client_name(&hs.peer_id));
        (conn, stats, (st.have.count() > 0).then(|| st.have.as_bytes().to_vec()))
    };

    let now = Instant::now();
    let mut p = Peer {
        bits: Bitfield::new(t.meta.piece_count()),
        t: t.clone(),
        conn,
        stats,
        sent_this_tick: 0,
        up_rate: 0.0,
        addr,
        their_metadata_id: 0,
        their_pex_id: 0,
        pex_sent: HashSet::new(),
        their_reqq: DEFAULT_REQQ,
        out: out_tx,
        am_choking: true,
        am_interested: false,
        peer_choking: true,
        pending: 0,
        pipeline: MIN_PIPELINE,
        dht: ctx.dht.clone(),
        ctx: ctx.clone(),
        rate: 0.0,
        bytes_this_tick: 0,
        last_recv: now,
        last_block: now,
        snubs: 0,
    };

    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ticks = 0u32;

    let _: Flow = async {
        if *ctl.borrow() != Control::Run {
            return Err(Disconnect);
        }
        if hs.supports_extensions() {
            p.send(ext_handshake(&t, &ctx)).await?;
        }
        if let (true, Some(_)) = (hs.supports_dht(), &ctx.dht) {
            p.send(Message::Port(ctx.port)).await?;
        }
        if let Some(bits) = our_bits {
            p.send(Message::Bitfield(bits)).await?;
        }
        loop {
            tokio::select! {
                msg = in_rx.recv() => {
                    let Some(msg) = msg else { return Err(Disconnect) };
                    p.handle(msg).await?;
                }
                have = have_rx.recv() => match have {
                    Ok(index) => {
                        p.send(Message::Have(index)).await?;
                        // Two seeds have nothing to say to each other.
                        if p.bits.is_full() && *t.complete.borrow() {
                            return Err(Disconnect);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Err(Disconnect),
                },
                _ = tick.tick() => {
                    ticks += 1;
                    if ticks % 60 == 3 {
                        if let Some(pex) = p.pex_message() {
                            p.send(pex).await?;
                        }
                    }
                    if ticks % KEEPALIVE_TICKS == 0 {
                        p.send(Message::KeepAlive).await?;
                    }
                    p.tick().await?;
                }
                r = ctl.changed() => {
                    if r.is_err() || *ctl.borrow() != Control::Run {
                        return Err(Disconnect);
                    }
                }
            }
        }
    }
    .await;

    ctx.live.connections.fetch_sub(1, Ordering::Relaxed);
    reader.abort();
    writer.abort();
    let mut st = t.state.lock().unwrap();
    st.peers.remove(&conn);
    st.release_conn(conn);
    for i in 0..p.bits.len() {
        if p.bits.get(i) {
            st.availability[i as usize] = st.availability[i as usize].saturating_sub(1);
        }
    }
}

impl Peer {
    async fn send(&self, msg: Message) -> Flow {
        match timeout(SEND_TIMEOUT, self.out.send(msg)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Disconnect),
        }
    }

    async fn handle(&mut self, msg: Message) -> Flow {
        self.last_recv = Instant::now();
        let pieces = self.t.meta.piece_count();
        match msg {
            Message::KeepAlive | Message::NotInterested | Message::Cancel { .. } | Message::Unknown(_) => {}
            Message::Port(port) => {
                if let (Some(dht), true) = (&self.dht, port != 0) {
                    dht.add_node(SocketAddr::new(self.addr.ip(), port));
                }
            }
            Message::Extended { id, payload } => self.extended(id, payload).await?,
            Message::Choke => {
                self.peer_choking = true;
                self.release();
            }
            Message::Unchoke => {
                self.peer_choking = false;
                self.fill().await?;
            }
            Message::Interested => {
                // TODO: real choker (tit-for-tat + optimistic unchoke, upload slots).
                if self.am_choking {
                    self.am_choking = false;
                    self.send(Message::Unchoke).await?;
                }
            }
            Message::Have(index) => {
                if index >= pieces {
                    return Err(Disconnect);
                }
                if self.bits.set(index) {
                    let wanted = self.learned_pieces(index..index + 1)?;
                    if wanted {
                        self.show_interest().await?;
                        self.fill().await?;
                    }
                }
            }
            Message::Bitfield(raw) => {
                if self.bits.count() != 0 {
                    return Err(Disconnect);
                }
                self.bits = Bitfield::from_bytes(&raw, pieces).ok_or(Disconnect)?;
                if self.learned_pieces(0..pieces)? {
                    self.show_interest().await?;
                    self.fill().await?;
                }
            }
            Message::Request { index, begin, length } => self.serve(index, begin, length).await?,
            Message::Piece { index, begin, data } => {
                let now = Instant::now();
                self.pending = self.pending.saturating_sub(1);
                self.last_block = now;
                self.snubs = 0;
                self.bytes_this_tick += data.len() as u64;
                // Slow start: grow with every block until the next tick re-estimates.
                self.pipeline = (self.pipeline + 1).min(MAX_PIPELINE).min(self.their_reqq);
                self.t.downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                self.stats.downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                self.ctx.live.down.take(data.len() as u64).await;
                self.t.down_limit.take(data.len() as u64).await;
                let result = self.t.state.lock().unwrap().on_block(&self.t.meta, index, begin, &data);
                if let BlockResult::Complete(buf) = result {
                    finish_piece(&self.t, index, buf).await;
                }
                self.fill().await?;
            }
        }
        Ok(())
    }

    /// Account for pieces in `range` the peer just announced. Returns whether
    /// any of them is one we still need.
    fn learned_pieces(&mut self, range: std::ops::Range<u32>) -> Result<bool, Disconnect> {
        self.stats.pieces.store(self.bits.count(), Ordering::Relaxed);
        let mut st = self.t.state.lock().unwrap();
        let mut wanted = false;
        for i in range {
            if self.bits.get(i) {
                st.availability[i as usize] = st.availability[i as usize].saturating_add(1);
                wanted |= st.wants(i);
            }
        }
        if self.bits.is_full() {
            if st.is_done() {
                return Err(Disconnect);
            }
            if let Some(entry) = st.peers.get_mut(&self.conn) {
                entry.seed = true;
            }
        }
        Ok(wanted)
    }

    async fn show_interest(&mut self) -> Flow {
        if !self.am_interested {
            self.am_interested = true;
            self.send(Message::Interested).await?;
        }
        Ok(())
    }

    fn release(&mut self) {
        self.t.state.lock().unwrap().release_conn(self.conn);
        self.pending = 0;
    }

    /// Top the request pipeline back up.
    async fn fill(&mut self) -> Flow {
        if self.peer_choking || !self.am_interested || self.pending >= self.pipeline {
            return Ok(());
        }
        let mut reqs = Vec::new();
        self.t.state.lock().unwrap().pick(
            &self.t.meta,
            &self.bits,
            self.conn,
            self.pipeline - self.pending,
            &mut reqs,
        );
        if self.pending == 0 && !reqs.is_empty() {
            self.last_block = Instant::now();
        }
        self.pending += reqs.len();
        for (index, begin, length) in reqs {
            self.send(Message::Request { index, begin, length }).await?;
        }
        Ok(())
    }

    async fn serve(&mut self, index: u32, begin: u32, length: u32) -> Flow {
        if self.am_choking {
            return Ok(());
        }
        let meta = &self.t.meta;
        if index >= meta.piece_count() || length == 0 || length > MAX_REQUEST {
            return Err(Disconnect);
        }
        if begin.checked_add(length).is_none_or(|end| end > meta.piece_size(index)) {
            return Err(Disconnect);
        }
        if !self.t.state.lock().unwrap().have.get(index) {
            return Ok(());
        }
        self.ctx.live.up.take(length as u64).await;
        self.t.up_limit.take(length as u64).await;
        // One positional read per block: the OS page cache already makes this
        // cheap, and a per-peer piece cache measured ~2x slower on loopback.
        let t = self.t.clone();
        let read = tokio::task::spawn_blocking(move || {
            let mut data = vec![0u8; length as usize];
            t.storage.read(t.meta.piece_offset(index) + begin as u64, &mut data).map(|_| data)
        })
        .await;
        let Ok(Ok(data)) = read else { return Ok(()) };
        self.send(Message::Piece { index, begin, data }).await?;
        self.t.uploaded.fetch_add(length as u64, Ordering::Relaxed);
        self.stats.uploaded.fetch_add(length as u64, Ordering::Relaxed);
        self.sent_this_tick += length as u64;
        Ok(())
    }

    async fn tick(&mut self) -> Flow {
        self.rate = self.rate * 0.5 + self.bytes_this_tick as f64 * 0.5;
        self.bytes_this_tick = 0;
        self.up_rate = self.up_rate * 0.5 + self.sent_this_tick as f64 * 0.5;
        self.sent_this_tick = 0;
        self.stats.down_rate.store(self.rate as u64, Ordering::Relaxed);
        self.stats.up_rate.store(self.up_rate as u64, Ordering::Relaxed);
        // Keep roughly two seconds of requests in flight.
        self.pipeline =
            ((self.rate / BLOCK_SIZE as f64 * 2.0) as usize).clamp(MIN_PIPELINE, MAX_PIPELINE).min(self.their_reqq);

        if self.last_recv.elapsed() > IDLE_TIMEOUT || self.ctx.live.blocked(self.addr.ip()) {
            return Err(Disconnect);
        }
        if self.pending > 0 && self.last_block.elapsed() > SNUB_TIMEOUT {
            self.snubs += 1;
            if self.snubs >= 2 {
                return Err(Disconnect);
            }
            self.release();
        }
        // Files may have been selected since this peer was last looked at.
        if !self.am_interested && self.t.state.lock().unwrap().interesting(&self.bits) {
            self.show_interest().await?;
        }
        self.fill().await
    }
}

/// Hash a fully downloaded piece and, if it verifies, write it to disk.
async fn finish_piece(t: &Arc<Torrent>, index: u32, data: Vec<u8>) {
    let t2 = t.clone();
    let res = tokio::task::spawn_blocking(move || {
        if <[u8; 20]>::from(Sha1::digest(&data)) != t2.meta.pieces[index as usize] {
            return Ok(false);
        }
        t2.storage.write(t2.meta.piece_offset(index), &data).map(|_| true)
    })
    .await;

    match res {
        Ok(Ok(true)) => {
            let complete = {
                let mut st = t.state.lock().unwrap();
                st.mark_have(index, &t.meta);
                st.is_done()
            };
            let _ = t.have_tx.send(index);
            if complete {
                t.complete.send_replace(true);
            }
        }
        Ok(Err(e)) => {
            // Disk trouble (full, permissions): stop rather than loop on it.
            let mut st = t.state.lock().unwrap();
            st.mark_failed(index);
            st.error = Some(e.to_string());
            drop(st);
            t.control.send_if_modified(|c| {
                let run = *c == Control::Run;
                if run {
                    *c = Control::Pause;
                }
                run
            });
        }
        _ => t.state.lock().unwrap().mark_failed(index),
    }
}

// ---- extension protocol (BEP 10): ut_metadata (BEP 9), ut_pex (BEP 11) ----

/// The ids we ask peers to use when sending us extension messages.
const UT_METADATA: u8 = 1;
const UT_PEX: u8 = 2;
const MAX_PEX_ADDED: usize = 50;

fn ext_handshake(t: &Torrent, ctx: &Ctx) -> Message {
    let mut m = BTreeMap::new();
    m.insert(b"ut_metadata".to_vec(), Value::Int(UT_METADATA as i64));
    if !t.meta.private {
        m.insert(b"ut_pex".to_vec(), Value::Int(UT_PEX as i64));
    }
    let mut d = BTreeMap::new();
    d.insert(b"m".to_vec(), Value::Dict(m));
    d.insert(b"metadata_size".to_vec(), Value::Int(t.meta.info_bytes.len() as i64));
    d.insert(b"p".to_vec(), Value::Int(ctx.port as i64));
    d.insert(b"reqq".to_vec(), Value::Int(250));
    d.insert(b"v".to_vec(), concat!("Ferrite ", env!("CARGO_PKG_VERSION")).into());
    Message::Extended { id: 0, payload: ferrite_bencode::encode(&Value::Dict(d)) }
}

impl Peer {
    async fn extended(&mut self, id: u8, payload: Vec<u8>) -> Flow {
        let Ok((d, used)) = ferrite_bencode::decode_prefix(&payload) else { return Err(Disconnect) };
        match id {
            0 => {
                let ext_id = |name: &[u8]| {
                    d.get(b"m").and_then(|m| m.get(name)).and_then(Value::as_int).filter(|i| (1..256).contains(i)).unwrap_or(0) as u8
                };
                self.their_metadata_id = ext_id(b"ut_metadata");
                self.their_pex_id = ext_id(b"ut_pex");
                // The client's own name for itself beats our reading of its peer id.
                if let Some(name) = d.get(b"v").and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty() && v.len() <= 64) {
                    let name: String = name.chars().filter(|c| !c.is_control()).collect();
                    if let Some(entry) = self.t.state.lock().unwrap().peers.get_mut(&self.conn) {
                        entry.client = name;
                    }
                }
                if let Some(reqq) = d.get(b"reqq").and_then(Value::as_int) {
                    self.their_reqq = (reqq.clamp(1, MAX_PIPELINE as i64)) as usize;
                }
                if let Some(port) = d.get(b"p").and_then(Value::as_int).and_then(|p| u16::try_from(p).ok()) {
                    if port != 0 {
                        let listen = SocketAddr::new(self.addr.ip(), port);
                        if let Some(e) = self.t.state.lock().unwrap().peers.get_mut(&self.conn) {
                            e.listen.get_or_insert(listen);
                        }
                    }
                }
            }
            UT_METADATA => {
                // Only requests matter here: we always have the metadata.
                if d.get(b"msg_type").and_then(Value::as_int) != Some(0) || self.their_metadata_id == 0 {
                    return Ok(());
                }
                let piece = d.get(b"piece").and_then(Value::as_int).unwrap_or(-1);
                let info = &self.t.meta.info_bytes;
                let start = usize::try_from(piece).ok().and_then(|p| p.checked_mul(BLOCK_SIZE as usize));
                let payload = match start.filter(|&s| s < info.len()) {
                    Some(s) => {
                        let mut out = metadata_header(1, piece, Some(info.len()));
                        out.extend_from_slice(&info[s..(s + BLOCK_SIZE as usize).min(info.len())]);
                        out
                    }
                    None => metadata_header(2, piece, None),
                };
                self.send(Message::Extended { id: self.their_metadata_id, payload }).await?;
            }
            UT_PEX if !self.t.meta.private && self.ctx.live.pex.load(Ordering::Relaxed) => {
                let _ = used;
                let mut peers = Vec::new();
                if let Some(b) = d.get(b"added").and_then(Value::as_bytes) {
                    parse_compact_v4(b, &mut peers);
                }
                if let Some(b) = d.get(b"added6").and_then(Value::as_bytes) {
                    parse_compact_v6(b, &mut peers);
                }
                peers.truncate(200);
                self.t.state.lock().unwrap().add_candidates(peers);
            }
            _ => {}
        }
        Ok(())
    }

    /// Tell the peer about connectable peers it has not heard of from us yet.
    fn pex_message(&mut self) -> Option<Message> {
        if self.their_pex_id == 0 || self.t.meta.private || !self.ctx.live.pex.load(Ordering::Relaxed) {
            return None;
        }
        let mut added = Vec::new();
        {
            let st = self.t.state.lock().unwrap();
            for (id, entry) in &st.peers {
                if added.len() >= MAX_PEX_ADDED * 6 {
                    break;
                }
                if let (true, Some(SocketAddr::V4(a))) = (*id != self.conn, entry.listen) {
                    if self.pex_sent.insert(a) {
                        added.extend_from_slice(&a.ip().octets());
                        added.extend_from_slice(&a.port().to_be_bytes());
                    }
                }
            }
        }
        if added.is_empty() {
            return None;
        }
        let mut d = BTreeMap::new();
        d.insert(b"added.f".to_vec(), Value::Bytes(vec![0; added.len() / 6]));
        d.insert(b"added".to_vec(), Value::Bytes(added));
        Some(Message::Extended { id: self.their_pex_id, payload: ferrite_bencode::encode(&Value::Dict(d)) })
    }
}
