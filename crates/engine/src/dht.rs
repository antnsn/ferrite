//! Mainline DHT node (BEP 5), on IPv4 and IPv6 (BEP 32).
//!
//! The two address families are separate networks with a routing table
//! each. One actor task per family owns its UDP socket, table and
//! in-flight lookups; the rest of the engine talks to both through [`Dht`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ferrite_bencode::Value;
use sha1::{Digest, Sha1};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

type Id = [u8; 20];

/// Bucket size and lookup breadth.
const K: usize = 8;
/// Concurrent queries per lookup.
const ALPHA: usize = 4;
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LOOKUP_NODES: usize = 128;
const TOKEN_ROTATION: Duration = Duration::from_secs(300);
const PEER_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_STORED_TORRENTS: usize = 4096;
const MAX_PEERS_PER_TORRENT: usize = 200;
const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const SAVE_INTERVAL: Duration = Duration::from_secs(600);

pub const DEFAULT_BOOTSTRAP: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
    "dht.libtorrent.org:25401",
];

enum Cmd {
    /// Ping an address; it joins the routing table if it answers.
    AddNode(SocketAddr),
    Bootstrap(Vec<SocketAddr>),
    GetPeers { info_hash: Id, announce_port: Option<u16>, reply: mpsc::UnboundedSender<Vec<SocketAddr>> },
    Shutdown,
}

#[derive(Clone)]
pub(crate) struct Dht {
    nets: Vec<Net>,
}

/// The node on one address family.
#[derive(Clone)]
struct Net {
    v6: bool,
    tx: mpsc::UnboundedSender<Cmd>,
    nodes: Arc<AtomicUsize>,
    quiet: Arc<std::sync::atomic::AtomicBool>,
}

impl Dht {
    /// Start the node on already bound sockets, one per address family
    /// that is available. Must be called inside the runtime.
    pub fn start(
        v4: Option<std::net::UdpSocket>,
        v6: Option<std::net::UdpSocket>,
        bootstrap: Vec<String>,
        state_dir: Option<PathBuf>,
    ) -> Option<Dht> {
        // Literal addresses are usable immediately; host names resolve in the background.
        let (literal, named): (Vec<_>, Vec<_>) =
            bootstrap.into_iter().partition(|s| s.parse::<SocketAddr>().is_ok());
        let literal: Vec<SocketAddr> = literal.iter().filter_map(|s| s.parse().ok()).collect();

        let mut nets = Vec::new();
        for (sock, v6) in [(v4, false), (v6, true)] {
            let Some(sock) = sock else { continue };
            if sock.set_nonblocking(true).is_err() {
                continue;
            }
            let Ok(sock) = UdpSocket::from_std(sock) else { continue };
            let (tx, rx) = mpsc::unbounded_channel();
            let nodes = Arc::new(AtomicUsize::new(0));
            let state_path = state_dir.as_ref().map(|d| d.join(if v6 { "dht6.dat" } else { "dht.dat" }));
            let mut actor = Actor::new(sock, v6, nodes.clone(), state_path);
            actor.bootstrap = literal.iter().copied().filter(|a| a.is_ipv6() == v6).collect();
            let quiet = actor.quiet.clone();
            tokio::spawn(actor.run(rx));
            nets.push(Net { v6, tx, nodes, quiet });
        }
        if nets.is_empty() {
            return None;
        }
        if !named.is_empty() {
            let nets = nets.clone();
            tokio::spawn(async move {
                let mut addrs = Vec::new();
                for host in named {
                    if let Ok(found) = tokio::net::lookup_host(host).await {
                        addrs.extend(found);
                    }
                }
                for net in nets {
                    let family = addrs.iter().copied().filter(|a| a.is_ipv6() == net.v6).take(8).collect();
                    let _ = net.tx.send(Cmd::Bootstrap(family));
                }
            });
        }
        Some(Dht { nets })
    }

    pub fn add_node(&self, addr: SocketAddr) {
        let addr = plain(addr);
        for net in self.nets.iter().filter(|n| n.v6 == addr.is_ipv6()) {
            let _ = net.tx.send(Cmd::AddNode(addr));
        }
    }

    /// Look up peers for `info_hash`; batches arrive on the returned channel,
    /// which closes when the lookup ends. With `announce_port`, we are also
    /// registered as a peer on the closest nodes.
    pub fn get_peers(&self, info_hash: Id, announce_port: Option<u16>) -> mpsc::UnboundedReceiver<Vec<SocketAddr>> {
        // Both families feed the one channel; it closes when both are done.
        let (reply, rx) = mpsc::unbounded_channel();
        for net in &self.nets {
            let _ = net.tx.send(Cmd::GetPeers { info_hash, announce_port, reply: reply.clone() });
        }
        rx
    }

    /// While quiet the node sends nothing at all: no queries and no
    /// answers. For when traffic must not bypass a proxy.
    pub fn set_quiet(&self, quiet: bool) {
        for net in &self.nets {
            net.quiet.store(quiet, Ordering::Relaxed);
        }
    }

    /// Nodes currently in the routing tables, both families together.
    pub fn node_count(&self) -> usize {
        self.nets.iter().map(|n| n.nodes.load(Ordering::Relaxed)).sum()
    }

    /// Nodes in the IPv6 routing table; `None` without IPv6.
    pub fn node_count_v6(&self) -> Option<usize> {
        self.nets.iter().find(|n| n.v6).map(|n| n.nodes.load(Ordering::Relaxed))
    }

    pub fn shutdown(&self) {
        for net in &self.nets {
            let _ = net.tx.send(Cmd::Shutdown);
        }
    }
}

fn xor(a: &Id, b: &Id) -> Id {
    std::array::from_fn(|i| a[i] ^ b[i])
}

fn random_id() -> Id {
    std::array::from_fn(|_| fastrand::u8(..))
}

/// An IPv4 address wrapped in IPv6 is that IPv4 address.
fn plain(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(addr, |v4| SocketAddr::new(v4.into(), addr.port())),
        IpAddr::V4(_) => addr,
    }
}

/// Address and port as they travel in messages: 6 bytes for IPv4, 18 for IPv6.
fn compact_addr(addr: &SocketAddr, out: &mut Vec<u8>) {
    match addr.ip() {
        IpAddr::V4(ip) => out.extend_from_slice(&ip.octets()),
        IpAddr::V6(ip) => out.extend_from_slice(&ip.octets()),
    }
    out.extend_from_slice(&addr.port().to_be_bytes());
}

fn parse_compact_addr(b: &[u8]) -> Option<SocketAddr> {
    let (ip, port) = b.split_at(b.len().checked_sub(2)?);
    let ip: IpAddr = match ip.len() {
        4 => Ipv4Addr::from(<[u8; 4]>::try_from(ip).ok()?).into(),
        16 => Ipv6Addr::from(<[u8; 16]>::try_from(ip).ok()?).into(),
        _ => return None,
    };
    Some(SocketAddr::new(ip, u16::from_be_bytes([port[0], port[1]])))
}

fn compact_node(id: &Id, addr: &SocketAddr, out: &mut Vec<u8>) {
    out.extend_from_slice(id);
    compact_addr(addr, out);
}

/// Nodes as in a `nodes` (IPv4, 26 bytes each) or `nodes6` (38 bytes) value.
fn parse_compact_nodes(b: &[u8], v6: bool) -> impl Iterator<Item = (Id, SocketAddr)> + '_ {
    b.chunks_exact(if v6 { 38 } else { 26 }).filter_map(|c| {
        let id: Id = c[..20].try_into().unwrap();
        Some((id, parse_compact_addr(&c[20..])?))
    })
}

fn usable(addr: &SocketAddr) -> bool {
    addr.port() != 0 && !addr.ip().is_unspecified()
}

struct Node {
    id: Id,
    addr: SocketAddr,
    fails: u8,
}

#[derive(PartialEq, Clone, Copy)]
enum Probe {
    New,
    Sent,
    Answered,
    Failed,
}

struct LookupNode {
    id: Id,
    addr: SocketAddr,
    state: Probe,
    token: Option<Vec<u8>>,
}

struct Lookup {
    target: Id,
    /// `get_peers` if true, plain `find_node` otherwise.
    want_peers: bool,
    announce_port: Option<u16>,
    reply: Option<mpsc::UnboundedSender<Vec<SocketAddr>>>,
    /// Sorted by distance to `target`, closest first.
    nodes: Vec<LookupNode>,
    seen: HashSet<SocketAddr>,
    inflight: usize,
}

impl Lookup {
    fn add(&mut self, id: Id, addr: SocketAddr) {
        if usable(&addr) && self.seen.insert(addr) {
            self.nodes.push(LookupNode { id, addr, state: Probe::New, token: None });
        }
    }

    fn sort(&mut self) {
        let target = self.target;
        self.nodes.sort_by_key(|n| xor(&n.id, &target));
        self.nodes.truncate(MAX_LOOKUP_NODES);
    }
}

struct Pending {
    addr: SocketAddr,
    sent: Instant,
    lookup: Option<u32>,
}

struct Actor {
    sock: UdpSocket,
    /// Which network this is: every address in it is of this family.
    v6: bool,
    quiet: Arc<std::sync::atomic::AtomicBool>,
    id: Id,
    /// `buckets[i]` holds nodes sharing exactly `i` leading bits with our id.
    buckets: Vec<Vec<Node>>,
    pending: HashMap<u16, Pending>,
    next_tid: u16,
    lookups: HashMap<u32, Lookup>,
    next_lookup: u32,
    bootstrap: Vec<SocketAddr>,
    /// Current and previous token secrets.
    secrets: [u64; 2],
    /// Peers announced to us, per info-hash.
    store: HashMap<Id, Vec<(SocketAddr, Instant)>>,
    node_count: Arc<AtomicUsize>,
    state_path: Option<PathBuf>,
}

fn dict(pairs: Vec<(&[u8], Value)>) -> Value {
    Value::Dict(pairs.into_iter().map(|(k, v)| (k.to_vec(), v)).collect::<BTreeMap<_, _>>())
}

impl Actor {
    fn new(sock: UdpSocket, v6: bool, node_count: Arc<AtomicUsize>, state_path: Option<PathBuf>) -> Self {
        let mut actor = Actor {
            sock,
            v6,
            quiet: Arc::default(),
            id: random_id(),
            buckets: (0..160).map(|_| Vec::new()).collect(),
            pending: HashMap::new(),
            next_tid: fastrand::u16(..),
            lookups: HashMap::new(),
            next_lookup: 0,
            bootstrap: Vec::new(),
            secrets: [fastrand::u64(..), fastrand::u64(..)],
            store: HashMap::new(),
            node_count,
            state_path,
        };
        actor.load();
        actor
    }

    fn load(&mut self) {
        let Some(path) = &self.state_path else { return };
        let Some(v) = std::fs::read(path).ok().and_then(|b| ferrite_bencode::decode(&b).ok()) else {
            return;
        };
        if let Some(id) = v.get(b"id").and_then(Value::as_bytes).and_then(|b| Id::try_from(b).ok()) {
            self.id = id;
        }
        if let Some(nodes) = v.get(b"nodes").and_then(Value::as_bytes) {
            let v6 = self.v6;
            for (id, addr) in parse_compact_nodes(nodes, v6) {
                self.table_insert(id, addr);
            }
        }
    }

    fn save(&self) {
        let Some(path) = &self.state_path else { return };
        let mut nodes = Vec::new();
        for n in self.buckets.iter().flatten().filter(|n| n.fails == 0) {
            compact_node(&n.id, &n.addr, &mut nodes);
        }
        let v = dict(vec![(b"id", Value::Bytes(self.id.to_vec())), (b"nodes", Value::Bytes(nodes))]);
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, ferrite_bencode::encode(&v)).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        let mut buf = vec![0u8; 4096];
        let mut tick = interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let start = Instant::now();
        let (mut last_refresh, mut last_rotate, mut last_save) = (start, start, start);
        self.find_node(self.id);
        loop {
            tokio::select! {
                r = self.sock.recv_from(&mut buf) => {
                    // Windows reports ICMP port-unreachable as a recv error; ignore.
                    if let Ok((n, addr)) = r {
                        if usable(&addr) && addr.is_ipv6() == self.v6 {
                            self.on_packet(&buf[..n], addr);
                        }
                    }
                }
                cmd = rx.recv() => match cmd {
                    Some(Cmd::AddNode(addr)) => {
                        if usable(&addr) && addr.is_ipv6() == self.v6 {
                            self.query(addr, b"ping", vec![], None);
                        }
                    }
                    Some(Cmd::Bootstrap(addrs)) => {
                        self.bootstrap.extend(addrs);
                        self.find_node(self.id);
                    }
                    Some(Cmd::GetPeers { info_hash, announce_port, reply }) => {
                        self.start_lookup(info_hash, true, announce_port, Some(reply));
                    }
                    Some(Cmd::Shutdown) | None => {
                        self.save();
                        return;
                    }
                },
                _ = tick.tick() => {
                    let now = Instant::now();
                    self.expire_queries(now);
                    let count = self.buckets.iter().map(Vec::len).sum::<usize>();
                    self.node_count.store(count, Ordering::Relaxed);
                    // Keep trying to join while isolated; otherwise refresh at leisure.
                    let wait = if count < K { Duration::from_secs(15) } else { REFRESH_INTERVAL };
                    if now.duration_since(last_refresh) > wait {
                        last_refresh = now;
                        self.find_node(if count < K { self.id } else { random_id() });
                    }
                    if now.duration_since(last_rotate) > TOKEN_ROTATION {
                        last_rotate = now;
                        self.secrets = [fastrand::u64(..), self.secrets[0]];
                        self.store.retain(|_, peers| {
                            peers.retain(|(_, at)| now.duration_since(*at) < PEER_TTL);
                            !peers.is_empty()
                        });
                    }
                    if now.duration_since(last_save) > SAVE_INTERVAL {
                        last_save = now;
                        self.save();
                    }
                }
            }
        }
    }

    // ---- routing table -------------------------------------------------

    fn bucket_of(&self, id: &Id) -> Option<usize> {
        let d = xor(&self.id, id);
        let zeros = d.iter().position(|&b| b != 0).map(|i| i * 8 + d[i].leading_zeros() as usize)?;
        Some(zeros)
    }

    fn table_insert(&mut self, id: Id, addr: SocketAddr) {
        if !usable(&addr) {
            return;
        }
        let Some(b) = self.bucket_of(&id) else { return }; // our own id
        let bucket = &mut self.buckets[b];
        if let Some(n) = bucket.iter_mut().find(|n| n.id == id) {
            n.fails = 0;
            n.addr = addr;
        } else if bucket.len() < K {
            bucket.push(Node { id, addr, fails: 0 });
            // Kept current here too so the count is right before the first tick.
            self.node_count.fetch_add(1, Ordering::Relaxed);
        } else if let Some(bad) = bucket.iter_mut().find(|n| n.fails >= 2) {
            *bad = Node { id, addr, fails: 0 };
        }
    }

    fn table_failed(&mut self, addr: SocketAddr) {
        for bucket in &mut self.buckets {
            if let Some(i) = bucket.iter().position(|n| n.addr == addr) {
                bucket[i].fails += 1;
                if bucket[i].fails >= 4 {
                    bucket.swap_remove(i);
                }
                return;
            }
        }
    }

    fn closest(&self, target: &Id, n: usize) -> Vec<(Id, SocketAddr)> {
        let mut all: Vec<(Id, SocketAddr)> =
            self.buckets.iter().flatten().filter(|n| n.fails < 2).map(|n| (n.id, n.addr)).collect();
        all.sort_by_key(|(id, _)| xor(id, target));
        all.truncate(n);
        all
    }

    // ---- outgoing queries ----------------------------------------------

    fn send(&self, msg: &Value, addr: SocketAddr) {
        if self.quiet.load(Ordering::Relaxed) {
            return;
        }
        // A full socket buffer just drops the datagram, as UDP may anyway.
        let _ = self.sock.try_send_to(&ferrite_bencode::encode(msg), addr);
    }

    fn query(&mut self, addr: SocketAddr, name: &[u8], mut args: Vec<(&[u8], Value)>, lookup: Option<u32>) {
        let tid = self.next_tid;
        self.next_tid = self.next_tid.wrapping_add(1);
        self.pending.insert(tid, Pending { addr, sent: Instant::now(), lookup });
        args.push((b"id", Value::Bytes(self.id.to_vec())));
        let msg = dict(vec![
            (b"t", Value::Bytes(tid.to_be_bytes().to_vec())),
            (b"y", "q".into()),
            (b"q", Value::Bytes(name.to_vec())),
            (b"a", dict(args)),
        ]);
        self.send(&msg, addr);
    }

    fn find_node(&mut self, target: Id) {
        self.start_lookup(target, false, None, None);
    }

    fn start_lookup(
        &mut self,
        target: Id,
        want_peers: bool,
        announce_port: Option<u16>,
        reply: Option<mpsc::UnboundedSender<Vec<SocketAddr>>>,
    ) {
        let mut lookup = Lookup {
            target,
            want_peers,
            announce_port,
            reply,
            nodes: Vec::new(),
            seen: HashSet::new(),
            inflight: 0,
        };
        for (id, addr) in self.closest(&target, K * 2) {
            lookup.add(id, addr);
        }
        if lookup.nodes.len() < K {
            // Not enough of a table yet: lean on the bootstrap nodes. Their ids
            // are unknown, so rank them last until they answer.
            let far = xor(&target, &[0xFF; 20]);
            for addr in self.bootstrap.clone() {
                lookup.add(far, addr);
            }
        }
        lookup.sort();
        let id = self.next_lookup;
        self.next_lookup += 1;
        self.lookups.insert(id, lookup);
        self.advance(id);
    }

    /// Send the next queries of a lookup, or finish it.
    fn advance(&mut self, lookup_id: u32) {
        loop {
            let Some(l) = self.lookups.get_mut(&lookup_id) else { return };
            // Only the K closest live nodes matter.
            let next = l
                .nodes
                .iter()
                .filter(|n| n.state != Probe::Failed)
                .take(K)
                .position(|n| n.state == Probe::New)
                .and_then(|_| l.nodes.iter().position(|n| n.state == Probe::New));
            match next {
                Some(i) if l.inflight < ALPHA => {
                    l.nodes[i].state = Probe::Sent;
                    l.inflight += 1;
                    let (addr, target, want_peers) = (l.nodes[i].addr, l.target, l.want_peers);
                    if want_peers {
                        self.query(addr, b"get_peers", vec![(b"info_hash", Value::Bytes(target.to_vec()))], Some(lookup_id));
                    } else {
                        self.query(addr, b"find_node", vec![(b"target", Value::Bytes(target.to_vec()))], Some(lookup_id));
                    }
                }
                Some(_) => return,
                None if l.inflight > 0 => return,
                None => break,
            }
        }
        let Some(l) = self.lookups.remove(&lookup_id) else { return };
        if let Some(port) = l.announce_port {
            let closest = l.nodes.iter().filter(|n| n.state == Probe::Answered && n.token.is_some()).take(K);
            for n in closest {
                let args: Vec<(&[u8], Value)> = vec![
                    (b"info_hash", Value::Bytes(l.target.to_vec())),
                    (b"port", Value::Int(port as i64)),
                    (b"implied_port", Value::Int(0)),
                    (b"token", Value::Bytes(n.token.clone().unwrap())),
                ];
                self.query(n.addr, b"announce_peer", args, None);
            }
        }
        // Dropping `l.reply` closes the caller's channel.
    }

    fn expire_queries(&mut self, now: Instant) {
        let expired: Vec<u16> = self
            .pending
            .iter()
            .filter(|(_, p)| now.duration_since(p.sent) > QUERY_TIMEOUT)
            .map(|(&tid, _)| tid)
            .collect();
        for tid in expired {
            let p = self.pending.remove(&tid).unwrap();
            self.table_failed(p.addr);
            self.lookup_result(p.lookup, p.addr, Probe::Failed);
        }
    }

    fn lookup_result(&mut self, lookup: Option<u32>, addr: SocketAddr, state: Probe) {
        let Some(id) = lookup else { return };
        if let Some(l) = self.lookups.get_mut(&id) {
            l.inflight = l.inflight.saturating_sub(1);
            if let Some(n) = l.nodes.iter_mut().find(|n| n.addr == addr) {
                n.state = state;
            }
        }
        self.advance(id);
    }

    // ---- incoming packets ----------------------------------------------

    fn on_packet(&mut self, data: &[u8], addr: SocketAddr) {
        let Ok((msg, _)) = ferrite_bencode::decode_prefix(data) else { return };
        let Some(tid) = msg.get(b"t").and_then(Value::as_bytes) else { return };
        match msg.get(b"y").and_then(Value::as_bytes) {
            Some(b"q") => self.on_query(&msg, tid, addr),
            Some(b"r") | Some(b"e") => {
                let Ok(tid) = <[u8; 2]>::try_from(tid).map(u16::from_be_bytes) else { return };
                // The reply must come from the address we asked.
                if self.pending.get(&tid).is_none_or(|p| p.addr != addr) {
                    return;
                }
                let p = self.pending.remove(&tid).unwrap();
                match msg.get(b"r") {
                    Some(r) => self.on_response(r, addr, p.lookup),
                    None => self.lookup_result(p.lookup, addr, Probe::Failed),
                }
            }
            _ => {}
        }
    }

    fn on_response(&mut self, r: &Value, addr: SocketAddr, lookup: Option<u32>) {
        let Some(id) = r.get(b"id").and_then(Value::as_bytes).and_then(|b| Id::try_from(b).ok()) else {
            return self.lookup_result(lookup, addr, Probe::Failed);
        };
        self.table_insert(id, addr);
        let own = self.id;
        let v6 = self.v6;
        if let Some(l) = lookup.and_then(|i| self.lookups.get_mut(&i)) {
            if let Some(n) = l.nodes.iter_mut().find(|n| n.addr == addr) {
                n.id = id;
                n.token = r.get(b"token").and_then(Value::as_bytes).map(<[u8]>::to_vec);
            }
            let key: &[u8] = if v6 { b"nodes6" } else { b"nodes" };
            if let Some(nodes) = r.get(key).and_then(Value::as_bytes) {
                for (nid, naddr) in parse_compact_nodes(nodes, v6) {
                    if nid != own {
                        l.add(nid, naddr);
                    }
                }
            }
            l.sort();
            if let (Some(values), Some(reply)) = (r.get(b"values").and_then(Value::as_list), &l.reply) {
                let mut peers = Vec::new();
                for peer in values.iter().filter_map(Value::as_bytes).filter_map(parse_compact_addr) {
                    if peer.is_ipv6() == v6 && usable(&peer) {
                        peers.push(peer);
                    }
                }
                if !peers.is_empty() {
                    let _ = reply.send(peers);
                }
            }
        }
        self.lookup_result(lookup, addr, Probe::Answered);
    }

    fn token(&self, secret: u64, addr: &SocketAddr) -> Vec<u8> {
        let mut h = Sha1::new();
        h.update(secret.to_be_bytes());
        match addr.ip() {
            IpAddr::V4(ip) => h.update(ip.octets()),
            IpAddr::V6(ip) => h.update(ip.octets()),
        }
        h.finalize()[..8].to_vec()
    }

    fn on_query(&mut self, msg: &Value, tid: &[u8], addr: SocketAddr) {
        let (Some(q), Some(a)) = (msg.get(b"q").and_then(Value::as_bytes), msg.get(b"a")) else { return };
        let arg_id = |key: &[u8]| a.get(key).and_then(Value::as_bytes).and_then(|b| Id::try_from(b).ok());
        let Some(their_id) = arg_id(b"id") else { return };
        let me = Value::Bytes(self.id.to_vec());
        let read_only = msg.get(b"ro").and_then(Value::as_int) == Some(1);

        let nodes_near = |this: &Self, target: &Id| {
            let mut out = Vec::new();
            for (id, addr) in this.closest(target, K) {
                compact_node(&id, &addr, &mut out);
            }
            Value::Bytes(out)
        };
        // Each family answers with its own kind of nodes.
        let nodes_key: &[u8] = if self.v6 { b"nodes6" } else { b"nodes" };

        let reply: Option<Vec<(&[u8], Value)>> = match q {
            b"ping" => Some(vec![(b"id", me)]),
            b"find_node" => arg_id(b"target").map(|t| vec![(b"id" as &[u8], me), (nodes_key, nodes_near(self, &t))]),
            b"get_peers" => arg_id(b"info_hash").map(|hash| {
                let mut r: Vec<(&[u8], Value)> = vec![
                    (b"id", me),
                    (b"token", Value::Bytes(self.token(self.secrets[0], &addr))),
                    (nodes_key, nodes_near(self, &hash)),
                ];
                if let Some(peers) = self.store.get(&hash) {
                    let values = peers
                        .iter()
                        .rev()
                        .take(50)
                        .map(|(p, _)| {
                            let mut b = Vec::with_capacity(18);
                            compact_addr(p, &mut b);
                            Value::Bytes(b)
                        })
                        .collect();
                    r.push((b"values", Value::List(values)));
                }
                r
            }),
            b"announce_peer" => arg_id(b"info_hash").and_then(|hash| {
                let token = a.get(b"token").and_then(Value::as_bytes)?;
                if !self.secrets.iter().any(|&s| self.token(s, &addr) == token) {
                    return None;
                }
                let implied = a.get(b"implied_port").and_then(Value::as_int).unwrap_or(0) != 0;
                let port = if implied {
                    addr.port()
                } else {
                    u16::try_from(a.get(b"port").and_then(Value::as_int)?).ok().filter(|&p| p != 0)?
                };
                let peer = SocketAddr::new(addr.ip(), port);
                if self.store.len() < MAX_STORED_TORRENTS || self.store.contains_key(&hash) {
                    let peers = self.store.entry(hash).or_default();
                    peers.retain(|(p, _)| *p != peer);
                    if peers.len() >= MAX_PEERS_PER_TORRENT {
                        peers.remove(0);
                    }
                    peers.push((peer, Instant::now()));
                }
                Some(vec![(b"id" as &[u8], me)])
            }),
            _ => None,
        };

        let tid = Value::Bytes(tid.to_vec());
        let msg = match reply {
            Some(r) => dict(vec![(b"t", tid), (b"y", "r".into()), (b"r", dict(r))]),
            None => dict(vec![
                (b"t", tid),
                (b"y", "e".into()),
                (b"e", Value::List(vec![Value::Int(203), "Protocol Error".into()])),
            ]),
        };
        self.send(&msg, addr);

        // Nodes that ask us things are routing candidates unless read-only (BEP 43).
        if !read_only {
            self.table_insert(their_id, addr);
        }
    }
}
