//! Settings that can change while the session runs, and the shared state
//! peers consult on their hot paths (rate limiters, connection counters).

use std::path::PathBuf;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::time::Instant;

/// Protocol encryption: whether the BitTorrent handshake is hidden and the
/// stream encrypted, to get past traffic shaping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Encryption {
    /// Try encrypted first and fall back to plain; accept both. The payload
    /// stays plain where the peer agrees, which costs nothing.
    #[default]
    Allow,
    /// Only fully encrypted connections, in and out.
    Require,
    /// Only plain connections.
    Disable,
}

/// Everything here takes effect immediately when passed to
/// [`Session::apply_settings`](crate::Session::apply_settings).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Default save location for new torrents.
    pub download_dir: PathBuf,
    /// New torrents are added paused.
    pub start_paused: bool,
    /// Global payload limits in bytes per second; 0 means unlimited.
    pub download_limit: u64,
    pub upload_limit: u64,
    /// Connection cap across all torrents; 0 means unlimited.
    pub max_connections: usize,
    pub max_connections_per_torrent: usize,
    /// Exchange peer addresses with connected peers (BEP 11).
    pub pex: bool,
    /// Pause a finished torrent once uploaded / size reaches this ratio.
    pub ratio_limit: Option<f64>,
    /// Pause a finished torrent after it has seeded this long.
    pub seed_time_limit: Option<Duration>,
    /// Program to start when a download finishes. Placeholders: `%N` name,
    /// `%F` content path, `%D` save path, `%C` file count, `%Z` size in
    /// bytes, `%I` info-hash. Started directly, not through a shell.
    pub on_finished: Option<String>,
    /// Limit how many torrents are active at once; the rest wait in line,
    /// in the order they were added.
    pub queueing: bool,
    /// Each 0 means unlimited.
    pub max_active_downloads: usize,
    pub max_active_uploads: usize,
    pub max_active_torrents: usize,
    /// Ask the router (UPnP, else NAT-PMP) to forward the listening port.
    pub upnp: bool,
    pub encryption: Encryption,
    pub transport: crate::Transport,
    /// HTTP trackers are reached through this proxy.
    pub proxy: Option<crate::Proxy>,
    /// Peer connections go through the proxy too.
    pub proxy_peers: bool,
    /// Nothing may bypass the proxy: peers go through it, and what cannot
    /// (the DHT, UDP trackers, incoming connections, port forwarding) is
    /// switched off. Without a proxy this has no effect.
    pub proxy_only: bool,
}

impl Settings {
    pub fn new(download_dir: impl Into<PathBuf>) -> Settings {
        Settings {
            download_dir: download_dir.into(),
            start_paused: false,
            download_limit: 0,
            upload_limit: 0,
            max_connections: 500,
            max_connections_per_torrent: 60,
            pex: true,
            ratio_limit: None,
            seed_time_limit: None,
            on_finished: None,
            queueing: false,
            max_active_downloads: 3,
            max_active_uploads: 0,
            max_active_torrents: 0,
            upnp: false,
            encryption: Encryption::Allow,
            transport: crate::Transport::Both,
            proxy: None,
            proxy_peers: true,
            proxy_only: false,
        }
    }
}

/// A token bucket that lets callers run into debt and then sleep it off.
/// One atomic load when unlimited, so the fast path costs nothing.
pub(crate) struct Limiter {
    rate: AtomicU64,
    /// (bytes available, may be negative; time of last refill)
    bucket: Mutex<(f64, Instant)>,
}

impl Limiter {
    pub(crate) fn new() -> Limiter {
        Limiter { rate: AtomicU64::new(0), bucket: Mutex::new((0.0, Instant::now())) }
    }

    /// Bytes per second; 0 is unlimited.
    pub(crate) fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    pub(crate) fn set_rate(&self, rate: u64) {
        if self.rate.swap(rate, Ordering::Relaxed) != rate {
            *self.bucket.lock().unwrap() = (0.0, Instant::now());
        }
    }

    /// Account for `bytes` and wait until the limit allows them.
    pub async fn take(&self, bytes: u64) {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        let wait = {
            let mut b = self.bucket.lock().unwrap();
            let now = Instant::now();
            let rate = rate as f64;
            // Idle time earns at most a quarter second of burst.
            b.0 = (b.0 + now.duration_since(b.1).as_secs_f64() * rate).min(rate * 0.25);
            b.1 = now;
            b.0 -= bytes as f64;
            if b.0 < 0.0 { -b.0 / rate } else { 0.0 }
        };
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait.min(30.0))).await;
        }
    }
}

/// The live, lock-free view of [`Settings`] plus session-wide counters.
pub(crate) struct Live {
    pub down: Limiter,
    pub up: Limiter,
    pub max_connections: AtomicUsize,
    pub max_per_torrent: AtomicUsize,
    pub pex: AtomicBool,
    pub upnp: AtomicBool,
    /// Ratio limit in thousandths; 0 means none.
    pub ratio_limit_milli: AtomicU64,
    /// Seeding time limit in seconds; 0 means none.
    pub seed_time_limit_secs: AtomicU64,
    /// Peer connections open right now, across all torrents.
    pub connections: AtomicUsize,
    pub settings: Mutex<Settings>,
    /// Addresses not to talk to. The flag keeps the lock off the hot path
    /// while nothing is blocked.
    filter: RwLock<Arc<crate::IpFilter>>,
    filtering: AtomicBool,
    /// The proxy for peer connections, if they are to use one.
    peer_proxy: RwLock<Option<Arc<crate::Proxy>>>,
    /// The HTTP client for trackers while a proxy is set; an error if the
    /// proxy settings make no sense, so that nothing goes out unproxied.
    proxied_http: RwLock<Option<Result<reqwest::Client, String>>>,
    proxy_only: AtomicBool,
    encryption: std::sync::atomic::AtomicU8,
    transport: std::sync::atomic::AtomicU8,
    /// Connections refused because of the filter.
    pub refused: AtomicU64,
}

impl Live {
    pub fn new(settings: Settings) -> Live {
        let live = Live {
            down: Limiter::new(),
            up: Limiter::new(),
            max_connections: AtomicUsize::new(0),
            max_per_torrent: AtomicUsize::new(0),
            pex: AtomicBool::new(true),
            upnp: AtomicBool::new(false),
            ratio_limit_milli: AtomicU64::new(0),
            seed_time_limit_secs: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
            settings: Mutex::new(settings.clone()),
            filter: RwLock::new(Arc::new(crate::IpFilter::new())),
            filtering: AtomicBool::new(false),
            refused: AtomicU64::new(0),
            peer_proxy: RwLock::new(None),
            proxied_http: RwLock::new(None),
            proxy_only: AtomicBool::new(false),
            encryption: std::sync::atomic::AtomicU8::new(0),
            transport: std::sync::atomic::AtomicU8::new(0),
        };
        live.set_proxy(&settings);
        live.apply(settings);
        live
    }

    pub fn apply(&self, s: Settings) {
        self.down.set_rate(s.download_limit);
        self.up.set_rate(s.upload_limit);
        self.max_connections.store(s.max_connections, Ordering::Relaxed);
        self.max_per_torrent.store(s.max_connections_per_torrent.max(1), Ordering::Relaxed);
        self.pex.store(s.pex, Ordering::Relaxed);
        self.upnp.store(s.upnp, Ordering::Relaxed);
        let milli = s.ratio_limit.filter(|r| *r > 0.0).map_or(0, |r| (r * 1000.0) as u64);
        self.ratio_limit_milli.store(milli, Ordering::Relaxed);
        self.seed_time_limit_secs.store(s.seed_time_limit.map_or(0, |d| d.as_secs().max(1)), Ordering::Relaxed);
        self.encryption.store(s.encryption as u8, Ordering::Relaxed);
        self.transport.store(s.transport as u8, Ordering::Relaxed);
        let proxy_changed = {
            let old = self.settings.lock().unwrap();
            (&old.proxy, old.proxy_peers, old.proxy_only) != (&s.proxy, s.proxy_peers, s.proxy_only)
        };
        if proxy_changed {
            self.set_proxy(&s);
        }
        *self.settings.lock().unwrap() = s;
    }

    fn set_proxy(&self, s: &Settings) {
        let only = s.proxy.is_some() && s.proxy_only;
        self.proxy_only.store(only, Ordering::Relaxed);
        *self.peer_proxy.write().unwrap() = s.proxy.clone().filter(|_| s.proxy_peers || only).map(Arc::new);
        *self.proxied_http.write().unwrap() = s.proxy.as_ref().map(|p| {
            let mut url = p.url();
            if let Some((user, password)) = &p.auth {
                let enc = |s: &str| crate::tracker::percent_encode(s.as_bytes());
                url = url.replacen("://", &format!("://{}:{}@", enc(user), enc(password)), 1);
            }
            let proxy = reqwest::Proxy::all(&url).map_err(|_| format!("the proxy address {}:{} is not valid", p.host, p.port))?;
            reqwest::Client::builder()
                .user_agent("ferrite/0.1")
                .timeout(Duration::from_secs(30))
                .proxy(proxy)
                .build()
                .map_err(|e| e.to_string())
        });
    }

    pub fn transport(&self) -> crate::Transport {
        match self.transport.load(Ordering::Relaxed) {
            1 => crate::Transport::Tcp,
            2 => crate::Transport::Utp,
            _ => crate::Transport::Both,
        }
    }

    /// Whether peer connections go through a proxy.
    pub fn proxies_peers(&self) -> bool {
        self.peer_proxy.read().unwrap().is_some()
    }

    pub fn encryption(&self) -> Encryption {
        match self.encryption.load(Ordering::Relaxed) {
            1 => Encryption::Require,
            2 => Encryption::Disable,
            _ => Encryption::Allow,
        }
    }

    /// Whether everything must go through the proxy.
    pub fn proxy_only(&self) -> bool {
        self.proxy_only.load(Ordering::Relaxed)
    }

    /// The HTTP client for trackers: `direct` unless a proxy is set.
    pub fn tracker_http(&self, direct: &reqwest::Client) -> Result<reqwest::Client, String> {
        match &*self.proxied_http.read().unwrap() {
            None => Ok(direct.clone()),
            Some(client) => client.clone(),
        }
    }

    /// Open a connection to a peer, through the proxy if peers use one.
    pub async fn dial(&self, addr: std::net::SocketAddr) -> std::io::Result<tokio::net::TcpStream> {
        let proxy = self.peer_proxy.read().unwrap().clone();
        match proxy {
            Some(proxy) => proxy.connect(addr).await,
            None => tokio::net::TcpStream::connect(addr).await,
        }
    }

    pub fn set_filter(&self, filter: crate::IpFilter) {
        self.filtering.store(!filter.is_empty(), Ordering::Relaxed);
        *self.filter.write().unwrap() = Arc::new(filter);
    }

    pub fn filter(&self) -> Arc<crate::IpFilter> {
        self.filter.read().unwrap().clone()
    }

    /// Whether the filter forbids talking to `ip`.
    pub fn blocked(&self, ip: IpAddr) -> bool {
        self.filtering.load(Ordering::Relaxed) && self.filter.read().unwrap().blocks(ip)
    }

    /// Like [`blocked`](Self::blocked), and counts the refusal.
    pub fn refuse(&self, ip: IpAddr) -> bool {
        let blocked = self.blocked(ip);
        if blocked {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        blocked
    }

    /// Whether a torrent with `peers` connections may open another one.
    pub fn has_room(&self, peers: usize) -> bool {
        let max = self.max_connections.load(Ordering::Relaxed);
        peers < self.max_per_torrent.load(Ordering::Relaxed)
            && (max == 0 || self.connections.load(Ordering::Relaxed) < max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limiter_paces_to_the_rate() {
        let l = Limiter::new();
        let start = tokio::time::Instant::now();
        l.take(1 << 30).await; // unlimited: immediate
        assert_eq!(start.elapsed(), Duration::ZERO);

        l.set_rate(1000);
        for _ in 0..10 {
            l.take(500).await;
        }
        let secs = start.elapsed().as_secs_f64();
        assert!((4.5..=5.5).contains(&secs), "5000 bytes at 1000 B/s took {secs}s");
    }
}
