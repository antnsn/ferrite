//! µTP (BEP 29): a reliable, ordered byte stream over UDP with delay-based
//! congestion control (LEDBAT), so that it backs off before it fills the
//! queue in the user's router. Peers behind some NATs and firewalls can
//! only be reached this way.
//!
//! [`Utp`] shares the session's UDP sockets with the DHT: whoever reads a
//! socket hands µTP's datagrams to [`Utp::on_packet`]. Each connection is
//! one task that owns all its protocol state; a [`UtpStream`] talks to it
//! through two byte buffers.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

const HEADER: usize = 20;
/// Payload per packet: small enough to pass any sane path unfragmented,
/// tunnels and IPv6 included.
const PAYLOAD: usize = 1340;
const ST_DATA: u8 = 0;
const ST_FIN: u8 = 1;
const ST_STATE: u8 = 2;
const ST_RESET: u8 = 3;
const ST_SYN: u8 = 4;
const VERSION: u8 = 1;
const EXT_SACK: u8 = 1;

/// How much received data may wait for the application; also the window
/// advertised to the other side.
const RECV_BUFFER: usize = 1 << 20;
/// How much the application may queue for sending.
const SEND_BUFFER: usize = 512 * 1024;
const MIN_CWND: f64 = (2 * PAYLOAD) as f64;
const MAX_CWND: f64 = (4 << 20) as f64;
/// The queuing delay LEDBAT aims for, in microseconds.
const TARGET_DELAY: f64 = 100_000.0;
/// Most the window may grow per round trip once out of slow start.
const GAIN_PER_RTT: f64 = 3000.0;
const MIN_RTO: Duration = Duration::from_millis(500);
const MAX_RTO: Duration = Duration::from_secs(16);
/// Out-of-order packets kept, and how far ahead a packet may be.
const REORDER_LIMIT: u16 = 1024;
/// A connection attempt is given up after this many unanswered SYNs,
/// about seven seconds.
const SYN_TRIES: u32 = 3;
/// Retransmission timeouts in a row before the connection is given up.
const MAX_TIMEOUTS: u32 = 6;
const MAX_CONNECTIONS: usize = 4096;
/// Packets that may wait for a connection's task; more are dropped.
const QUEUE: usize = 1024;

fn now_micros() -> u32 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u32
}

/// `a` comes before or at `b`, in 16-bit sequence space.
fn seq_le(a: u16, b: u16) -> bool {
    b.wrapping_sub(a) < 0x8000
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Header {
    kind: u8,
    conn_id: u16,
    timestamp: u32,
    timestamp_diff: u32,
    wnd: u32,
    seq: u16,
    ack: u16,
}

/// Split a datagram into header, selective-ack bitmask and payload.
fn parse(data: &[u8]) -> Option<(Header, Option<&[u8]>, &[u8])> {
    if data.len() < HEADER || data[0] & 0x0f != VERSION || data[0] >> 4 > ST_SYN {
        return None;
    }
    let u16_at = |i: usize| u16::from_be_bytes([data[i], data[i + 1]]);
    let u32_at = |i: usize| u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let header = Header { kind: data[0] >> 4, conn_id: u16_at(2), timestamp: u32_at(4), timestamp_diff: u32_at(8), wnd: u32_at(12), seq: u16_at(16), ack: u16_at(18) };
    // Extensions are a chain: each names the next one's type and its own length.
    let (mut ext, mut at, mut sack) = (data[1], HEADER, None);
    while ext != 0 {
        let (next, len) = (*data.get(at)?, *data.get(at + 1)? as usize);
        let body = data.get(at + 2..at + 2 + len)?;
        if ext == EXT_SACK {
            sack = Some(body);
        }
        (ext, at) = (next, at + 2 + len);
    }
    Some((header, sack, &data[at..]))
}

fn encode(h: &Header, sack: Option<&[u8]>, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len() + sack.map_or(0, |s| s.len() + 2));
    out.push(h.kind << 4 | VERSION);
    out.push(if sack.is_some() { EXT_SACK } else { 0 });
    out.extend_from_slice(&h.conn_id.to_be_bytes());
    out.extend_from_slice(&h.timestamp.to_be_bytes());
    out.extend_from_slice(&h.timestamp_diff.to_be_bytes());
    out.extend_from_slice(&h.wnd.to_be_bytes());
    out.extend_from_slice(&h.seq.to_be_bytes());
    out.extend_from_slice(&h.ack.to_be_bytes());
    if let Some(sack) = sack {
        out.push(0);
        out.push(sack.len() as u8);
        out.extend_from_slice(sack);
    }
    out.extend_from_slice(payload);
    out
}

// ---- what the stream and the connection task share ------------------------

#[derive(Default)]
struct RecvSide {
    data: VecDeque<u8>,
    /// The other side has finished sending.
    eof: bool,
    waker: Option<Waker>,
}

#[derive(Default)]
struct SendSide {
    data: VecDeque<u8>,
    /// The application has finished sending.
    shutdown: bool,
    waker: Option<Waker>,
}

struct Shared {
    recv: Mutex<RecvSide>,
    send: Mutex<SendSide>,
    /// Why the connection ended, if it did not end cleanly.
    error: Mutex<Option<io::ErrorKind>>,
    /// Stream handles alive; at zero the connection winds down.
    handles: AtomicUsize,
    /// Wakes the connection task: data to send, room to receive, or closing.
    wake: Notify,
}

/// One end of a µTP connection. Clones share the connection, so one can
/// read while another writes.
pub(crate) struct UtpStream {
    shared: Arc<Shared>,
}

impl Clone for UtpStream {
    fn clone(&self) -> Self {
        self.shared.handles.fetch_add(1, Ordering::Relaxed);
        UtpStream { shared: self.shared.clone() }
    }
}

impl Drop for UtpStream {
    fn drop(&mut self) {
        if self.shared.handles.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.shared.send.lock().unwrap().shutdown = true;
            self.shared.wake.notify_one();
        }
    }
}

impl AsyncRead for UtpStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut recv = self.shared.recv.lock().unwrap();
        if !recv.data.is_empty() {
            let n = recv.data.len().min(buf.remaining());
            let (a, b) = recv.data.as_slices();
            let from_a = n.min(a.len());
            buf.put_slice(&a[..from_a]);
            buf.put_slice(&b[..n - from_a]);
            recv.data.drain(..n);
            drop(recv);
            // The window may have opened again.
            self.shared.wake.notify_one();
            return Poll::Ready(Ok(()));
        }
        if recv.eof {
            return Poll::Ready(Ok(()));
        }
        if let Some(kind) = *self.shared.error.lock().unwrap() {
            return Poll::Ready(Err(kind.into()));
        }
        recv.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for UtpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if let Some(kind) = *self.shared.error.lock().unwrap() {
            return Poll::Ready(Err(kind.into()));
        }
        let mut send = self.shared.send.lock().unwrap();
        if send.shutdown {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let room = SEND_BUFFER.saturating_sub(send.data.len());
        if room == 0 {
            send.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = room.min(buf.len());
        send.data.extend(&buf[..n]);
        drop(send);
        self.shared.wake.notify_one();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.shared.send.lock().unwrap().shutdown = true;
        self.shared.wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

// ---- the socket-wide part ---------------------------------------------------

type Key = (SocketAddr, u16);

struct Inner {
    /// Connections by the peer's address and the id its packets carry.
    conns: Mutex<HashMap<Key, mpsc::Sender<Vec<u8>>>>,
    incoming: mpsc::Sender<(UtpStream, SocketAddr)>,
    accepting: AtomicBool,
    /// Turn connections away without a word, rather than with a reset.
    silent: AtomicBool,
    /// Per-mille of outgoing packets to lose, to test recovery.
    #[cfg(test)]
    loss: std::sync::atomic::AtomicU32,
}

#[derive(Clone)]
pub(crate) struct Utp {
    inner: Arc<Inner>,
    v4: Option<Arc<UdpSocket>>,
    v6: Option<Arc<UdpSocket>>,
}

impl Utp {
    /// µTP over the given sockets. Incoming connections arrive on the
    /// returned channel while [`set_accepting`](Self::set_accepting) is on.
    pub fn new(v4: Option<Arc<UdpSocket>>, v6: Option<Arc<UdpSocket>>) -> (Utp, mpsc::Receiver<(UtpStream, SocketAddr)>) {
        let (incoming, accepted) = mpsc::channel(64);
        let inner = Inner {
            conns: Mutex::new(HashMap::new()),
            incoming,
            accepting: AtomicBool::new(true),
            silent: AtomicBool::new(false),
            #[cfg(test)]
            loss: std::sync::atomic::AtomicU32::new(0),
        };
        (Utp { inner: Arc::new(inner), v4, v6 }, accepted)
    }

    pub fn set_accepting(&self, on: bool) {
        self.inner.accepting.store(on, Ordering::Relaxed);
    }

    /// While not accepting, say nothing at all to those who try. Otherwise
    /// they are told no, which lets them move on to TCP at once.
    pub fn set_silent(&self, on: bool) {
        self.inner.silent.store(on, Ordering::Relaxed);
    }

    /// A datagram that is not the DHT's arrived on `sock`.
    pub fn on_packet(&self, sock: &Arc<UdpSocket>, data: &[u8], addr: SocketAddr) {
        let Some((h, _, _)) = parse(data) else { return };
        let mut conns = self.inner.conns.lock().unwrap();
        // A repeated SYN belongs to the connection the first one made.
        let key = if h.kind == ST_SYN { (addr, h.conn_id.wrapping_add(1)) } else { (addr, h.conn_id) };
        if let Some(conn) = conns.get(&key) {
            match conn.try_send(data.to_vec()) {
                Err(mpsc::error::TrySendError::Closed(_)) => drop(conns.remove(&key)),
                // A full queue drops the packet, as the network might have.
                _ => {}
            }
            return;
        }
        if h.kind == ST_SYN {
            if !self.inner.accepting.load(Ordering::Relaxed) || conns.len() >= MAX_CONNECTIONS {
                if !self.inner.silent.load(Ordering::Relaxed) {
                    // The id on a SYN is the one its sender listens on.
                    let reset = Header { kind: ST_RESET, conn_id: h.conn_id, timestamp: now_micros(), timestamp_diff: 0, wnd: 0, seq: 0, ack: h.seq };
                    let _ = sock.try_send_to(&encode(&reset, None, &[]), addr);
                }
                return;
            }
            let (tx, rx) = mpsc::channel(QUEUE);
            conns.insert(key, tx);
            drop(conns);
            let (conn, stream) = Conn::new(self.inner.clone(), sock.clone(), addr, key.1, h.conn_id);
            // The peer's SYN is its packet number one.
            let conn = Conn { ack_nr: h.seq, state: State::Connected, reply_micro: now_micros().wrapping_sub(h.timestamp), ..conn };
            if self.inner.incoming.try_send((stream, addr)).is_ok() {
                tokio::spawn(conn.run(rx, None));
            } else {
                self.inner.conns.lock().unwrap().remove(&key);
            }
        } else if h.kind != ST_RESET {
            // Nothing here by that name: say so, and the peer can stop.
            let reset = Header { kind: ST_RESET, conn_id: h.conn_id, timestamp: now_micros(), timestamp_diff: 0, wnd: 0, seq: 0, ack: h.seq };
            let _ = sock.try_send_to(&encode(&reset, None, &[]), addr);
        }
    }

    /// Open a connection to `addr`. Fails after a few seconds if nothing
    /// answers.
    pub async fn connect(&self, addr: SocketAddr) -> io::Result<UtpStream> {
        let sock = if addr.is_ipv6() { &self.v6 } else { &self.v4 };
        let sock = sock.clone().ok_or(io::ErrorKind::AddrNotAvailable)?;
        let (tx, rx) = mpsc::channel(QUEUE);
        let recv_id = {
            let mut conns = self.inner.conns.lock().unwrap();
            if conns.len() >= MAX_CONNECTIONS {
                return Err(io::Error::other("too many µTP connections"));
            }
            let mut id = fastrand::u16(..);
            while conns.contains_key(&(addr, id)) {
                id = id.wrapping_add(2);
            }
            conns.insert((addr, id), tx);
            id
        };
        let (conn, stream) = Conn::new(self.inner.clone(), sock, addr, recv_id, recv_id.wrapping_add(1));
        let (done, connected) = oneshot::channel();
        tokio::spawn(conn.run(rx, Some(done)));
        match connected.await {
            Ok(Ok(())) => Ok(stream),
            Ok(Err(kind)) => Err(kind.into()),
            Err(_) => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }

    /// Connections open right now.
    #[cfg(test)]
    fn connections(&self) -> usize {
        self.inner.conns.lock().unwrap().len()
    }
}

// ---- one connection ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    SynSent,
    Connected,
    Closed,
}

struct Sent {
    seq: u16,
    kind: u8,
    payload: Vec<u8>,
    sent_at: Instant,
    /// Sent more than once, so its round trip says nothing.
    resent: bool,
    /// Packets after it that the peer reported having: three, and it is lost.
    passed: u8,
    resend: bool,
}

struct Conn {
    net: Weak<Inner>,
    sock: Arc<UdpSocket>,
    addr: SocketAddr,
    /// The id on packets we receive, and the one on packets we send.
    recv_id: u16,
    send_id: u16,
    shared: Arc<Shared>,
    state: State,
    /// Sequence number of the next new packet.
    seq_nr: u16,
    /// Last packet received in order.
    ack_nr: u16,
    unacked: VecDeque<Sent>,
    in_flight: usize,
    cwnd: f64,
    slow_start: bool,
    peer_wnd: usize,
    rtt: Option<(f64, f64)>,
    rto: Duration,
    timeouts: u32,
    /// The delay of the peer's last packet, echoed back to it.
    reply_micro: u32,
    /// Lowest delay seen in this and the previous two minutes: the part of
    /// the measured delay that is clock offset and wire, not queue.
    base_delay: VecDeque<u32>,
    base_since: Instant,
    last_ack: u16,
    dup_acks: u8,
    /// Packets that arrived ahead of a gap; `None` marks the peer's FIN.
    reorder: HashMap<u16, Option<Vec<u8>>>,
    need_ack: bool,
    /// The peer reported a loss that the window has not yet paid for.
    lost: bool,
    advertised: usize,
    fin_sent: bool,
    orphaned: Option<Instant>,
}

impl Conn {
    fn new(net: Arc<Inner>, sock: Arc<UdpSocket>, addr: SocketAddr, recv_id: u16, send_id: u16) -> (Conn, UtpStream) {
        let shared = Arc::new(Shared {
            recv: Mutex::default(),
            send: Mutex::default(),
            error: Mutex::new(None),
            handles: AtomicUsize::new(1),
            wake: Notify::new(),
        });
        let conn = Conn {
            net: Arc::downgrade(&net),
            sock,
            addr,
            recv_id,
            send_id,
            shared: shared.clone(),
            state: State::SynSent,
            seq_nr: fastrand::u16(..),
            ack_nr: 0,
            unacked: VecDeque::new(),
            in_flight: 0,
            cwnd: MIN_CWND * 2.0,
            slow_start: true,
            peer_wnd: RECV_BUFFER,
            rtt: None,
            rto: Duration::from_secs(1),
            timeouts: 0,
            reply_micro: 0,
            base_delay: VecDeque::new(),
            base_since: Instant::now(),
            last_ack: 0,
            dup_acks: 0,
            reorder: HashMap::new(),
            need_ack: false,
            lost: false,
            advertised: RECV_BUFFER,
            fin_sent: false,
            orphaned: None,
        };
        (conn, UtpStream { shared })
    }

    async fn run(mut self, mut packets: mpsc::Receiver<Vec<u8>>, mut connected: Option<oneshot::Sender<Result<(), io::ErrorKind>>>) {
        if connected.is_some() {
            // The SYN is packet number one and names the id we listen on.
            self.seq_nr = 1;
            self.transmit(ST_SYN, &[]);
        } else {
            self.send_state();
        }
        while self.state != State::Closed {
            let deadline = self.deadline();
            tokio::select! {
                packet = packets.recv() => {
                    let Some(packet) = packet else { break };
                    self.on_packet(&packet);
                    // Take what else has arrived, and answer it all at once.
                    while let Ok(packet) = packets.try_recv() {
                        self.on_packet(&packet);
                    }
                }
                _ = self.shared.wake.notified() => {}
                _ = tokio::time::sleep_until(deadline) => self.on_timeout(),
            }
            if self.state == State::Connected {
                if let Some(done) = connected.take() {
                    let _ = done.send(Ok(()));
                }
                self.pump();
            }
        }
        // Whoever still waits on the stream learns that it is over.
        let error = *self.shared.error.lock().unwrap();
        if error != Some(io::ErrorKind::ConnectionReset) && (error.is_some() || !self.fin_sent || !self.unacked.is_empty()) {
            // Not a clean end: the peer should not be left waiting.
            let seq = self.seq_nr;
            self.send_raw(ST_RESET, seq, None, &[]);
        }
        if let Some(done) = connected.take() {
            let _ = done.send(Err(error.unwrap_or(io::ErrorKind::ConnectionAborted)));
        }
        if let Some(net) = self.net.upgrade() {
            net.conns.lock().unwrap().remove(&(self.addr, self.recv_id));
        }
        let mut recv = self.shared.recv.lock().unwrap();
        if error.is_none() {
            recv.eof = true;
        }
        let wakers = [recv.waker.take(), self.shared.send.lock().unwrap().waker.take()];
        drop(recv);
        if self.shared.error.lock().unwrap().is_none() {
            // Writers get an error rather than a silent drop of their data.
            *self.shared.error.lock().unwrap() = Some(io::ErrorKind::BrokenPipe);
        }
        wakers.into_iter().flatten().for_each(Waker::wake);
    }

    fn fail(&mut self, kind: io::ErrorKind) {
        self.shared.error.lock().unwrap().get_or_insert(kind);
        self.state = State::Closed;
    }

    /// When to wake up if nothing else happens.
    fn deadline(&self) -> Instant {
        let resend = self.unacked.front().map(|p| p.sent_at + self.rto);
        // A stream nobody holds gets a moment to finish, not for ever.
        let orphan = self.orphaned.map(|at| at + Duration::from_secs(8));
        [resend, orphan].into_iter().flatten().min().unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
    }

    fn window(&self) -> usize {
        RECV_BUFFER.saturating_sub(self.shared.recv.lock().unwrap().data.len())
    }

    fn send_raw(&mut self, kind: u8, seq: u16, sack: Option<&[u8]>, payload: &[u8]) {
        self.advertised = self.window();
        let header = Header {
            kind,
            conn_id: if kind == ST_SYN { self.recv_id } else { self.send_id },
            timestamp: now_micros(),
            timestamp_diff: self.reply_micro,
            wnd: self.advertised as u32,
            seq,
            ack: self.ack_nr,
        };
        #[cfg(test)]
        if let Some(net) = self.net.upgrade() {
            if fastrand::u32(0..1000) < net.loss.load(Ordering::Relaxed) {
                return;
            }
        }
        // A full socket buffer loses the packet; it is sent again like any
        // other that goes missing.
        let _ = self.sock.try_send_to(&encode(&header, sack, payload), self.addr);
    }

    /// Send a new packet that the peer must acknowledge.
    fn transmit(&mut self, kind: u8, payload: &[u8]) {
        let seq = self.seq_nr;
        self.seq_nr = seq.wrapping_add(1);
        self.send_raw(kind, seq, None, payload);
        self.in_flight += payload.len();
        self.unacked.push_back(Sent { seq, kind, payload: payload.to_vec(), sent_at: Instant::now(), resent: false, passed: 0, resend: false });
    }

    fn retransmit(&mut self, index: usize) {
        let Some(p) = self.unacked.get_mut(index) else { return };
        (p.resent, p.resend, p.passed, p.sent_at) = (true, false, 0, Instant::now());
        let (kind, seq, payload) = (p.kind, p.seq, std::mem::take(&mut p.payload));
        self.send_raw(kind, seq, None, &payload);
        self.unacked[index].payload = payload;
    }

    /// Acknowledge what has arrived; with a gap, say what lies beyond it.
    fn send_state(&mut self) {
        self.need_ack = false;
        let mut sack = Vec::new();
        if !self.reorder.is_empty() {
            let far = self.reorder.keys().map(|seq| seq.wrapping_sub(self.ack_nr)).max().unwrap_or(0) as usize;
            // Bit 0 is the packet two past the last one in order.
            sack = vec![0u8; (far.saturating_sub(2) / 8 + 1).div_ceil(4) * 4];
            for seq in self.reorder.keys() {
                let bit = seq.wrapping_sub(self.ack_nr).wrapping_sub(2) as usize;
                if let Some(byte) = sack.get_mut(bit / 8) {
                    *byte |= 1 << (bit % 8);
                }
            }
        }
        let seq = self.seq_nr;
        self.send_raw(ST_STATE, seq, (!sack.is_empty()).then_some(&sack[..]), &[]);
    }

    fn on_timeout(&mut self) {
        let now = Instant::now();
        if self.orphaned.is_some_and(|at| now >= at + Duration::from_secs(8)) {
            self.state = State::Closed;
            return;
        }
        if !self.unacked.front().is_some_and(|p| now >= p.sent_at + self.rto) {
            return;
        }
        // A peer whose window is shut is alive and merely busy: what is
        // out is a probe, repeated at an even pace until there is room.
        if self.state == State::Connected && self.peer_wnd < PAYLOAD {
            return self.retransmit(0);
        }
        self.timeouts += 1;
        let limit = if self.state == State::SynSent { SYN_TRIES } else { MAX_TIMEOUTS };
        if self.timeouts >= limit {
            return self.fail(io::ErrorKind::TimedOut);
        }
        // Whatever was in flight is presumed lost: start small again.
        self.rto = (self.rto * 2).min(MAX_RTO);
        self.cwnd = MIN_CWND;
        self.slow_start = true;
        self.dup_acks = 0;
        // The rest follows as the window allows, each ack letting more out.
        self.unacked.iter_mut().skip(1).for_each(|p| p.resend = true);
        self.retransmit(0);
    }

    fn on_packet(&mut self, data: &[u8]) {
        let Some((h, sack, payload)) = parse(data) else { return };
        if h.kind == ST_RESET {
            return self.fail(io::ErrorKind::ConnectionReset);
        }
        self.reply_micro = now_micros().wrapping_sub(h.timestamp);
        let was_shut = self.peer_wnd < PAYLOAD;
        self.peer_wnd = h.wnd as usize;

        match (self.state, h.kind) {
            (State::SynSent, ST_STATE) => {
                // Their first data packet will carry this number.
                self.ack_nr = h.seq.wrapping_sub(1);
                self.state = State::Connected;
            }
            (State::SynSent, _) => return,
            // Our answer to their SYN got lost: answer again.
            (_, ST_SYN) => return self.send_state(),
            _ => {}
        }
        self.on_ack(&h, sack, payload.is_empty());
        // The peer has room again, and dropped the probe when it had none.
        if was_shut && self.peer_wnd >= PAYLOAD && !self.unacked.is_empty() {
            self.retransmit(0);
        }

        if h.kind == ST_DATA || h.kind == ST_FIN {
            self.need_ack = true;
            let ahead = h.seq.wrapping_sub(self.ack_nr);
            if ahead == 1 {
                if !self.deliver(h.kind, payload) {
                    return;
                }
                self.ack_nr = h.seq;
                self.drain_reorder();
            } else if (2..=REORDER_LIMIT).contains(&ahead) && self.reorder.len() < REORDER_LIMIT as usize {
                self.reorder.entry(h.seq).or_insert_with(|| (h.kind == ST_DATA).then(|| payload.to_vec()));
            }
            // Anything else is a duplicate; the ack tells the peer so.
        }
    }

    /// Deliver what was held back behind a gap that has now closed. The
    /// peer was told it arrived and will not send it again, so whatever the
    /// application has no room for yet stays here until it does.
    fn drain_reorder(&mut self) {
        while let Some(next) = self.reorder.remove(&self.ack_nr.wrapping_add(1)) {
            let (kind, payload) = next.map_or((ST_FIN, Vec::new()), |p| (ST_DATA, p));
            if !self.deliver(kind, &payload) {
                self.reorder.insert(self.ack_nr.wrapping_add(1), (kind == ST_DATA).then_some(payload));
                break;
            }
            self.ack_nr = self.ack_nr.wrapping_add(1);
            self.need_ack = true;
        }
    }

    /// Hand in-order data to the application. False if it has no room, in
    /// which case the packet is treated as not received.
    fn deliver(&mut self, kind: u8, payload: &[u8]) -> bool {
        let mut recv = self.shared.recv.lock().unwrap();
        if kind == ST_FIN {
            recv.eof = true;
        } else {
            if recv.data.len() + payload.len() > RECV_BUFFER {
                return false;
            }
            recv.data.extend(payload);
        }
        if let Some(waker) = recv.waker.take() {
            waker.wake();
        }
        true
    }

    fn on_ack(&mut self, h: &Header, sack: Option<&[u8]>, bare: bool) {
        let now = Instant::now();
        let mut acked = 0usize;
        let mut sample = None;
        while self.unacked.front().is_some_and(|p| seq_le(p.seq, h.ack)) {
            let p = self.unacked.pop_front().unwrap();
            acked += p.payload.len();
            if !p.resent {
                sample = Some(now.duration_since(p.sent_at));
            }
        }
        if let Some(bits) = sack {
            // Packets the peer holds beyond the gap need no resending, and
            // those it has passed by three are lost.
            let mut beyond = 0u8;
            for i in (0..self.unacked.len()).rev() {
                let bit = self.unacked[i].seq.wrapping_sub(h.ack).wrapping_sub(2) as usize;
                if bits.get(bit / 8).is_some_and(|b| b & 1 << (bit % 8) != 0) {
                    let p = self.unacked.remove(i).unwrap();
                    acked += p.payload.len();
                    beyond = beyond.saturating_add(1);
                } else {
                    let p = &mut self.unacked[i];
                    p.passed = p.passed.max(beyond);
                    if p.passed >= 3 && !p.resent && !p.resend {
                        p.resend = true;
                        self.lost = true;
                    }
                }
            }
        }
        self.in_flight = self.unacked.iter().map(|p| p.payload.len()).sum();

        if acked > 0 || h.ack != self.last_ack {
            self.dup_acks = 0;
            self.timeouts = 0;
        } else if bare && h.kind == ST_STATE && !self.unacked.is_empty() {
            self.dup_acks += 1;
            if self.dup_acks == 3 {
                self.unacked[0].resend = !self.unacked[0].resent || self.unacked[0].sent_at.elapsed() > self.rto / 2;
                self.lost |= self.unacked[0].resend;
            }
        }
        self.last_ack = h.ack;

        if let Some(sample) = sample {
            let ms = sample.as_secs_f64() * 1000.0;
            let (rtt, var) = match self.rtt {
                None => (ms, ms / 2.0),
                Some((rtt, var)) => (rtt + (ms - rtt) / 8.0, var + ((ms - rtt).abs() - var) / 4.0),
            };
            self.rtt = Some((rtt, var));
        }
        if let Some((rtt, var)) = self.rtt.filter(|_| acked > 0) {
            // Progress also ends whatever backing off a timeout began.
            self.rto = Duration::from_secs_f64((rtt + 4.0 * var) / 1000.0).clamp(MIN_RTO, MAX_RTO);
        }
        if acked > 0 {
            // A stream nobody holds lives on for as long as it gets somewhere.
            if let Some(at) = &mut self.orphaned {
                *at = now;
            }
            self.grow(acked, h.timestamp_diff);
        }
    }

    /// LEDBAT: grow the window while our packets queue for less than the
    /// target, shrink it when they queue for more.
    fn grow(&mut self, acked: usize, delay: u32) {
        let before = |a: u32, b: u32| (a.wrapping_sub(b) as i32) < 0;
        if self.base_since.elapsed() > Duration::from_secs(60) || self.base_delay.is_empty() {
            self.base_since = Instant::now();
            self.base_delay.push_back(delay);
            if self.base_delay.len() > 3 {
                self.base_delay.pop_front();
            }
        }
        if let Some(current) = self.base_delay.back_mut().filter(|c| before(delay, **c)) {
            *current = delay;
        }
        let base = self.base_delay.iter().copied().reduce(|a, b| if before(b, a) { b } else { a }).unwrap_or(delay);
        let queued = delay.wrapping_sub(base) as f64;
        let off_target = (TARGET_DELAY - queued) / TARGET_DELAY;
        if self.slow_start {
            self.cwnd += acked as f64;
            if queued > TARGET_DELAY * 0.9 {
                self.slow_start = false;
            }
        } else {
            self.cwnd += GAIN_PER_RTT * off_target * acked as f64 / self.cwnd;
        }
        self.cwnd = self.cwnd.clamp(MIN_CWND, MAX_CWND);
    }

    /// Everything that may be due after an event: resends, new data, the
    /// closing packet, acknowledgements.
    fn pump(&mut self) {
        // The application may have made room since the last attempt.
        self.drain_reorder();
        if std::mem::take(&mut self.lost) {
            // A loss the peer told us about: halve, once per event.
            self.cwnd = (self.cwnd / 2.0).max(MIN_CWND);
            self.slow_start = false;
        }
        // Resend what is known lost, a window's worth at a time.
        let mut budget = self.cwnd as usize;
        for i in 0..self.unacked.len() {
            if self.unacked[i].resend {
                let len = self.unacked[i].payload.len();
                self.retransmit(i);
                if budget <= len {
                    break;
                }
                budget -= len;
            }
        }

        // The peer can always be sent one packet, which also probes a
        // window it has closed.
        let window = (self.cwnd as usize).min(self.peer_wnd.max(PAYLOAD));
        let mut chunk = Vec::with_capacity(PAYLOAD);
        let mut shutdown = false;
        while !self.fin_sent && (self.in_flight + PAYLOAD <= window || self.in_flight == 0) {
            chunk.clear();
            {
                let mut send = self.shared.send.lock().unwrap();
                let n = send.data.len().min(PAYLOAD);
                chunk.extend(send.data.drain(..n));
                shutdown = send.shutdown && send.data.is_empty();
                if send.data.len() < SEND_BUFFER / 2 {
                    if let Some(waker) = send.waker.take() {
                        waker.wake();
                    }
                }
            }
            if chunk.is_empty() {
                break;
            }
            self.transmit(ST_DATA, &chunk);
        }
        if shutdown && !self.fin_sent {
            self.fin_sent = true;
            self.transmit(ST_FIN, &[]);
        }

        if self.shared.handles.load(Ordering::Relaxed) == 0 {
            self.orphaned.get_or_insert_with(Instant::now);
            if self.fin_sent && self.unacked.is_empty() {
                self.state = State::Closed;
            }
        }
        // Tell the peer when a window that was shut has opened again.
        if self.need_ack || (self.advertised < PAYLOAD && self.window() >= RECV_BUFFER / 2) {
            self.send_state();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A µTP endpoint on a loopback socket of its own.
    async fn endpoint() -> (Utp, mpsc::Receiver<(UtpStream, SocketAddr)>, SocketAddr) {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = sock.local_addr().unwrap();
        let (utp, accepted) = Utp::new(Some(sock.clone()), None);
        let reader = utp.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                // Windows reports a peer's closed port as an error here.
                match sock.recv_from(&mut buf).await {
                    Ok((n, from)) => reader.on_packet(&sock, &buf[..n], from),
                    Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
                }
            }
        });
        (utp, accepted, addr)
    }

    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut rng = fastrand::Rng::with_seed(seed);
        (0..len).map(|_| rng.u8(..)).collect()
    }

    #[test]
    fn packets_round_trip() {
        let h = Header { kind: ST_DATA, conn_id: 0xBEEF, timestamp: 1, timestamp_diff: 2, wnd: 3, seq: 0xFFFF, ack: 7 };
        let bytes = encode(&h, Some(&[0b101, 0, 0, 0]), b"payload");
        assert_eq!(bytes.len(), HEADER + 6 + 7);
        assert_eq!(parse(&bytes), Some((h, Some(&[0b101u8, 0, 0, 0][..]), &b"payload"[..])));
        assert_eq!(parse(&encode(&h, None, &[])), Some((h, None, &[][..])));
        // Wrong version, unknown type, truncated header or extension.
        assert!(parse(&[0x02; 20]).is_none() && parse(&[0x51; 20]).is_none() && parse(&bytes[..19]).is_none());
        assert!(parse(&bytes[..HEADER + 3]).is_none());
        assert!(seq_le(5, 5) && seq_le(0xFFFF, 2) && !seq_le(2, 0xFFFF) && seq_le(1, 0x8000) && !seq_le(0, 0x8000));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transfers_both_ways() {
        let (a, _, _) = endpoint().await;
        let (b, mut b_accepted, b_addr) = endpoint().await;
        let (up, down) = (noise(3_000_000, 1), noise(1_500_000, 2));

        let (up2, down2) = (up.clone(), down.clone());
        let server = tokio::spawn(async move {
            let (stream, _) = b_accepted.recv().await.unwrap();
            let (mut rd, mut wr) = (stream.clone(), stream);
            let writer = tokio::spawn(async move {
                wr.write_all(&down2).await.unwrap();
                wr.shutdown().await.unwrap();
            });
            let mut got = Vec::new();
            rd.read_to_end(&mut got).await.unwrap();
            writer.await.unwrap();
            assert!(got == up2, "the upload arrived intact");
        });

        let stream = a.connect(b_addr).await.unwrap();
        let (mut rd, mut wr) = (stream.clone(), stream);
        let writer = tokio::spawn(async move {
            wr.write_all(&up).await.unwrap();
            wr.shutdown().await.unwrap();
        });
        let mut got = Vec::new();
        rd.read_to_end(&mut got).await.unwrap();
        assert!(got == down, "the download arrived intact");
        writer.await.unwrap();
        server.await.unwrap();
        drop(rd);

        // Both ends forget the connection once it is closed.
        for _ in 0..100 {
            if a.connections() + b.connections() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("connections linger: {} and {}", a.connections(), b.connections());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovers_from_loss() {
        let (a, _, _) = endpoint().await;
        let (b, mut b_accepted, b_addr) = endpoint().await;
        let data = noise(400_000, 3);
        let expect = data.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = b_accepted.recv().await.unwrap();
            let mut got = Vec::new();
            stream.read_to_end(&mut got).await.unwrap();
            assert!(got == expect, "{} of {} bytes", got.len(), expect.len());
            stream.write_all(b"got it").await.unwrap();
            stream.shutdown().await.unwrap();
            // Stay until the reply is through.
            let _ = stream.read(&mut [0u8; 1]).await;
        });
        let mut stream = a.connect(b_addr).await.unwrap();
        // One packet in twelve disappears, in both directions.
        a.inner.loss.store(80, Ordering::Relaxed);
        b.inner.loss.store(80, Ordering::Relaxed);
        stream.write_all(&data).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"got it");
        drop(stream);
        server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_reader_holds_the_sender_back() {
        let (a, _, _) = endpoint().await;
        let (_b, mut b_accepted, b_addr) = endpoint().await;
        let data = noise(RECV_BUFFER * 3, 4);
        let expect = data.clone();
        let mut out = a.connect(b_addr).await.unwrap();
        let (mut stream, _) = b_accepted.recv().await.unwrap();
        let writer = tokio::spawn(async move {
            out.write_all(&data).await.unwrap();
            out.shutdown().await.unwrap();
            out
        });
        // Nobody reads: the sender stalls with the receiver's buffer full,
        // rather than the data piling up without bound.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!writer.is_finished());
        assert!(stream.shared.recv.lock().unwrap().data.len() <= RECV_BUFFER);
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        assert!(got == expect);
        drop(writer.await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failures() {
        let (a, _, a_addr) = endpoint().await;
        // Nobody there.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let started = Instant::now();
        let e = a.connect(silent.local_addr().unwrap()).await.err().unwrap();
        assert!(matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::ConnectionReset), "{e:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
        // The connection's own task takes it off the list a moment after the
        // caller has been told.
        for _ in 0..100 {
            if a.connections() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(a.connections(), 0);

        // An endpoint that takes no connections turns the request down,
        // or, told to keep quiet, ignores it.
        let (b, mut b_accepted, b_addr) = endpoint().await;
        b.set_accepting(false);
        b.set_silent(true);
        let syn = Header { kind: ST_SYN, conn_id: 7, timestamp: 0, timestamp_diff: 0, wnd: 1000, seq: 1, ack: 0 };
        silent.send_to(&encode(&syn, None, &[]), b_addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        b.set_silent(false);
        silent.send_to(&encode(&Header { conn_id: 8, ..syn }, None, &[]), b_addr).await.unwrap();
        let mut buf = [0u8; 64];
        loop {
            let (n, _) = tokio::time::timeout(Duration::from_secs(5), silent.recv_from(&mut buf)).await.unwrap().unwrap();
            let (h, _, _) = parse(&buf[..n]).unwrap();
            assert_ne!(h.conn_id, 7, "the first request went unanswered");
            if h.conn_id == 8 {
                assert_eq!((h.kind, h.ack), (ST_RESET, 1));
                break;
            }
        }
        assert!(b_accepted.try_recv().is_err());
        assert_eq!(b.connections(), 0);
        // An attempt to connect fails at once, not after a wait.
        let started = Instant::now();
        assert_eq!(a.connect(b_addr).await.err().unwrap().kind(), io::ErrorKind::ConnectionReset);
        assert!(started.elapsed() < Duration::from_secs(1));

        // A packet for a connection that does not exist is answered with a reset.
        let stray = Header { kind: ST_DATA, conn_id: 99, timestamp: 0, timestamp_diff: 0, wnd: 0, seq: 5, ack: 0 };
        silent.send_to(&encode(&stray, None, b"x"), a_addr).await.unwrap();
        let mut buf = [0u8; 64];
        // What the failed attempt above sent is still queued on this socket.
        let h = loop {
            let (n, _) = tokio::time::timeout(Duration::from_secs(5), silent.recv_from(&mut buf)).await.unwrap().unwrap();
            let (h, _, _) = parse(&buf[..n]).unwrap();
if h.conn_id == 99 { break h; }
        };
        assert_eq!((h.kind, h.conn_id), (ST_RESET, 99));

        // A reset ends an open connection with an error.
        b.set_accepting(true);
        let mut stream = a.connect(b_addr).await.unwrap();
        let (other, _) = b_accepted.recv().await.unwrap();
        let recv_id = *a.inner.conns.lock().unwrap().keys().next().map(|(_, id)| id).unwrap();
        let reset = Header { kind: ST_RESET, conn_id: recv_id, timestamp: 0, timestamp_diff: 0, wnd: 0, seq: 0, ack: 0 };
        a.inner.conns.lock().unwrap().values().next().unwrap().try_send(encode(&reset, None, &[])).unwrap();
        let e = stream.read(&mut [0u8; 8]).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        drop(other);
    }
}
