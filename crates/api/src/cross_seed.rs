//! Cross-seeding: seed the same data for another torrent of the same release
//! (typically from another tracker) without downloading or copying it.
//!
//! A candidate `.torrent` is matched file by file against a torrent that is
//! already complete. If the layout is identical the candidate simply shares
//! the folder; otherwise a tree of hard links gives it the names it expects.
//! Either way the candidate is added paused and its data is hashed first:
//! it only starts if every piece verifies, and is taken out again if not.
//! Nothing is ever downloaded into files that belong to another torrent.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ferrite_engine::{AddOptions, InfoHash, Metainfo, TorrentFile, TorrentState, hex};
use serde_json::{Value, json};

use crate::Controller;

/// The tag given to every torrent added by cross-seeding.
pub const TAG: &str = "cross-seed";

/// How a candidate torrent can use the data of an existing one.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Same paths and sizes: share the save directory as it is.
    Direct,
    /// Same content under other names: for each of the candidate's files
    /// (by index), the path of the existing file to link it to, relative to
    /// the existing torrent's save directory. `None` for empty files.
    Linked(Vec<Option<PathBuf>>),
}

/// Why a candidate cannot be cross-seeded from a torrent.
#[derive(Debug, PartialEq)]
pub enum Mismatch {
    /// A file of the candidate has no counterpart of that size.
    NoCounterpart(PathBuf),
    /// The candidate is the very same torrent.
    Same,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mismatch::NoCounterpart(p) => write!(f, "nothing matches the file {}", p.display()),
            Mismatch::Same => write!(f, "that is the same torrent"),
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// Match every file of `candidate` to a file of the existing torrent.
/// Sizes must be equal; among files of one size the same name wins, then
/// the same extension, then the order they come in. Each existing file is
/// used once. Whether the content is really the same is settled later, by
/// hashing.
pub fn plan(candidate: &Metainfo, existing: &[TorrentFile]) -> Result<Plan, Mismatch> {
    let direct = candidate.files.len() == existing.len()
        && candidate.files.iter().zip(existing).all(|(c, e)| c.path == e.path && c.length == e.length);
    if direct {
        return Ok(Plan::Direct);
    }
    let ext = |p: &Path| p.extension().map(|e| e.to_string_lossy().to_lowercase());
    let mut used: HashSet<usize> = HashSet::new();
    let mut links: Vec<Option<PathBuf>> = vec![None; candidate.files.len()];
    // The surest pairs first, so that a file is not taken by a weaker match
    // before the one it belongs to has had its turn.
    for rank in 0..3 {
        for (n, c) in candidate.files.iter().enumerate() {
            if c.length == 0 || links[n].is_some() {
                continue;
            }
            let found = existing.iter().enumerate().find(|(i, e)| {
                e.length == c.length
                    && !e.skipped
                    && !used.contains(i)
                    && match rank {
                        0 => file_name(&e.path) == file_name(&c.path),
                        1 => ext(&e.path) == ext(&c.path),
                        _ => true,
                    }
            });
            if let Some((i, e)) = found {
                used.insert(i);
                links[n] = Some(e.path.clone());
            }
        }
    }
    if let Some(n) = (0..links.len()).find(|&n| candidate.files[n].length > 0 && links[n].is_none()) {
        return Err(Mismatch::NoCounterpart(candidate.files[n].path.clone()));
    }
    Ok(Plan::Linked(links))
}

/// Where the links for a candidate go: a folder of its own under `root`.
fn link_dir(root: &Path, candidate: &Metainfo) -> PathBuf {
    root.join(&hex(&candidate.info_hash)[..12])
}

/// Build the tree of hard links. On any failure what was made is removed.
fn make_links(from: &Path, to: &Path, candidate: &Metainfo, links: &[Option<PathBuf>]) -> std::io::Result<()> {
    let result = (|| {
        for (file, link) in candidate.files.iter().zip(links) {
            let target = to.join(&file.path);
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir)?;
            }
            match link {
                Some(existing) => std::fs::hard_link(from.join(existing), &target)?,
                None => drop(std::fs::File::create(&target)?),
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(to);
    }
    result
}

impl Controller {
    /// Add `torrent` (the bytes of a `.torrent` file) to seed the data of
    /// the complete torrent `source`. The new torrent is checked first and
    /// only starts once all of it verifies; see [`Controller::tick`].
    pub fn cross_seed(&self, source: &InfoHash, torrent: &[u8]) -> Result<Value, String> {
        let candidate = Metainfo::from_bytes(torrent).map_err(|e| e.to_string())?;
        if &candidate.info_hash == source {
            return Err(Mismatch::Same.to_string());
        }
        if self.session.status(&candidate.info_hash).is_ok() {
            return Err("that torrent is already in Ferrite".into());
        }
        let status = self.session.status(source).map_err(|e| e.to_string())?;
        let files = self.session.files(source).map_err(|e| e.to_string())?;
        let complete = status.total_size > 0
            && status.completed == status.total_size
            && !matches!(status.state, TorrentState::Checking | TorrentState::Moving | TorrentState::Metadata)
            && self.pending_move(source).is_none();
        if !complete {
            return Err("the existing torrent must be complete (and in its save path) before it can be cross-seeded".into());
        }
        let plan = plan(&candidate, &files).map_err(|e| e.to_string())?;
        let (save_dir, mode) = match &plan {
            Plan::Direct => (status.save_dir.clone(), "direct"),
            Plan::Linked(links) => {
                let root = self.config().cross_seed.link_dir.clone();
                let dir = link_dir(&root, &candidate);
                if dir.exists() {
                    return Err(format!("{} already exists", dir.display()));
                }
                make_links(&status.save_dir, &dir, &candidate, links).map_err(|e| {
                    format!(
                        "could not link the files into {} ({e}); hard links need the folder for links \
                         (cross_seed.link_dir) to be on the same volume as the data",
                        dir.display()
                    )
                })?;
                (dir, "linked")
            }
        };
        let options = AddOptions { save_dir: Some(save_dir.clone()), paused: Some(true), ..AddOptions::default() };
        let hash = match self.session.add_torrent_with(torrent, options) {
            Ok(hash) => hash,
            Err(e) => {
                if mode == "linked" {
                    let _ = std::fs::remove_dir_all(&save_dir);
                }
                return Err(e.to_string());
            }
        };
        let category = self.category_of(source);
        self.edit_label(&hash, |l| {
            l.cross_of = hex(source);
            l.pending = mode.to_string();
            l.category = category;
            l.tags.insert(TAG.to_string());
        });
        Ok(json!({
            "hash": hex(&hash),
            "name": candidate.name,
            "mode": mode,
            "save_path": save_dir.to_string_lossy(),
            "state": "checking",
        }))
    }

    /// Cross-seeds that have been checked either start or go away again.
    pub(crate) fn settle_cross_seeds(&self) {
        let pending: Vec<(String, String)> = {
            let labels = self.labels.lock().unwrap();
            labels.torrents.iter().filter(|(_, l)| !l.pending.is_empty()).map(|(h, l)| (h.clone(), l.pending.clone())).collect()
        };
        if pending.is_empty() {
            return;
        }
        for t in self.session.torrents() {
            let Some((_, mode)) = pending.iter().find(|(h, _)| *h == hex(&t.info_hash)) else { continue };
            if matches!(t.state, TorrentState::Checking | TorrentState::Metadata) {
                continue;
            }
            if t.total_size > 0 && t.completed == t.total_size {
                self.edit_label(&t.info_hash, |l| l.pending.clear());
                let _ = self.session.resume(&t.info_hash);
            } else {
                // Not the same data after all. In a tree of links, deleting
                // removes only the links; a shared folder is left alone.
                let _ = self.session.remove(&t.info_hash, mode == "linked");
                if mode == "linked" {
                    let dir = t.save_dir.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        let _ = std::fs::remove_dir(&dir);
                    });
                }
                self.edit_label(&t.info_hash, |l| l.pending.clear());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrite_engine::create_torrent;

    fn files(list: &[(&str, u64)]) -> Vec<TorrentFile> {
        list.iter().map(|(p, n)| TorrentFile { path: PathBuf::from(p), length: *n, skipped: false, completed: *n }).collect()
    }

    #[test]
    fn plans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Show.S01");
        std::fs::create_dir_all(root.join("Extras")).unwrap();
        std::fs::write(root.join("e1.mkv"), vec![1u8; 5000]).unwrap();
        std::fs::write(root.join("e2.mkv"), vec![2u8; 5000]).unwrap();
        std::fs::write(root.join("Extras").join("notes.txt"), vec![3u8; 70]).unwrap();
        let meta = Metainfo::from_bytes(&create_torrent(&root, 16384, &[]).unwrap()).unwrap();
        let own: Vec<(String, u64)> = meta.files.iter().map(|f| (f.path.to_string_lossy().into_owned(), f.length)).collect();
        let own: Vec<(&str, u64)> = own.iter().map(|(p, n)| (p.as_str(), *n)).collect();

        assert_eq!(plan(&meta, &files(&own)), Ok(Plan::Direct));

        // Renamed folder and files: same sizes pair up by name, then by order.
        let other = files(&[("show.s01.other/E2.MKV", 5000), ("show.s01.other/first.mkv", 5000), ("show.s01.other/readme.txt", 70)]);
        let Ok(Plan::Linked(links)) = plan(&meta, &other) else { panic!("expected links") };
        let by_name = |name: &str| {
            let i = meta.files.iter().position(|f| f.path.ends_with(name)).unwrap();
            links[i].clone().unwrap()
        };
        assert_eq!(by_name("e2.mkv"), PathBuf::from("show.s01.other/E2.MKV"));
        assert_eq!(by_name("e1.mkv"), PathBuf::from("show.s01.other/first.mkv"));
        assert_eq!(by_name("notes.txt"), PathBuf::from("show.s01.other/readme.txt"));

        // A file with no counterpart, or one that was not downloaded, rules it out.
        assert!(matches!(plan(&meta, &files(&[("a/e1.mkv", 5000), ("a/e2.mkv", 5000)])), Err(Mismatch::NoCounterpart(_))));
        let mut partial = other.clone();
        partial[2].skipped = true;
        assert!(plan(&meta, &partial).is_err());
        // One existing file cannot stand in for two.
        assert!(plan(&meta, &files(&[("a/e1.mkv", 5000), ("a/notes.txt", 70)])).is_err());
    }
}

/// How long the background worker rests between two searches.
const SEARCH_SPACING: std::time::Duration = std::time::Duration::from_secs(30);
/// How many past searches are remembered for `cross_seed.history`.
const HISTORY: usize = 50;

impl Controller {
    /// Note the torrents that have just completed, so the background worker
    /// searches the indexers for them (if that is switched on). Torrents
    /// that were already complete when Ferrite started are left alone.
    pub(crate) fn queue_completed(&self) {
        let cfg = self.config();
        let wanted = cfg.cross_seed.on_complete && !indexers(&cfg.cross_seed.indexers).is_empty();
        let complete: Vec<InfoHash> = self
            .session
            .torrents()
            .iter()
            .filter(|t| t.total_size > 0 && t.completed == t.total_size && t.state == TorrentState::Seeding)
            .map(|t| t.info_hash)
            .collect();
        let mut auto = self.auto.lock().unwrap();
        let first_look = !auto.started;
        auto.started = true;
        for hash in complete {
            if !auto.seen.insert(hash) || first_look || !wanted {
                continue;
            }
            // Not the cross-seeds themselves, and not while still in the
            // folder for incomplete torrents.
            let label = self.label(&hash);
            if !label.cross_of.is_empty() {
                continue;
            }
            if !label.move_to.is_empty() {
                auto.seen.remove(&hash);
                continue;
            }
            auto.queue.push(hash);
        }
    }

    /// Start the thread that searches for cross-seeds of newly completed
    /// torrents. It ends when the controller is dropped.
    pub fn start_background(self: &std::sync::Arc<Self>) {
        // The feeds have a thread of their own, so that a slow indexer
        // does not hold them up, nor they it.
        let weak = std::sync::Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ferrite-rss".into()).spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let Some(ctrl) = weak.upgrade() else { return };
                if ctrl.rss_due() {
                    let _ = ctrl.rss_refresh(None);
                }
            }
        });
        let weak = std::sync::Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ferrite-cross-seed".into()).spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let Some(ctrl) = weak.upgrade() else { return };
                let next = {
                    let mut auto = ctrl.auto.lock().unwrap();
                    if auto.queue.is_empty() { None } else { Some(auto.queue.remove(0)) }
                };
                let Some(hash) = next else { continue };
                let outcome = match ctrl.cross_seed_search(&hash) {
                    Ok(report) => report,
                    Err(e) => json!({ "hash": hex(&hash), "error": e }),
                };
                {
                    let mut auto = ctrl.auto.lock().unwrap();
                    auto.history.push(outcome);
                    let extra = auto.history.len().saturating_sub(HISTORY);
                    auto.history.drain(..extra);
                }
                drop(ctrl);
                std::thread::sleep(SEARCH_SPACING);
            }
        });
    }

    /// What the automatic searches found, oldest first.
    pub fn cross_seed_history(&self) -> Vec<Value> {
        self.auto.lock().unwrap().history.clone()
    }
}

/// State of the automatic cross-seed search.
#[derive(Default)]
pub(crate) struct Auto {
    started: bool,
    seen: HashSet<InfoHash>,
    queue: Vec<InfoHash>,
    history: Vec<Value>,
}

// ---- searching indexers (Torznab, as served by Prowlarr and Jackett) -------

/// One search result of an indexer.
#[derive(Debug, PartialEq)]
pub struct Release {
    pub title: String,
    /// Where the `.torrent` is downloaded from.
    pub link: String,
    pub size: Option<u64>,
    pub info_hash: Option<String>,
}

pub(crate) fn unescape(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_prefix("<![CDATA[").and_then(|t| t.strip_suffix("]]>")).unwrap_or(text);
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The text of the first `<name>…</name>` in `xml`.
pub(crate) fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let mut from = 0;
    loop {
        let start = from + xml[from..].find(&open)?;
        let after = &xml[start + open.len()..];
        // Not a longer name that merely starts the same.
        if !after.starts_with(['>', ' ', '/']) {
            from = start + open.len();
            continue;
        }
        let body = start + open.len() + after.find('>')? + 1;
        let end = body + xml[body..].find(&format!("</{name}>"))?;
        return Some(&xml[body..end]);
    }
}

/// The value of `attr="…"` inside the first tag that contains `marker`.
pub(crate) fn attribute(xml: &str, marker: &str, attr: &str) -> Option<String> {
    let at = xml.find(marker)?;
    let start = xml[..=at].rfind('<')?;
    let tag = &xml[start..start + xml[start..].find('>')?];
    let key = format!("{attr}=\"");
    let value = tag.find(&key)? + key.len();
    Some(unescape(&tag[value..value + tag[value..].find('"')?]))
}

/// Read a Torznab (RSS) search response.
pub fn parse_releases(xml: &str) -> Vec<Release> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<item") {
        let Some(len) = rest[start..].find("</item>") else { break };
        let item = &rest[start..start + len];
        rest = &rest[start + len + 7..];
        let link = attribute(item, "<enclosure", "url").or_else(|| element(item, "link").map(unescape));
        let (Some(title), Some(link)) = (element(item, "title").map(unescape), link) else { continue };
        let size = attribute(item, "name=\"size\"", "value")
            .or_else(|| element(item, "size").map(unescape))
            .or_else(|| attribute(item, "<enclosure", "length"))
            .and_then(|s| s.trim().parse().ok());
        let info_hash = attribute(item, "name=\"infohash\"", "value").map(|h| h.to_lowercase()).filter(|h| h.len() == 40);
        out.push(Release { title, link, size, info_hash });
    }
    out
}

/// The indexer URLs from the settings, one per line or comma.
pub fn indexers(text: &str) -> Vec<String> {
    text.split([',', '\n', ' ']).map(str::trim).filter(|u| u.starts_with("http://") || u.starts_with("https://")).map(str::to_string).collect()
}

/// An indexer URL without its key, for showing to people and programs.
pub fn redact(url: &str) -> String {
    let Some(at) = url.to_ascii_lowercase().find("apikey=") else { return url.to_string() };
    let end = url[at..].find('&').map_or(url.len(), |n| at + n);
    format!("{}apikey=…{}", &url[..at], &url[end..])
}

fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// The largest `.torrent` an indexer may hand us.
const MAX_TORRENT_BYTES: usize = 16 << 20;
/// How many results of one indexer are looked at.
const MAX_CANDIDATES: usize = 8;

/// Blocking HTTP downloads of feeds and `.torrent` files. It has a runtime
/// of its own, so it works on any thread that is free to block.
pub(crate) struct Fetcher {
    rt: tokio::runtime::Runtime,
    http: reqwest::Client,
}

/// What went wrong with a request, in words that say what to look at.
/// Never includes the URL, which may carry a key.
fn explain(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "the server did not answer in time".to_string()
    } else if e.is_connect() {
        "could not connect to the server".to_string()
    } else {
        e.without_url().to_string()
    }
}

impl Fetcher {
    pub fn new() -> Result<Fetcher, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .user_agent(concat!("ferrite/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Fetcher { rt, http })
    }

    /// The body at `url`. Errors never include the URL, which may carry a key.
    pub fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        self.rt.block_on(async {
            let res = self.http.get(url).send().await.map_err(explain)?;
            if !res.status().is_success() {
                return Err(format!("HTTP {}", res.status().as_u16()));
            }
            let bytes = res.bytes().await.map_err(explain)?;
            if bytes.len() > MAX_TORRENT_BYTES {
                return Err("the response is too large".to_string());
            }
            Ok(bytes.to_vec())
        })
    }
}

/// What an announced release led to.
#[derive(Debug, PartialEq)]
pub enum Announced {
    /// Cross-seeded: the new torrent, as `torrents.cross_seed` returns it.
    Added(Value),
    /// The release is here but still downloading: worth asking again later.
    Incomplete,
    /// Nothing here is that release.
    NoMatch,
}

/// A release name with the differences trackers introduce taken out:
/// case, the separator between words, and a video file's extension.
pub fn release_key(name: &str) -> String {
    let lower = name.trim().to_lowercase();
    let stem = [".mkv", ".mp4", ".avi", ".m4v", ".ts"].iter().find_map(|ext| lower.strip_suffix(ext)).unwrap_or(&lower);
    let mut key = String::with_capacity(stem.len());
    for c in stem.chars() {
        if c.is_alphanumeric() {
            key.push(c);
        } else if !key.ends_with('.') && !key.is_empty() {
            key.push('.');
        }
    }
    key.trim_end_matches('.').to_string()
}

impl Controller {
    /// A release was announced somewhere (cross-seed's announce API, as
    /// autobrr calls it): if a torrent here is that release, fetch the
    /// announced `.torrent` and cross-seed it. The link is only fetched when
    /// a complete torrent has the same name, and the new torrent only starts
    /// once every byte of it verifies against the data. Blocks; do not call
    /// it from async code.
    pub fn cross_seed_announce(&self, name: &str, link: &str) -> Result<Announced, String> {
        let wanted = release_key(name);
        if wanted.is_empty() {
            return Err("the announce has no release name".into());
        }
        let named: Vec<_> = self.session.torrents().into_iter().filter(|t| release_key(&t.name) == wanted).collect();
        if named.is_empty() {
            return Ok(Announced::NoMatch);
        }
        let complete: Vec<_> = named
            .iter()
            .filter(|t| t.total_size > 0 && t.completed == t.total_size && !matches!(t.state, TorrentState::Checking | TorrentState::Moving | TorrentState::Metadata))
            .collect();
        if complete.is_empty() {
            return Ok(Announced::Incomplete);
        }
        if !link.starts_with("http://") && !link.starts_with("https://") {
            return Err("the announce has no link to a .torrent file".into());
        }
        let bytes = Fetcher::new()?.get(link).map_err(|e| format!("could not fetch the announced .torrent: {e}"))?;
        let candidate = Metainfo::from_bytes(&bytes).map_err(|e| format!("the announced link is not a .torrent file: {e}"))?;
        if let Ok(have) = self.session.status(&candidate.info_hash) {
            return Ok(Announced::Added(json!({ "hash": hex(&have.info_hash), "name": have.name, "already": true })));
        }
        // Another torrent of the same release is about the same size.
        for t in complete.iter().filter(|t| t.total_size.abs_diff(candidate.total_length) <= t.total_size / 50) {
            if let Ok(added) = self.cross_seed(&t.info_hash, &bytes) {
                return Ok(Announced::Added(added));
            }
        }
        Ok(Announced::NoMatch)
    }

    /// Ask every configured indexer for other torrents of the same release
    /// as `source` and cross-seed the ones whose files match. Blocks while
    /// it searches; do not call it from async code.
    pub fn cross_seed_search(&self, source: &InfoHash) -> Result<Value, String> {
        let indexers = indexers(&self.config().cross_seed.indexers);
        if indexers.is_empty() {
            return Err("no indexers are set up: add Torznab URLs (from Prowlarr or Jackett) as cross_seed.indexers in config.toml".into());
        }
        let status = self.session.status(source).map_err(|e| e.to_string())?;
        if status.total_size == 0 || status.completed != status.total_size {
            return Err("the torrent must be complete before it can be cross-seeded".into());
        }
        let fetcher = Fetcher::new()?;
        let get = |url: String| fetcher.get(&url);

        let mut report = Vec::new();
        let mut added = 0;
        for indexer in &indexers {
            let shown = redact(indexer);
            let query = format!("{indexer}{}t=search&q={}", if indexer.contains('?') { "&" } else { "?" }, url_encode(&status.name));
            let releases = match get(query) {
                Ok(body) => parse_releases(&String::from_utf8_lossy(&body)),
                Err(e) => {
                    report.push(json!({ "indexer": shown, "error": e }));
                    continue;
                }
            };
            // Another torrent of the same release is about the same size.
            let close = |size: Option<u64>| size.is_none_or(|s| s.abs_diff(status.total_size) <= status.total_size / 50);
            let known = |hash: &str| self.session.torrents().iter().any(|t| hex(&t.info_hash) == hash);
            let mut looked_at = 0;
            for r in releases.iter().filter(|r| close(r.size)) {
                if r.info_hash.as_deref().is_some_and(known) {
                    continue;
                }
                if looked_at == MAX_CANDIDATES {
                    break;
                }
                looked_at += 1;
                let outcome = if !r.link.starts_with("http") {
                    Err("no .torrent to download (magnet link only)".to_string())
                } else {
                    get(r.link.clone()).and_then(|bytes| self.cross_seed(source, &bytes))
                };
                match outcome {
                    Ok(t) => {
                        added += 1;
                        report.push(json!({ "indexer": shown, "title": r.title, "added": t }));
                    }
                    Err(e) => report.push(json!({ "indexer": shown, "title": r.title, "skipped": e })),
                }
            }
        }
        Ok(json!({ "name": status.name, "indexers": indexers.len(), "added": added, "results": report }))
    }
}

#[cfg(test)]
mod torznab_tests {
    use super::*;

    #[test]
    fn reads_torznab() {
        let xml = r#"<?xml version="1.0"?><rss><channel><title>Indexer</title>
<item><title>Show.S01 &amp; More</title><guid>1</guid><link>http://x/dl/1?a=1&amp;b=2</link><size>1500</size>
<torznab:attr name="seeders" value="4"/><torznab:attr name="infohash" value="C12FE1C06BBA254A9DC9F519B335AA7C1367A88A"/></item>
<item><title><![CDATA[Other <one>]]></title><enclosure url="http://x/dl/2.torrent" length="77" type="application/x-bittorrent"/>
<link>http://x/details/2</link><torznab:attr name="size" value="2000"/></item>
<item><guid>no title</guid></item></channel></rss>"#;
        let r = parse_releases(xml);
        assert_eq!(r.len(), 2);
        assert_eq!(
            r[0],
            Release {
                title: "Show.S01 & More".into(),
                link: "http://x/dl/1?a=1&b=2".into(),
                size: Some(1500),
                info_hash: Some("c12fe1c06bba254a9dc9f519b335aa7c1367a88a".into())
            }
        );
        assert_eq!(r[1], Release { title: "Other <one>".into(), link: "http://x/dl/2.torrent".into(), size: Some(2000), info_hash: None });

        assert_eq!(indexers("http://a/1/api?apikey=k1, https://b/api\nftp://no  "), ["http://a/1/api?apikey=k1", "https://b/api"]);
        assert_eq!(redact("http://a/1/api?apikey=SECRET&x=1"), "http://a/1/api?apikey=…&x=1");
        assert_eq!(redact("http://a/api"), "http://a/api");
        assert_eq!(url_encode("Show S01 (2020)"), "Show%20S01%20%282020%29");
    }
}
