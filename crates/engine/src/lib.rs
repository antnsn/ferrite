//! BitTorrent engine: metainfo, trackers, peer wire protocol, piece
//! selection and storage. UI frontends drive it through [`Session`].

pub mod bitfield;
mod dht;
mod hooks;
pub mod ipfilter;
pub mod magnet;
pub mod metainfo;
mod mse;
pub mod natpmp;
mod peer;
pub mod proxy;
pub mod session;
pub mod settings;
pub mod storage;
mod torrent;
pub mod upnp;
mod transport;
mod utp;
pub mod tracker;
pub use tracker::TrackerStatus;
pub use torrent::PeerInfo;
pub mod wire;

pub use ipfilter::IpFilter;
pub use metainfo::{InfoHash, Metainfo, create_torrent};
pub use magnet::Magnet;
pub use session::{AddOptions, QueueMove, Session, SessionConfig, TorrentFile, TorrentState, TorrentStatus};
pub use proxy::{Proxy, ProxyKind};
pub use settings::{Encryption, Settings};
pub use transport::Transport;
pub use upnp::PortForward;

/// Size of a request block; the de-facto standard every client uses.
pub const BLOCK_SIZE: u32 = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed bencode: {0}")]
    Bencode(#[from] ferrite_bencode::Error),
    #[error("invalid torrent: {0}")]
    InvalidTorrent(String),
    #[error("torrent is already in the session")]
    Duplicate,
    #[error("no such torrent")]
    NotFound,
    #[error("tracker error: {0}")]
    Tracker(String),
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A tokio runtime sized for the engine. The work is I/O-bound: a handful of
/// workers move gigabits, and a small blocking pool covers hashing and disk,
/// so there is no reason to start one thread per core.
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores.clamp(2, 4))
        .max_blocking_threads(cores.clamp(4, 16))
        .thread_name("ferrite-engine")
        .enable_all()
        .build()
}
