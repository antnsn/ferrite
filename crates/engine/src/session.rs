//! The public face of the engine. A [`Session`] owns every torrent and is
//! what UI frontends talk to; all methods are synchronous and non-blocking
//! so they can be called straight from a native UI thread.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::time::timeout;

use crate::bitfield::Bitfield;
use crate::dht::{self, Dht};
use crate::magnet::{self, Magnet, MagnetJob};
use crate::metainfo::{InfoHash, Metainfo};
use crate::torrent::{self, Control, Ctx, Resume, Torrent};
use crate::wire::Handshake;
use crate::settings::{Live, Settings};
use crate::transport::{Io, Transport};
use crate::upnp::PortForward;
use crate::utp::{Utp, UtpStream};
use crate::{Error, hex, peer};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Everything that can also be changed later with [`Session::apply_settings`].
    pub settings: Settings,
    /// TCP port for incoming peers (and UDP port for the DHT); 0 picks a free one.
    pub listen_port: u16,
    /// Where `.torrent` copies and resume data live. `None` disables
    /// persistence (nothing survives a restart).
    pub state_dir: Option<PathBuf>,
    /// Take part in the mainline DHT (trackerless peer discovery).
    pub dht: bool,
    /// `host:port` nodes used to join the DHT.
    pub dht_bootstrap: Vec<String>,
}

impl SessionConfig {
    pub fn new(download_dir: impl Into<PathBuf>) -> Self {
        SessionConfig {
            settings: Settings::new(download_dir),
            listen_port: 13003,
            state_dir: None,
            dht: true,
            dht_bootstrap: dht::DEFAULT_BOOTSTRAP.iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentState {
    /// A magnet link whose metadata is still being fetched from peers.
    Metadata,
    Checking,
    Downloading,
    Seeding,
    /// Waiting for a free slot in the queue.
    Queued,
    Paused,
    /// Its files are being moved to another folder.
    Moving,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentStatus {
    pub info_hash: InfoHash,
    pub name: String,
    pub save_dir: PathBuf,
    pub state: TorrentState,
    pub error: Option<String>,
    /// 0 until the metadata of a magnet link is known.
    pub total_size: u64,
    /// Verified bytes on disk.
    pub completed: u64,
    /// 0.0..=1.0. While checking, this is the progress of the check.
    pub progress: f32,
    pub down_rate: u64,
    pub up_rate: u64,
    /// Payload bytes transferred this session.
    pub downloaded: u64,
    pub uploaded: u64,
    pub peers: usize,
    pub seeds: usize,
    pub eta: Option<Duration>,
    /// This torrent's own speed limits in bytes per second; 0 is none.
    pub down_limit: u64,
    pub up_limit: u64,
    /// Seeding stopped because a share limit was reached.
    pub limit_reached: bool,
    /// When it was added and when its download finished, in Unix seconds;
    /// 0 when that is not known.
    pub added_on: u64,
    pub completed_on: u64,
    /// When payload last went either way, this session; 0 if it has not.
    pub last_activity: u64,
    /// Seconds spent seeding, across restarts.
    pub seed_secs: u64,
    /// The first tracker's URL; empty without one.
    pub tracker: String,
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq)]
pub struct TorrentFile {
    /// Relative to the torrent's save directory.
    pub path: PathBuf,
    pub length: u64,
    /// Excluded from the download.
    pub skipped: bool,
    /// Bytes of this file that are downloaded and verified.
    pub completed: u64,
}

/// Choices made when adding a torrent; the defaults follow the settings.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    pub save_dir: Option<PathBuf>,
    pub paused: Option<bool>,
    /// Per file, in the torrent's order: true excludes it. Missing entries mean "download".
    pub skip: Vec<bool>,
    /// Trust that the data in the save directory is complete instead of
    /// hashing it first.
    pub skip_check: bool,
}

/// When a torrent being started was added and finished (Unix seconds, 0 =
/// unknown), and whether it is new rather than restored.
struct Born {
    added: u64,
    completed: u64,
    fresh: bool,
}

/// When a file was last written, in Unix seconds; 0 if that cannot be told.
fn written(path: &std::path::Path) -> u64 {
    let at = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    at.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

#[derive(Clone)]
enum Entry {
    Torrent(Arc<Torrent>),
    Magnet(Arc<MagnetJob>),
}

impl Entry {
    fn hash(&self) -> &InfoHash {
        match self {
            Entry::Torrent(t) => &t.meta.info_hash,
            Entry::Magnet(m) => &m.magnet.info_hash,
        }
    }

    fn control(&self) -> &tokio::sync::watch::Sender<Control> {
        match self {
            Entry::Torrent(t) => &t.control,
            Entry::Magnet(m) => &m.control,
        }
    }
}

/// Where to move a torrent in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMove {
    Top,
    Up,
    Down,
    Bottom,
}

struct Inner {
    cfg: SessionConfig,
    ctx: Arc<Ctx>,
    rt: Handle,
    /// In queue order.
    torrents: Mutex<Vec<Entry>>,
    stop: tokio::sync::watch::Sender<bool>,
    /// Where the DHT listens; usually, but not always, the TCP port.
    udp_port: Option<u16>,
    listens_v6: bool,
}

#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

fn new_peer_id() -> [u8; 20] {
    let mut id = *b"-FE0001-000000000000";
    for b in &mut id[8..] {
        *b = fastrand::alphanumeric() as u8;
    }
    id
}

impl Session {
    /// Start a session on the given tokio runtime, restoring any torrents
    /// persisted in `cfg.state_dir`.
    pub fn new(cfg: SessionConfig, rt: Handle) -> Result<Session, Error> {
        // Bind synchronously so the real port is known before any announce.
        // The UDP port carries µTP as well as the DHT, so it is always wanted.
        let (listener, udp) = bind_ports(cfg.listen_port, true)?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let udp_port = udp.as_ref().and_then(|s| s.local_addr().ok()).map(|a| a.port());

        if let Some(dir) = &cfg.state_dir {
            std::fs::create_dir_all(dir)?;
        }
        let http = reqwest::Client::builder()
            .user_agent("ferrite/0.1")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Tracker(e.to_string()))?;

        let _runtime = rt.enter();
        // IPv6 is a bonus: without it everything works as before.
        let (listener6, udp6) = bind_v6(port, udp_port);
        let listens_v6 = listener6.is_some();
        let shared = |sock: Option<std::net::UdpSocket>| {
            let sock = sock?;
            sock.set_nonblocking(true).ok()?;
            tokio::net::UdpSocket::from_std(sock).ok().map(Arc::new)
        };
        let (udp, udp6) = (shared(udp), shared(udp6));
        let (utp, utp_accepted) = Utp::new(udp.clone(), udp6.clone());
        // One reader per socket sorts what arrives between the two.
        let read = |sock: Option<Arc<tokio::net::UdpSocket>>| {
            let sock = sock?;
            let (to_dht, for_dht) = tokio::sync::mpsc::channel(1024);
            rt.spawn(udp_loop(sock.clone(), cfg.dht.then_some(to_dht), utp.clone()));
            cfg.dht.then_some((sock, for_dht))
        };
        let dht = Dht::start(read(udp), read(udp6), cfg.dht_bootstrap.clone(), cfg.state_dir.clone());

        let ctx = Arc::new(Ctx {
            peer_id: new_peer_id(),
            port,
            http,
            live: Live::new(cfg.settings.clone()),
            state_dir: cfg.state_dir.clone(),
            dht,
            utp: Some(utp),
            port_forward: Mutex::new(PortForward::Off),
        });
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let session = Session {
            inner: Arc::new(Inner { cfg, ctx, rt: rt.clone(), torrents: Mutex::new(Vec::new()), stop, udp_port, listens_v6 }),
        };
        rt.spawn(accept_loop(session.inner.clone(), listener));
        rt.spawn(utp_accept_loop(session.inner.clone(), utp_accepted));
        if let Some(listener6) = listener6 {
            rt.spawn(accept_loop(session.inner.clone(), listener6));
        }
        rt.spawn(crate::upnp::run(session.inner.ctx.clone(), udp_port, stopped.clone()));
        session.inner.quiet_dht();
        session.load_persisted();
        session.inner.requeue();
        rt.spawn(queue_loop(Arc::downgrade(&session.inner), stopped));
        Ok(session)
    }

    fn load_persisted(&self) {
        let Some(dir) = &self.inner.cfg.state_dir else { return };
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        // Restore the queue order; anything unlisted goes last.
        let order = std::fs::read_to_string(dir.join("queue.txt")).unwrap_or_default();
        let order: Vec<&str> = order.lines().collect();
        paths.sort_by_key(|p| {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            order.iter().position(|h| *h == stem).unwrap_or(usize::MAX)
        });
        for path in paths {
            let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("");
            let Ok(bytes) = std::fs::read(&path) else { continue };
            match ext {
                "torrent" => {
                    let Ok(meta) = Metainfo::from_bytes(&bytes) else { continue };
                    let mut resume = std::fs::read(path.with_extension("resume"))
                        .ok()
                        .and_then(|b| Resume::decode(&b));
                    // Saved before this was recorded: the copy of the
                    // .torrent was written when it was added.
                    if let Some(r) = resume.as_mut().filter(|r| r.added == 0) {
                        r.added = written(&path);
                    }
                    let _ = self.add(meta, None, resume, Vec::new());
                }
                "magnet" => {
                    // Reuses the resume format: save path, paused flag, and the URI.
                    let Some(r) = Resume::decode(&bytes) else { continue };
                    let uri = r.have.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                    let Ok(magnet) = Magnet::parse(&uri) else { continue };
                    let added = if r.added == 0 { written(&path) } else { r.added };
                    let _ = self.add_magnet_job(magnet, r.save_dir, r.paused, added);
                }
                _ => {}
            }
        }
    }

    /// The port peers can reach us on.
    pub fn listen_port(&self) -> u16 {
        self.inner.ctx.port
    }

    /// The UDP port the DHT listens on; `None` if the DHT is off. It is the
    /// listen port unless that UDP port was taken.
    pub fn dht_port(&self) -> Option<u16> {
        self.inner.ctx.dht.as_ref().and(self.inner.udp_port)
    }

    /// Nodes in the DHT routing tables; `None` if the DHT is off.
    pub fn dht_nodes(&self) -> Option<usize> {
        self.inner.ctx.dht.as_ref().map(Dht::node_count)
    }

    /// How many of those are IPv6 nodes; `None` if the DHT has no IPv6 side.
    pub fn dht_nodes_v6(&self) -> Option<usize> {
        self.inner.ctx.dht.as_ref().and_then(Dht::node_count_v6)
    }

    /// Whether peers can also connect over IPv6.
    pub fn listens_v6(&self) -> bool {
        self.inner.listens_v6
    }

    /// Default save location for new torrents.
    pub fn download_dir(&self) -> PathBuf {
        self.inner.ctx.live.settings.lock().unwrap().download_dir.clone()
    }

    pub fn settings(&self) -> Settings {
        self.inner.ctx.live.settings.lock().unwrap().clone()
    }

    /// Change limits and defaults on the fly; running transfers adapt at once.
    pub fn apply_settings(&self, settings: Settings) {
        self.inner.ctx.live.apply(settings);
        self.inner.quiet_dht();
        self.inner.requeue();
    }

    /// Refuse connections to and from these addresses. Peers already
    /// connected from a blocked address are dropped within a second.
    pub fn set_ip_filter(&self, filter: crate::IpFilter) {
        self.inner.ctx.live.set_filter(filter);
    }

    /// Ranges in the filter, and connections refused because of it.
    pub fn ip_filter_stats(&self) -> (usize, u64) {
        (self.inner.ctx.live.filter().len(), self.inner.ctx.live.refused.load(Ordering::Relaxed))
    }

    /// Open peer connections across all torrents.
    pub fn connections(&self) -> usize {
        self.inner.ctx.live.connections.load(Ordering::Relaxed)
    }

    pub fn add_torrent_file(&self, path: &Path, save_dir: Option<PathBuf>) -> Result<InfoHash, Error> {
        self.add_torrent_bytes(&std::fs::read(path)?, save_dir)
    }

    /// Add a torrent from the contents of a `.torrent` file. Existing data in
    /// the save directory is verified and reused.
    pub fn add_torrent_bytes(&self, bytes: &[u8], save_dir: Option<PathBuf>) -> Result<InfoHash, Error> {
        self.add_torrent_with(bytes, AddOptions { save_dir, ..AddOptions::default() })
    }

    /// Like [`Session::add_torrent_bytes`], with a choice of files and start state.
    pub fn add_torrent_with(&self, bytes: &[u8], options: AddOptions) -> Result<InfoHash, Error> {
        let meta = Metainfo::from_bytes(bytes)?;
        self.add(meta, Some((bytes, options)), None, Vec::new())
    }

    /// The files of a torrent; empty while a magnet link has no metadata yet.
    pub fn files(&self, hash: &InfoHash) -> Result<Vec<TorrentFile>, Error> {
        let Entry::Torrent(t) = self.entry(hash)? else { return Ok(Vec::new()) };
        let st = t.state.lock().unwrap();
        // The part of each verified piece that lies inside the file.
        let piece = t.meta.piece_length as u64;
        let completed = |f: &crate::metainfo::FileEntry| {
            if f.length == 0 || piece == 0 {
                return 0;
            }
            let (first, last) = ((f.offset / piece) as u32, ((f.offset + f.length - 1) / piece) as u32);
            (first..=last)
                .filter(|&i| st.have.get(i))
                .map(|i| {
                    let from = t.meta.piece_offset(i).max(f.offset);
                    let to = (t.meta.piece_offset(i) + t.meta.piece_size(i) as u64).min(f.offset + f.length);
                    to.saturating_sub(from)
                })
                .sum()
        };
        Ok(t.meta
            .files
            .iter()
            .zip(&st.skip)
            .map(|(f, &skipped)| TorrentFile { path: f.path.clone(), length: f.length, skipped, completed: completed(f) })
            .collect())
    }

    /// Choose which files of a torrent to download (true = skip). Takes
    /// effect immediately: a finished torrent resumes downloading if files
    /// are added back.
    pub fn set_skipped(&self, hash: &InfoHash, skip: &[bool]) -> Result<(), Error> {
        let Entry::Torrent(t) = self.entry(hash)? else { return Err(Error::NotFound) };
        let done = {
            let mut st = t.state.lock().unwrap();
            st.set_skip(&t.meta, skip);
            st.is_done()
        };
        if !t.state.lock().unwrap().checking {
            t.complete.send_replace(done);
        }
        t.save_resume(&self.inner.ctx);
        Ok(())
    }

    /// Add a torrent by magnet link (or bare info-hash). It shows up at once
    /// in [`TorrentState::Metadata`] and turns into a regular torrent when a
    /// peer has supplied the metadata.
    pub fn add_magnet(&self, uri: &str, save_dir: Option<PathBuf>) -> Result<InfoHash, Error> {
        let magnet = Magnet::parse(uri)?;
        let paused = self.settings().start_paused;
        let save_dir = save_dir.unwrap_or_else(|| self.download_dir());
        let hash = magnet.info_hash;
        let added = torrent::unix_now();
        if let Some(dir) = &self.inner.ctx.state_dir {
            let record = Resume {
                save_dir: save_dir.clone(),
                paused,
                have: Some(uri.trim().as_bytes().to_vec()),
                uploaded: 0,
                seed_secs: 0,
                skip: Vec::new(),
                added,
                completed: 0,
            };
            std::fs::write(dir.join(format!("{}.magnet", hex(&hash))), record.encode())?;
        }
        self.add_magnet_job(magnet, save_dir, paused, added)
    }

    fn add_magnet_job(&self, magnet: Magnet, save_dir: PathBuf, paused: bool, added: u64) -> Result<InfoHash, Error> {
        let hash = magnet.info_hash;
        let job = Arc::new(MagnetJob::new(magnet, save_dir, paused, added));
        {
            let mut torrents = self.inner.torrents.lock().unwrap();
            if torrents.iter().any(|e| e.hash() == &hash) {
                return Err(Error::Duplicate);
            }
            torrents.push(Entry::Magnet(job.clone()));
        }
        self.inner.queue_changed();
        let session = self.clone();
        self.inner.rt.spawn(async move {
            if let Some((info, peers)) = magnet::run(job.clone(), session.inner.ctx.clone()).await {
                session.promote(&job, &info, peers);
            }
        });
        Ok(hash)
    }

    /// Metadata arrived: swap the magnet placeholder for a real torrent.
    fn promote(&self, job: &Arc<MagnetJob>, info: &[u8], peers: Vec<SocketAddr>) {
        let meta = match Metainfo::from_info_bytes(info, job.magnet.trackers.clone()) {
            Ok(meta) => meta,
            Err(e) => {
                job.state.lock().unwrap().error = Some(e.to_string());
                return;
            }
        };
        let hash = meta.info_hash;
        let bytes = meta.to_torrent_bytes();
        let control = *job.control.borrow();
        let mut torrents = self.inner.torrents.lock().unwrap();
        // Gone if the user removed the magnet while we were fetching.
        let Some(pos) = torrents.iter().position(|e| matches!(e, Entry::Magnet(m) if Arc::ptr_eq(m, job))) else {
            return;
        };
        if let Some(dir) = &self.inner.ctx.state_dir {
            let base = dir.join(hex(&hash));
            if let Err(e) = std::fs::write(base.with_extension("torrent"), &bytes) {
                job.state.lock().unwrap().error = Some(e.to_string());
                return;
            }
            let _ = std::fs::remove_file(base.with_extension("magnet"));
        }
        let t = self.spawn_torrent(meta, job.save_dir.clone(), None, control == Control::Pause, 0, &[], peers, Born { added: job.added, completed: 0, fresh: true });
        // A queued magnet stays queued as a torrent.
        if control == Control::Queued {
            t.control.send_replace(Control::Queued);
        }
        torrents[pos] = Entry::Torrent(t);
    }

    fn spawn_torrent(
        &self,
        meta: Metainfo,
        save_dir: PathBuf,
        have: Option<Bitfield>,
        paused: bool,
        uploaded: u64,
        skip: &[bool],
        peers: Vec<SocketAddr>,
        born: Born,
    ) -> Arc<Torrent> {
        let (mut t, need_check) = Torrent::new(meta, save_dir, have, paused, uploaded);
        t.added = born.added.into();
        t.completed_at = born.completed.into();
        t.fresh = born.fresh;
        if skip.contains(&true) {
            let done = {
                let mut st = t.state.lock().unwrap();
                st.set_skip(&t.meta, skip);
                st.is_done()
            };
            t.complete.send_replace(done && !need_check);
        }
        t.state.lock().unwrap().add_candidates(peers);
        let t = Arc::new(t);
        self.inner.rt.spawn(torrent::run(t.clone(), self.inner.ctx.clone(), need_check));
        t
    }

    /// `fresh` carries the raw file and save dir for a newly added torrent;
    /// `resume` the persisted state of a restored one.
    fn add(
        &self,
        meta: Metainfo,
        fresh: Option<(&[u8], AddOptions)>,
        resume: Option<Resume>,
        peers: Vec<SocketAddr>,
    ) -> Result<InfoHash, Error> {
        let hash = meta.info_hash;
        let mut torrents = self.inner.torrents.lock().unwrap();
        if torrents.iter().any(|e| e.hash() == &hash) {
            return Err(Error::Duplicate);
        }
        if let (Some((bytes, _)), Some(dir)) = (&fresh, &self.inner.ctx.state_dir) {
            std::fs::write(dir.join(format!("{}.torrent", hex(&hash))), bytes)?;
        }
        let new = Born { added: torrent::unix_now(), completed: 0, fresh: true };
        let (save_dir, paused, have, uploaded, seed_secs, skip, born) = match (fresh, resume) {
            (Some((_, o)), _) => (
                o.save_dir.unwrap_or_else(|| self.download_dir()),
                o.paused.unwrap_or_else(|| self.settings().start_paused),
                o.skip_check.then(|| Bitfield::full(meta.piece_count())),
                0,
                0,
                o.skip,
                new,
            ),
            (None, Some(r)) => {
                let have = r.have.and_then(|b| Bitfield::from_bytes(&b, meta.piece_count()));
                let skip = (0..meta.files.len()).map(|i| r.skip.contains(&i)).collect();
                (r.save_dir, r.paused, have, r.uploaded, r.seed_secs, skip, Born { added: r.added, completed: r.completed, fresh: false })
            }
            (None, None) => (self.download_dir(), false, None, 0, 0, Vec::new(), new),
        };
        let t = self.spawn_torrent(meta, save_dir, have, paused, uploaded, &skip, peers, born);
        t.seed_secs.store(seed_secs, Ordering::Relaxed);
        torrents.push(Entry::Torrent(t));
        drop(torrents);
        self.inner.queue_changed();
        Ok(hash)
    }

    fn entry(&self, hash: &InfoHash) -> Result<Entry, Error> {
        let torrents = self.inner.torrents.lock().unwrap();
        torrents.iter().find(|e| e.hash() == hash).cloned().ok_or(Error::NotFound)
    }

    fn persist(&self, entry: &Entry) {
        match entry {
            Entry::Torrent(t) => t.save_resume(&self.inner.ctx),
            // Keep the paused flag current, so a paused magnet stays paused
            // across a restart.
            Entry::Magnet(m) => {
                let Some(dir) = &self.inner.ctx.state_dir else { return };
                let path = dir.join(format!("{}.magnet", hex(&m.magnet.info_hash)));
                let Some(mut record) = std::fs::read(&path).ok().and_then(|b| Resume::decode(&b)) else { return };
                record.paused = *m.control.borrow() == Control::Pause;
                let _ = std::fs::write(&path, record.encode());
            }
        }
    }

    pub fn pause(&self, hash: &InfoHash) -> Result<(), Error> {
        let e = self.entry(hash)?;
        e.control().send_replace(Control::Pause);
        self.persist(&e);
        self.inner.requeue();
        Ok(())
    }

    pub fn resume(&self, hash: &InfoHash) -> Result<(), Error> {
        let e = self.entry(hash)?;
        match &e {
            Entry::Torrent(t) => {
                t.state.lock().unwrap().error = None;
                t.limit_reached.store(false, Ordering::Relaxed);
            }
            Entry::Magnet(m) => m.state.lock().unwrap().error = None,
        }
        e.control().send_replace(Control::Run);
        self.persist(&e);
        self.inner.requeue();
        Ok(())
    }

    /// Remove a torrent from the session, optionally deleting its data.
    pub fn remove(&self, hash: &InfoHash, delete_files: bool) -> Result<(), Error> {
        let entry = {
            let mut torrents = self.inner.torrents.lock().unwrap();
            let pos = torrents.iter().position(|e| e.hash() == hash).ok_or(Error::NotFound)?;
            torrents.remove(pos)
        };
        if let Entry::Torrent(t) = &entry {
            t.retire();
        }
        entry.control().send_replace(Control::Stop);
        self.inner.queue_changed();
        if let Some(dir) = &self.inner.ctx.state_dir {
            let base = dir.join(hex(hash));
            for ext in ["torrent", "resume", "magnet"] {
                let _ = std::fs::remove_file(base.with_extension(ext));
            }
        }
        if let Entry::Torrent(t) = entry {
            self.inner.rt.spawn(async move {
                // Let peer tasks wind down so no write races the cleanup.
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = tokio::task::spawn_blocking(move || {
                    if delete_files {
                        t.storage.delete_files();
                    } else {
                        t.storage.close();
                    }
                })
                .await;
            });
        }
        Ok(())
    }

    /// Manually offer a peer address to a torrent.
    pub fn add_peer(&self, hash: &InfoHash, addr: SocketAddr) -> Result<(), Error> {
        match self.entry(hash)? {
            Entry::Torrent(t) => t.state.lock().unwrap().add_candidates([addr]),
            Entry::Magnet(m) => m.add_candidates([addr]),
        }
        Ok(())
    }

    /// Snapshot of every torrent, in the order they were added.
    pub fn torrents(&self) -> Vec<TorrentStatus> {
        let torrents = self.inner.torrents.lock().unwrap().clone();
        torrents.iter().map(status).collect()
    }

    /// How each tracker of a torrent answered last. Empty for a magnet link
    /// that has no metadata yet: its trackers are only asked for peers.
    pub fn trackers(&self, hash: &InfoHash) -> Result<Vec<crate::TrackerStatus>, Error> {
        Ok(match self.entry(hash)? {
            Entry::Torrent(t) => t.trackers.lock().unwrap().clone(),
            Entry::Magnet(_) => Vec::new(),
        })
    }

    /// The peers a torrent is connected to, fastest first.
    pub fn peers(&self, hash: &InfoHash) -> Result<Vec<crate::PeerInfo>, Error> {
        Ok(match self.entry(hash)? {
            Entry::Torrent(t) => t.state.lock().unwrap().peer_list(t.meta.piece_count()),
            Entry::Magnet(_) => Vec::new(),
        })
    }

    pub fn status(&self, hash: &InfoHash) -> Result<TorrentStatus, Error> {
        Ok(status(&self.entry(hash)?))
    }

    /// Stop all torrents and flush resume data. Trackers get a best-effort
    /// "stopped"; give the runtime a moment before dropping it.
    pub fn shutdown(&self) {
        for e in self.inner.torrents.lock().unwrap().iter() {
            self.persist(e);
            e.control().send_replace(Control::Stop);
        }
        if let Some(dht) = &self.inner.ctx.dht {
            dht.shutdown();
        }
        // Ends the queue manager and removes the port mapping.
        self.inner.stop.send_replace(true);
    }

    /// Where resume data lives, if persistence is on.
    pub fn state_dir(&self) -> Option<PathBuf> {
        self.inner.ctx.state_dir.clone()
    }

    /// How long a torrent has been seeding, in total.
    pub fn seed_time(&self, hash: &InfoHash) -> Result<Duration, Error> {
        match self.entry(hash)? {
            Entry::Torrent(t) => Ok(Duration::from_secs(t.seed_secs.load(Ordering::Relaxed))),
            Entry::Magnet(_) => Ok(Duration::ZERO),
        }
    }

    /// Seeding limits for one torrent, overriding the session's. For each:
    /// `None` follows the session, `Some(None)` means no limit. Not
    /// persisted, and not available until a magnet link has its metadata.
    pub fn set_share_limits(
        &self,
        hash: &InfoHash,
        ratio: Option<Option<f64>>,
        seed_time: Option<Option<Duration>>,
    ) -> Result<(), Error> {
        let Entry::Torrent(t) = self.entry(hash)? else { return Err(Error::NotFound) };
        let ratio = match ratio {
            None => -2,
            Some(None) => -1,
            Some(Some(r)) => (r.max(0.0) * 1000.0) as i64,
        };
        let time = match seed_time {
            None => -2,
            Some(None) => -1,
            Some(Some(d)) => d.as_secs() as i64,
        };
        t.ratio_limit.store(ratio, Ordering::Relaxed);
        t.seed_limit.store(time, Ordering::Relaxed);
        Ok(())
    }

    /// Swap a torrent for a fresh one over the same metadata, keeping its
    /// place in the queue, its counters and its limits. `have` of `None`
    /// hashes the data again.
    fn respawn(&self, old: &Arc<Torrent>, save_dir: PathBuf, have: Option<Bitfield>, control: Control) -> Option<Arc<Torrent>> {
        let mut torrents = self.inner.torrents.lock().unwrap();
        let pos = torrents.iter().position(|e| matches!(e, Entry::Torrent(t) if Arc::ptr_eq(t, old)))?;
        // The old one must not write resume data over its successor's.
        old.retire();
        old.control.send_replace(Control::Stop);
        let skip = old.state.lock().unwrap().skip.clone();
        let uploaded = old.uploaded.load(Ordering::Relaxed);
        let born = Born { added: old.added.load(Ordering::Relaxed), completed: old.completed_at.load(Ordering::Relaxed), fresh: false };
        let t = self.spawn_torrent(old.meta.clone(), save_dir, have, control == Control::Pause, uploaded, &skip, Vec::new(), born);
        t.active_at.store(old.active_at.load(Ordering::Relaxed), Ordering::Relaxed);
        if control == Control::Queued {
            t.control.send_replace(Control::Queued);
        }
        t.seed_secs.store(old.seed_secs.load(Ordering::Relaxed), Ordering::Relaxed);
        t.ratio_limit.store(old.ratio_limit.load(Ordering::Relaxed), Ordering::Relaxed);
        t.seed_limit.store(old.seed_limit.load(Ordering::Relaxed), Ordering::Relaxed);
        t.down_limit.set_rate(old.down_limit.rate());
        t.up_limit.set_rate(old.up_limit.rate());
        t.limit_reached.store(old.limit_reached.load(Ordering::Relaxed), Ordering::Relaxed);
        torrents[pos] = Entry::Torrent(t.clone());
        Some(t)
    }

    /// Hash the torrent's data again and keep only what verifies. Does
    /// nothing while a check or a move is already under way.
    pub fn recheck(&self, hash: &InfoHash) -> Result<(), Error> {
        let Entry::Torrent(t) = self.entry(hash)? else { return Ok(()) };
        if t.state.lock().unwrap().checking || t.moving.load(Ordering::Relaxed) {
            return Ok(());
        }
        let control = *t.control.borrow();
        self.respawn(&t, t.save_dir.clone(), None, control);
        self.inner.requeue();
        Ok(())
    }

    /// Move a torrent's files to another folder and carry on from there.
    /// The move runs in the background ([`TorrentState::Moving`]); if it
    /// fails the files stay where they were and the torrent shows the error.
    /// Not available until a magnet link has its metadata.
    pub fn set_location(&self, hash: &InfoHash, dir: PathBuf) -> Result<(), Error> {
        let Entry::Torrent(t) = self.entry(hash)? else {
            return Err(Error::Io(std::io::Error::other("a magnet link cannot be moved until its metadata has arrived")));
        };
        if dir == t.save_dir {
            return Ok(());
        }
        if t.state.lock().unwrap().checking || t.moving.swap(true, Ordering::Relaxed) {
            return Err(Error::Io(std::io::Error::other("the torrent is busy; try again when it has finished checking or moving")));
        }
        let control = *t.control.borrow();
        // Keep what is known about the data before the peers are let go.
        t.save_resume(&self.inner.ctx);
        t.control.send_replace(Control::Stop);
        let session = self.clone();
        self.inner.rt.spawn(async move {
            // Let peer tasks wind down so no write races the move.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let (t2, to) = (t.clone(), dir.clone());
            let moved = tokio::task::spawn_blocking(move || t2.storage.move_to(&to)).await;
            let have = t.state.lock().unwrap().have.clone();
            let (place, error) = match moved {
                Ok(Ok(())) => (dir, None),
                Ok(Err(e)) => (t.save_dir.clone(), Some(format!("could not move the files: {e}"))),
                Err(e) => (t.save_dir.clone(), Some(format!("could not move the files: {e}"))),
            };
            if let Some(new) = session.respawn(&t, place, Some(have), control) {
                new.state.lock().unwrap().error = error;
                new.save_resume(&session.inner.ctx);
            }
            session.inner.requeue();
        });
        Ok(())
    }

    /// Speed limits for one torrent in bytes per second, on top of the
    /// session's; 0 is none. Not persisted, and not available until a
    /// magnet link has its metadata.
    pub fn set_rate_limits(&self, hash: &InfoHash, down: u64, up: u64) -> Result<(), Error> {
        let Entry::Torrent(t) = self.entry(hash)? else { return Err(Error::NotFound) };
        t.down_limit.set_rate(down);
        t.up_limit.set_rate(up);
        Ok(())
    }

    /// Whether the router forwards the listening port (UPnP).
    pub fn port_forward(&self) -> PortForward {
        self.inner.ctx.port_forward.lock().unwrap().clone()
    }

    /// Move a torrent within the queue; the order decides who gets the
    /// active slots when queueing is on.
    pub fn move_in_queue(&self, hash: &InfoHash, to: QueueMove) -> Result<(), Error> {
        {
            let mut torrents = self.inner.torrents.lock().unwrap();
            let pos = torrents.iter().position(|e| e.hash() == hash).ok_or(Error::NotFound)?;
            let last = torrents.len() - 1;
            let target = match to {
                QueueMove::Top => 0,
                QueueMove::Up => pos.saturating_sub(1),
                QueueMove::Down => (pos + 1).min(last),
                QueueMove::Bottom => last,
            };
            let e = torrents.remove(pos);
            torrents.insert(target, e);
        }
        self.inner.queue_changed();
        Ok(())
    }
}

impl Inner {
    /// Silence the DHT and µTP while nothing may bypass the proxy, and
    /// µTP while the settings leave it out.
    fn quiet_dht(&self) {
        let proxy_only = self.ctx.live.proxy_only();
        if let Some(dht) = &self.ctx.dht {
            dht.set_quiet(proxy_only);
        }
        if let Some(utp) = &self.ctx.utp {
            utp.set_accepting(!proxy_only && self.ctx.live.transport() != Transport::Tcp);
            // Behind a proxy our address answers nothing; otherwise a peer
            // that is told no can try TCP without waiting.
            utp.set_silent(proxy_only);
        }
    }

    /// The queue's membership or order changed: remember it and re-evaluate.
    fn queue_changed(&self) {
        if let Some(dir) = &self.ctx.state_dir {
            let order: String = self.torrents.lock().unwrap().iter().map(|e| hex(e.hash()) + "\n").collect();
            let path = dir.join("queue.txt");
            let _ = if order.is_empty() { std::fs::remove_file(path) } else { std::fs::write(path, order) };
        }
        self.requeue();
    }

    /// Hand out the active slots in queue order: downloads first, then
    /// seeds. Paused torrents are never touched.
    fn requeue(&self) {
        let (on, max_down, max_up, max_total) = {
            let s = self.ctx.live.settings.lock().unwrap();
            (s.queueing, s.max_active_downloads, s.max_active_uploads, s.max_active_torrents)
        };
        let room = |used: usize, max: usize| max == 0 || used < max;
        let torrents = self.torrents.lock().unwrap();
        let (mut down, mut up) = (0, 0);
        for seeds in [false, true] {
            for e in torrents.iter() {
                if !matches!(*e.control().borrow(), Control::Run | Control::Queued) {
                    continue;
                }
                let seeding = match e {
                    Entry::Torrent(t) => {
                        let st = t.state.lock().unwrap();
                        st.is_done() && !st.checking
                    }
                    Entry::Magnet(_) => false,
                };
                if seeding != seeds {
                    continue;
                }
                let run = !on || (room(down + up, max_total) && if seeds { room(up, max_up) } else { room(down, max_down) });
                if run {
                    *(if seeds { &mut up } else { &mut down }) += 1;
                }
                let want = if run { Control::Run } else { Control::Queued };
                e.control().send_if_modified(|c| {
                    let change = matches!(*c, Control::Run | Control::Queued) && *c != want;
                    if change {
                        *c = want;
                    }
                    change
                });
            }
        }
    }

    fn find_torrent(&self, hash: &InfoHash) -> Option<Arc<Torrent>> {
        self.torrents.lock().unwrap().iter().find_map(|e| match e {
            Entry::Torrent(t) if &t.meta.info_hash == hash => Some(t.clone()),
            _ => None,
        })
    }
}

fn status(entry: &Entry) -> TorrentStatus {
    match entry {
        Entry::Torrent(t) => torrent_status(t),
        Entry::Magnet(m) => magnet_status(m),
    }
}

fn magnet_status(m: &MagnetJob) -> TorrentStatus {
    let st = m.state.lock().unwrap();
    let state = if st.error.is_some() {
        TorrentState::Error
    } else if *m.control.borrow() == Control::Queued {
        TorrentState::Queued
    } else if *m.control.borrow() != Control::Run {
        TorrentState::Paused
    } else {
        TorrentState::Metadata
    };
    TorrentStatus {
        info_hash: m.magnet.info_hash,
        name: m.magnet.name.clone().unwrap_or_else(|| hex(&m.magnet.info_hash)),
        save_dir: m.save_dir.clone(),
        state,
        error: st.error.clone(),
        total_size: 0,
        completed: 0,
        progress: 0.0,
        down_rate: 0,
        up_rate: 0,
        downloaded: 0,
        uploaded: 0,
        peers: st.active,
        seeds: 0,
        eta: None,
        down_limit: 0,
        up_limit: 0,
        limit_reached: false,
        added_on: m.added,
        completed_on: 0,
        last_activity: 0,
        seed_secs: 0,
        tracker: m.magnet.trackers.first().cloned().unwrap_or_default(),
    }
}

fn torrent_status(t: &Torrent) -> TorrentStatus {
    let control = *t.control.borrow();
    let st = t.state.lock().unwrap();
    // Sizes and progress cover the files selected for download.
    let total = st.wanted_bytes;
    let complete = st.is_done();
    let state = if t.moving.load(Ordering::Relaxed) {
        TorrentState::Moving
    } else if st.checking {
        TorrentState::Checking
    } else if st.error.is_some() {
        TorrentState::Error
    } else if control == Control::Queued {
        TorrentState::Queued
    } else if control != Control::Run {
        TorrentState::Paused
    } else if complete {
        TorrentState::Seeding
    } else {
        TorrentState::Downloading
    };
    let progress = if st.checking {
        st.checked as f32 / t.meta.piece_count() as f32
    } else {
        st.wanted_have as f32 / total as f32
    };
    let down_rate = t.down_rate.load(Ordering::Relaxed);
    let eta = (state == TorrentState::Downloading && down_rate > 0)
        .then(|| Duration::from_secs((total - st.wanted_have) / down_rate));
    TorrentStatus {
        info_hash: t.meta.info_hash,
        name: t.meta.name.clone(),
        save_dir: t.save_dir.clone(),
        state,
        error: st.error.clone(),
        total_size: total,
        completed: st.wanted_have,
        progress,
        down_rate,
        up_rate: t.up_rate.load(Ordering::Relaxed),
        downloaded: t.downloaded.load(Ordering::Relaxed),
        uploaded: t.uploaded.load(Ordering::Relaxed),
        peers: st.peers.len(),
        seeds: st.peers.values().filter(|p| p.seed).count(),
        eta,
        down_limit: t.down_limit.rate(),
        up_limit: t.up_limit.rate(),
        limit_reached: t.limit_reached.load(Ordering::Relaxed),
        added_on: t.added.load(Ordering::Relaxed),
        completed_on: t.completed_at.load(Ordering::Relaxed),
        last_activity: t.active_at.load(Ordering::Relaxed),
        seed_secs: t.seed_secs.load(Ordering::Relaxed),
        tracker: t.meta.trackers.first().cloned().unwrap_or_default(),
    }
}

/// Slots free up on their own (a download finishes, a seed hits its
/// limit), so the queue is re-evaluated every second as well.
async fn queue_loop(inner: std::sync::Weak<Inner>, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = stop.changed() => return,
        }
        let Some(inner) = inner.upgrade() else { return };
        inner.requeue();
    }
}

async fn accept_loop(inner: Arc<Inner>, listener: std::net::TcpListener) {
    let Ok(listener) = TcpListener::from_std(listener) else { return };
    loop {
        let Ok((stream, addr)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        if inner.ctx.live.transport() != Transport::Utp {
            incoming(&inner, Io::Tcp(stream), addr);
        }
    }
}

async fn utp_accept_loop(inner: Arc<Inner>, mut accepted: tokio::sync::mpsc::Receiver<(UtpStream, SocketAddr)>) {
    while let Some((stream, addr)) = accepted.recv().await {
        incoming(&inner, Io::Utp(stream), addr);
    }
}

/// Read a UDP socket that the DHT and µTP share: bencoded dictionaries are
/// the DHT's, the rest is µTP's.
async fn udp_loop(sock: Arc<tokio::net::UdpSocket>, dht: Option<tokio::sync::mpsc::Sender<(Vec<u8>, SocketAddr)>>, utp: Utp) {
    let mut buf = vec![0u8; 4096];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, addr)) if buf[..n].first() == Some(&b'd') => {
                if let Some(dht) = &dht {
                    // A full queue drops the datagram, as UDP may anyway.
                    let _ = dht.try_send((buf[..n].to_vec(), addr));
                }
            }
            Ok((n, addr)) => utp.on_packet(&sock, &buf[..n], addr),
            // Windows reports ICMP port-unreachable as a receive error.
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
}

/// A peer has connected to us.
fn incoming(inner: &Arc<Inner>, stream: Io, addr: SocketAddr) {
    // Accepting would show peers our address, not the proxy's.
    if inner.ctx.live.proxy_only() || inner.ctx.live.refuse(addr.ip()) {
        return;
    }
    let inner = inner.clone();
    tokio::spawn(async move {
        let hashes: Vec<InfoHash> = inner.torrents.lock().unwrap().iter().map(|e| *e.hash()).collect();
        let policy = inner.ctx.live.encryption();
        let Ok(Ok((mut stream, hs))) = timeout(Duration::from_secs(10), crate::mse::accept(stream, policy, &hashes)).await else {
            return;
        };
        let Some(t) = inner.find_torrent(&hs.info_hash) else { return };
        if hs.peer_id == inner.ctx.peer_id || *t.control.borrow() != Control::Run {
            return;
        }
        {
            let st = t.state.lock().unwrap();
            if st.checking || !inner.ctx.live.has_room(st.peers.len()) {
                return;
            }
        }
        let reply = Handshake::encode(&t.meta.info_hash, &inner.ctx.peer_id);
        if stream.send(&reply).await.is_err() {
            return;
        }
        peer::run_peer(t, inner.ctx.clone(), stream, addr, &hs, false).await;
    });
}

/// A socket bound for listening on `addr`, as `std` would bind it, except
/// that on Windows nobody else may hold the port on any address. Windows
/// otherwise lets our `0.0.0.0:port` share the number with another program's
/// `127.0.0.1:port` (or one on the LAN address), and then delivers what is
/// sent to that address to the other program: the bind succeeds and the
/// socket hears nothing. Refused instead, the caller picks another port.
fn bind_socket(addr: SocketAddr, kind: socket2::Type) -> std::io::Result<socket2::Socket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let protocol = if kind == Type::STREAM { Protocol::TCP } else { Protocol::UDP };
    let sock = Socket::new(Domain::for_address(addr), kind, Some(protocol))?;
    if addr.is_ipv6() {
        // IPv6 only, so that it does not collide with the IPv4 socket on
        // systems where an IPv6 socket would otherwise take both.
        sock.set_only_v6(true)?;
    }
    #[cfg(windows)]
    sock.set_exclusive_address(true)?;
    #[cfg(unix)]
    if kind == Type::STREAM {
        sock.set_reuse_address(true)?;
    }
    sock.bind(&addr.into())?;
    if kind == Type::STREAM {
        sock.listen(1024)?;
    }
    Ok(sock)
}

/// IPv6 companions to the IPv4 sockets, on the same port numbers: a peer
/// listener and, for the DHT, a UDP socket. Either may be missing, when
/// the machine has no IPv6 or the port is taken there.
fn bind_v6(tcp_port: u16, udp_port: Option<u16>) -> (Option<std::net::TcpListener>, Option<std::net::UdpSocket>) {
    use socket2::Type;
    let any = |port: u16| SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
    let tcp = bind_socket(any(tcp_port), Type::STREAM)
        .and_then(|sock| {
            sock.set_nonblocking(true)?;
            Ok(std::net::TcpListener::from(sock))
        })
        .ok();
    let udp = udp_port.and_then(|port| bind_socket(any(port), Type::DGRAM).ok()).map(std::net::UdpSocket::from);
    (tcp, udp)
}

/// Bind the peer listener and, with `want_udp`, the DHT socket on the same
/// port number. A free TCP port says nothing about UDP (browsers hold plenty
/// of ephemeral UDP ports), so a clash picks a new pair instead of silently
/// running without the DHT. As a last resort the DHT gets a port of its own:
/// announces carry the TCP port explicitly, so the two need not match.
fn bind_ports(wanted: u16, want_udp: bool) -> std::io::Result<(std::net::TcpListener, Option<std::net::UdpSocket>)> {
    use socket2::Type;
    use std::net::{Ipv4Addr, TcpListener, UdpSocket};
    let any = |port: u16| SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let udp_on = |port: u16| bind_socket(any(port), Type::DGRAM).map(UdpSocket::from);
    let mut fallback = None;
    for attempt in 0..16 {
        let port = if attempt == 0 { wanted } else { 0 };
        let listener = match bind_socket(any(port), Type::STREAM) {
            Ok(l) => TcpListener::from(l),
            Err(_) if attempt == 0 && wanted != 0 => continue,
            Err(e) => return Err(e),
        };
        if !want_udp {
            return Ok((listener, None));
        }
        match udp_on(listener.local_addr()?.port()) {
            Ok(udp) => return Ok((listener, Some(udp))),
            // Keep the configured TCP port if only UDP is taken.
            Err(_) if attempt == 0 && wanted != 0 => {
                return Ok((listener, udp_on(0).ok()));
            }
            Err(_) => fallback = Some(listener),
        }
    }
    let listener = fallback.ok_or_else(|| std::io::Error::other("no free port"))?;
    Ok((listener, udp_on(0).ok()))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Windows hands out `0.0.0.0:port` while another program holds
    /// `127.0.0.1:port`, and then gives that program what is sent to
    /// loopback. A session must not end up on such a port.
    #[test]
    fn a_port_someone_holds_on_one_address_is_not_taken() {
        let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = other.local_addr().unwrap().port();
        assert!(bind_socket(SocketAddr::from(([0, 0, 0, 0], port)), socket2::Type::DGRAM).is_err());

        // Asked for that port, the session keeps it for TCP if it can and
        // moves the UDP side elsewhere, rather than going deaf.
        if let Ok((listener, udp)) = bind_ports(port, true) {
            let udp_port = udp.unwrap().local_addr().unwrap().port();
            assert_ne!(udp_port, port);
            drop(listener);
        }

        // And once ours, nobody takes it from under us.
        // The two usually share a number, but the UDP side may have had to
        // take its own: ask each for the port it really has.
        let (listener, udp) = bind_ports(0, true).unwrap();
        let udp_port = udp.as_ref().unwrap().local_addr().unwrap().port();
        let tcp_port = listener.local_addr().unwrap().port();
        assert!(std::net::UdpSocket::bind(("127.0.0.1", udp_port)).is_err());
        assert!(std::net::TcpListener::bind(("127.0.0.1", tcp_port)).is_err());
    }
}
