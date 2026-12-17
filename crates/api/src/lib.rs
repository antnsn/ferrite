//! Remote control for Ferrite: one set of methods, three ways in.
//!
//! * [`Controller`] is the in-process object the GUI itself uses to read and
//!   change the configuration.
//! * [`server`] exposes [`call`] as line-delimited JSON on a loopback TCP
//!   port, guarded by a token stored in the state directory.
//! * [`mcp`] speaks the Model Context Protocol on stdio and forwards tool
//!   calls to that port, so AI agents can drive a running Ferrite.

pub mod mcp;
pub mod server;
mod qbit;
pub mod web;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const LABELS_FILE: &str = "labels.json";
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use ferrite_config::{Config, FIELDS, Kind};
use ferrite_engine::{AddOptions, InfoHash, Metainfo, PortForward, QueueMove, Session, TorrentState, TorrentStatus, hex};
use serde_json::{Value, json};

/// The session plus its configuration, kept in step with the file on disk.
pub struct Controller {
    pub session: Session,
    config: Mutex<Config>,
    path: PathBuf,
    /// Modification time of the file as we last wrote or read it.
    stamp: Mutex<Option<SystemTime>>,
    /// Bumped on every configuration change, so UIs know to refresh.
    generation: AtomicU64,
    /// Calls to [`Controller::tick`], to pace the slower chores.
    ticks: AtomicU64,
    labels: Mutex<Labels>,
}

/// Seeding limits one torrent was given by a client such as Sonarr.
/// For each: `None` follows the settings, `Some(None)` means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShareLimits {
    pub ratio: Option<Option<f64>>,
    pub seed_minutes: Option<Option<u64>>,
}

/// Categories and what else the control layer remembers per torrent. Kept
/// outside the engine, in `labels.json`, keyed by info-hash, so it follows a
/// magnet link through to the finished torrent.
#[derive(Default)]
struct Labels {
    /// Category name -> save path ("" = the default save path).
    categories: BTreeMap<String, String>,
    torrents: BTreeMap<String, Label>,
}

#[derive(Default, Clone)]
struct Label {
    category: String,
    limits: ShareLimits,
}

impl Labels {
    fn load(path: &Path) -> Labels {
        let mut labels = Labels::default();
        let Some(v) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return labels };
        for (name, save) in v["categories"].as_object().into_iter().flatten() {
            labels.categories.insert(name.clone(), save.as_str().unwrap_or("").to_string());
        }
        let limit = |v: &Value| match v {
            Value::Null => None,
            v => Some(v.as_f64().filter(|n| *n >= 0.0)),
        };
        for (hash, t) in v["torrents"].as_object().into_iter().flatten() {
            let limits = ShareLimits { ratio: limit(&t["ratio_limit"]), seed_minutes: limit(&t["seed_minutes"]).map(|m| m.map(|m| m as u64)) };
            labels.torrents.insert(hash.clone(), Label { category: t["category"].as_str().unwrap_or("").to_string(), limits });
        }
        labels
    }

    fn save(&self, path: &Path) {
        // -1 stands for "no limit", null for "follow the settings".
        let limit = |l: Option<Option<f64>>| match l {
            None => Value::Null,
            Some(None) => json!(-1),
            Some(Some(n)) => json!(n),
        };
        let torrents: serde_json::Map<String, Value> = self
            .torrents
            .iter()
            .map(|(h, l)| {
                let minutes = l.limits.seed_minutes.map(|m| m.map(|m| m as f64));
                (h.clone(), json!({ "category": l.category, "ratio_limit": limit(l.limits.ratio), "seed_minutes": limit(minutes) }))
            })
            .collect();
        let body = json!({ "categories": self.categories, "torrents": torrents });
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&body).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn stamp_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl Controller {
    pub fn new(session: Session, config: Config, path: PathBuf) -> Controller {
        let stamp = stamp_of(&path);
        let labels = session.state_dir().map(|d| Labels::load(&d.join(LABELS_FILE))).unwrap_or_default();
        let ctrl = Controller {
            session,
            config: Mutex::new(config),
            path,
            stamp: Mutex::new(stamp),
            generation: AtomicU64::new(0),
            ticks: AtomicU64::new(0),
            labels: Mutex::new(labels),
        };
        ctrl.apply_share_limits();
        ctrl
    }

    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.path
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Change one setting: validate, apply to the running session, save.
    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let mut cfg = self.config.lock().unwrap();
        let mut next = cfg.clone();
        next.set(key, value)?;
        if next == *cfg {
            return Ok(());
        }
        next.save(&self.path).map_err(|e| format!("could not save {}: {e}", self.path.display()))?;
        *self.stamp.lock().unwrap() = stamp_of(&self.path);
        self.session.apply_settings(next.settings());
        *cfg = next;
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Periodic housekeeping; frontends call this about twice a second.
    /// Returns true if the configuration changed.
    pub fn tick(&self) -> bool {
        let changed = self.reload_if_changed().unwrap_or(false);
        let ticks = self.ticks.fetch_add(1, Ordering::Relaxed);
        if ticks % 4 == 0 {
            self.scan_watch_folder();
            // Limits given to a magnet link can only be applied once it is a torrent.
            self.apply_share_limits();
        }
        if ticks % 120 == 60 {
            self.prune_labels();
        }
        changed
    }

    fn save_labels(&self, labels: &Labels) {
        if let Some(dir) = self.session.state_dir() {
            labels.save(&dir.join(LABELS_FILE));
        }
    }

    /// Categories and their save paths ("" = the default save path).
    pub fn categories(&self) -> BTreeMap<String, String> {
        self.labels.lock().unwrap().categories.clone()
    }

    pub fn create_category(&self, name: &str, save_path: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || name.len() > 100 || name.contains(['\\', '\n']) || name.starts_with('/') || name.ends_with('/') {
            return Err("invalid category name".into());
        }
        let mut labels = self.labels.lock().unwrap();
        labels.categories.insert(name.to_string(), save_path.trim().to_string());
        self.save_labels(&labels);
        Ok(())
    }

    /// Remove a category; torrents in it become uncategorized.
    pub fn remove_category(&self, name: &str) {
        let mut labels = self.labels.lock().unwrap();
        labels.categories.remove(name);
        for l in labels.torrents.values_mut().filter(|l| l.category == name) {
            l.category.clear();
        }
        self.save_labels(&labels);
    }

    pub fn category_of(&self, hash: &InfoHash) -> String {
        self.labels.lock().unwrap().torrents.get(&hex(hash)).map(|l| l.category.clone()).unwrap_or_default()
    }

    /// Put a torrent in a category ("" for none), creating the category if needed.
    pub fn set_category(&self, hash: &InfoHash, category: &str) -> Result<(), String> {
        let category = category.trim();
        if !category.is_empty() && !self.labels.lock().unwrap().categories.contains_key(category) {
            self.create_category(category, "")?;
        }
        let mut labels = self.labels.lock().unwrap();
        labels.torrents.entry(hex(hash)).or_default().category = category.to_string();
        self.save_labels(&labels);
        Ok(())
    }

    /// Where a new torrent in `category` goes when no path was given.
    pub fn category_save_path(&self, category: &str) -> Option<PathBuf> {
        self.labels.lock().unwrap().categories.get(category).filter(|p| !p.is_empty()).map(PathBuf::from)
    }

    pub fn share_limits(&self, hash: &InfoHash) -> ShareLimits {
        self.labels.lock().unwrap().torrents.get(&hex(hash)).map(|l| l.limits).unwrap_or_default()
    }

    pub fn set_share_limits(&self, hash: &InfoHash, limits: ShareLimits) {
        {
            let mut labels = self.labels.lock().unwrap();
            labels.torrents.entry(hex(hash)).or_default().limits = limits;
            self.save_labels(&labels);
        }
        self.apply_share_limits();
    }

    /// Hand the remembered limits to the engine, which does not persist them.
    fn apply_share_limits(&self) {
        let wanted: Vec<(String, ShareLimits)> = {
            let labels = self.labels.lock().unwrap();
            labels.torrents.iter().filter(|(_, l)| l.limits != ShareLimits::default()).map(|(h, l)| (h.clone(), l.limits)).collect()
        };
        if wanted.is_empty() {
            return;
        }
        for t in self.session.torrents() {
            if let Some((_, l)) = wanted.iter().find(|(h, _)| *h == hex(&t.info_hash)) {
                let time = l.seed_minutes.map(|m| m.map(|m| std::time::Duration::from_secs(m * 60)));
                let _ = self.session.set_share_limits(&t.info_hash, l.ratio, time);
            }
        }
    }

    /// Forget torrents that are no longer in the session.
    fn prune_labels(&self) {
        let live: std::collections::HashSet<String> = self.session.torrents().iter().map(|t| hex(&t.info_hash)).collect();
        let mut labels = self.labels.lock().unwrap();
        let before = labels.torrents.len();
        labels.torrents.retain(|h, _| live.contains(h));
        if labels.torrents.len() != before {
            self.save_labels(&labels);
        }
    }

    /// Add `.torrent` files dropped into the watched folder. Each file is
    /// renamed afterwards so it is only ever handled once.
    fn scan_watch_folder(&self) {
        let (enabled, dir) = {
            let cfg = self.config.lock().unwrap();
            (cfg.downloads.watch_folder_enabled, cfg.downloads.watch_folder.clone())
        };
        if !enabled {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
            if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("torrent")) {
                continue;
            }
            // Still being written by whatever is saving it: wait for the next scan.
            let settled = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_millis() >= 1000);
            if !settled {
                continue;
            }
            let suffix = match self.session.add_torrent_file(&path, None) {
                Ok(_) | Err(ferrite_engine::Error::Duplicate) => "added",
                Err(_) => "invalid",
            };
            let mut renamed = path.clone().into_os_string();
            renamed.push(format!(".{suffix}"));
            let _ = std::fs::rename(&path, renamed);
        }
    }

    /// Pick up edits made to the file by hand or by another program.
    /// Returns an error message if the file no longer parses (the running
    /// configuration is kept in that case).
    pub fn reload_if_changed(&self) -> Result<bool, String> {
        let now = stamp_of(&self.path);
        {
            let mut stamp = self.stamp.lock().unwrap();
            if *stamp == now {
                return Ok(false);
            }
            *stamp = now;
        }
        let next = Config::load(&self.path)?;
        let mut cfg = self.config.lock().unwrap();
        if next == *cfg {
            return Ok(false);
        }
        self.session.apply_settings(next.settings());
        *cfg = next;
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }
}

fn state_name(state: TorrentState) -> &'static str {
    match state {
        TorrentState::Metadata => "fetching_metadata",
        TorrentState::Checking => "checking",
        TorrentState::Downloading => "downloading",
        TorrentState::Seeding => "seeding",
        TorrentState::Queued => "queued",
        TorrentState::Paused => "paused",
        TorrentState::Error => "error",
    }
}

fn torrent_json(ctrl: &Controller, t: &TorrentStatus) -> Value {
    json!({
        "category": ctrl.category_of(&t.info_hash),
        "hash": hex(&t.info_hash),
        "name": t.name,
        "state": state_name(t.state),
        "error": t.error,
        "progress": (t.progress as f64 * 10000.0).round() / 10000.0,
        "size_bytes": t.total_size,
        "completed_bytes": t.completed,
        "download_rate": t.down_rate,
        "upload_rate": t.up_rate,
        "downloaded_bytes": t.downloaded,
        "uploaded_bytes": t.uploaded,
        "peers": t.peers,
        "seeds": t.seeds,
        "eta_seconds": t.eta.map(|d| d.as_secs()),
        "save_path": t.save_dir.to_string_lossy(),
    })
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Bool => "bool",
        Kind::Int { .. } => "integer",
        Kind::Float { .. } => "number",
        Kind::Path => "path",
        Kind::Text => "text",
        Kind::Choice(_) => "choice",
    }
}

fn str_param<'a>(params: &'a Value, name: &str) -> Result<&'a str, String> {
    params.get(name).and_then(Value::as_str).ok_or_else(|| format!("missing string parameter '{name}'"))
}

/// Resolve a full info-hash or an unambiguous prefix of one.
fn find_hash(all: &[TorrentStatus], text: &str) -> Result<InfoHash, String> {
    let text = text.trim().to_ascii_lowercase();
    if text.len() < 6 {
        return Err("hash must be at least 6 hex characters".into());
    }
    let mut hits = all.iter().filter(|t| hex(&t.info_hash).starts_with(&text));
    match (hits.next(), hits.next()) {
        (Some(t), None) => Ok(t.info_hash),
        (None, _) => Err(format!("no torrent with hash {text}")),
        _ => Err(format!("hash prefix {text} is ambiguous")),
    }
}

/// The torrents a call addresses: `"hashes": [..]`, `"hash": ".."`, or `"all": true`.
fn targets(ctrl: &Controller, params: &Value) -> Result<Vec<InfoHash>, String> {
    let all = ctrl.session.torrents();
    if params.get("all").and_then(Value::as_bool) == Some(true) {
        return Ok(all.iter().map(|t| t.info_hash).collect());
    }
    let mut texts: Vec<&str> = Vec::new();
    if let Some(h) = params.get("hash").and_then(Value::as_str) {
        texts.push(h);
    }
    if let Some(list) = params.get("hashes").and_then(Value::as_array) {
        texts.extend(list.iter().filter_map(Value::as_str));
    }
    if texts.is_empty() {
        return Err("give 'hash', 'hashes' or 'all': true".into());
    }
    texts.into_iter().map(|h| find_hash(&all, h)).collect()
}

/// Who is calling: decides which guardrails apply.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// A program on the control port (scripts, AI agents).
    Agent,
    /// The user, signed in to the web interface.
    User,
}

/// Every remote-control method, with the guardrails for agents.
pub fn call(ctrl: &Controller, method: &str, params: &Value) -> Result<Value, String> {
    call_as(ctrl, method, params, Access::Agent)
}

/// Standard base64 (padding optional), as browsers produce it.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// `Err` is a message fit to show the caller.
pub fn call_as(ctrl: &Controller, method: &str, params: &Value, access: Access) -> Result<Value, String> {
    let s = &ctrl.session;
    let e = |e: ferrite_engine::Error| e.to_string();
    match method {
        "status" => {
            let all = s.torrents();
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "listen_port": s.listen_port(),
                "dht_port": s.dht_port(),
                "dht_nodes": s.dht_nodes(),
                "connections": s.connections(),
                "port_forwarding": match s.port_forward() {
                    PortForward::Off => json!({ "state": "off" }),
                    PortForward::Searching => json!({ "state": "searching" }),
                    PortForward::Mapped { external_ip } => json!({ "state": "mapped", "external_ip": external_ip.map(|ip| ip.to_string()) }),
                    PortForward::Failed(why) => json!({ "state": "failed", "error": why }),
                },
                "torrents": all.len(),
                "download_rate": all.iter().map(|t| t.down_rate).sum::<u64>(),
                "upload_rate": all.iter().map(|t| t.up_rate).sum::<u64>(),
                "config_file": ctrl.config_path().to_string_lossy(),
            }))
        }
        "torrents.list" => {
            let wanted = params.get("state").and_then(Value::as_str);
            let category = params.get("category").and_then(Value::as_str);
            let list: Vec<Value> = s
                .torrents()
                .iter()
                .filter(|t| category.is_none_or(|c| ctrl.category_of(&t.info_hash) == c))
                .filter(|t| wanted.is_none_or(|w| state_name(t.state) == w))
                .map(|t| torrent_json(ctrl, t))
                .collect();
            Ok(Value::Array(list))
        }
        "torrents.get" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            Ok(torrent_json(ctrl, &s.status(&hash).map_err(e)?))
        }
        "torrents.inspect" => {
            let bytes = base64_decode(str_param(params, "data_base64")?).ok_or("data_base64 is not valid base64")?;
            let meta = Metainfo::from_bytes(&bytes).map_err(e)?;
            let files: Vec<Value> = meta
                .files
                .iter()
                .enumerate()
                .map(|(i, f)| json!({ "index": i, "path": f.path.to_string_lossy(), "size_bytes": f.length }))
                .collect();
            Ok(json!({
                "hash": hex(&meta.info_hash),
                "name": meta.name,
                "size_bytes": meta.total_length,
                "files": files,
                "default_save_path": s.download_dir().to_string_lossy(),
            }))
        }
        "torrents.add" => {
            let category = params.get("category").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty());
            let save = params.get("save_path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(PathBuf::from)
                .or_else(|| category.and_then(|c| ctrl.category_save_path(c)));
            let labelled = |hash: &InfoHash| category.map_or(Ok(()), |c| ctrl.set_category(hash, c));
            if let Some(data) = params.get("data_base64").and_then(Value::as_str) {
                let bytes = base64_decode(data).ok_or("data_base64 is not valid base64")?;
                let count = Metainfo::from_bytes(&bytes).map_err(e)?.files.len();
                let skipped: Vec<usize> = params
                    .get("skip")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_u64().map(|n| n as usize)).collect())
                    .unwrap_or_default();
                let options = AddOptions {
                    save_dir: save,
                    paused: params.get("paused").and_then(Value::as_bool),
                    skip: (0..count).map(|i| skipped.contains(&i)).collect(),
                };
                let hash = s.add_torrent_with(&bytes, options).map_err(e)?;
                labelled(&hash)?;
                return Ok(torrent_json(ctrl, &s.status(&hash).map_err(e)?));
            }
            let source = str_param(params, "source")?.trim();
            let is_hash = source.len() == 40 && source.bytes().all(|b| b.is_ascii_hexdigit());
            let hash = if source.starts_with("magnet:") || is_hash {
                s.add_magnet(source, save).map_err(e)?
            } else {
                s.add_torrent_file(Path::new(source), save).map_err(|err| format!("{source}: {err}"))?
            };
            labelled(&hash)?;
            match params.get("paused").and_then(Value::as_bool) {
                Some(true) => s.pause(&hash).map_err(e)?,
                Some(false) => s.resume(&hash).map_err(e)?,
                None => {}
            }
            Ok(torrent_json(ctrl, &s.status(&hash).map_err(e)?))
        }
        "torrents.files" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let files: Vec<Value> = s
                .files(&hash)
                .map_err(e)?
                .iter()
                .enumerate()
                .map(|(i, f)| json!({ "index": i, "path": f.path.to_string_lossy(), "size_bytes": f.length, "download": !f.skipped }))
                .collect();
            Ok(Value::Array(files))
        }
        "torrents.select_files" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let count = s.files(&hash).map_err(e)?.len();
            if count == 0 {
                return Err("the file list is not known yet (metadata is still being fetched)".into());
            }
            let indices = |name: &str| -> Option<Vec<usize>> {
                Some(params.get(name)?.as_array()?.iter().filter_map(|v| v.as_u64().map(|n| n as usize)).collect())
            };
            // Either the files to download, or the files to leave out.
            let skip: Vec<bool> = match (indices("download"), indices("skip")) {
                (Some(want), None) => (0..count).map(|i| !want.contains(&i)).collect(),
                (None, Some(skip)) => (0..count).map(|i| skip.contains(&i)).collect(),
                _ => return Err("give either 'download' or 'skip': a list of file indices (see torrents.files)".into()),
            };
            s.set_skipped(&hash, &skip).map_err(e)?;
            Ok(json!({ "files": count, "downloading": skip.iter().filter(|s| !**s).count() }))
        }
        "torrents.pause" | "torrents.resume" => {
            let hashes = targets(ctrl, params)?;
            for h in &hashes {
                if method == "torrents.pause" { s.pause(h) } else { s.resume(h) }.map_err(e)?;
            }
            Ok(json!({ "affected": hashes.len() }))
        }
        "torrents.set_category" => {
            let hashes = targets(ctrl, params)?;
            let category = params.get("category").and_then(Value::as_str).unwrap_or("");
            for h in &hashes {
                ctrl.set_category(h, category)?;
            }
            Ok(json!({ "affected": hashes.len() }))
        }
        "categories.list" => Ok(Value::Array(
            ctrl.categories().iter().map(|(name, path)| json!({ "name": name, "save_path": path })).collect(),
        )),
        "categories.create" => {
            let name = str_param(params, "name")?;
            ctrl.create_category(name, params.get("save_path").and_then(Value::as_str).unwrap_or(""))?;
            Ok(json!({ "name": name.trim() }))
        }
        "categories.remove" => {
            let name = str_param(params, "name")?;
            ctrl.remove_category(name);
            Ok(json!({ "removed": name }))
        }
        "torrents.add_peer" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let addr: std::net::SocketAddr =
                str_param(params, "peer")?.trim().parse().map_err(|_| "'peer' must be an address like 203.0.113.5:6881")?;
            s.add_peer(&hash, addr).map_err(e)?;
            Ok(json!({ "added": addr.to_string() }))
        }
        "torrents.queue" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let to = match str_param(params, "to")? {
                "top" => QueueMove::Top,
                "up" => QueueMove::Up,
                "down" => QueueMove::Down,
                "bottom" => QueueMove::Bottom,
                _ => return Err("'to' must be one of top, up, down, bottom".into()),
            };
            s.move_in_queue(&hash, to).map_err(e)?;
            let position = s.torrents().iter().position(|t| t.info_hash == hash).map(|p| p + 1);
            Ok(json!({ "position": position }))
        }
        "torrents.remove" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let delete = params.get("delete_files").and_then(Value::as_bool).unwrap_or(false);
            if delete && access == Access::Agent && !ctrl.config().agents.allow_delete_files {
                return Err("deleting downloaded files over remote control is disabled; the user can enable \
                            'Agents may delete files' (agents.allow_delete_files) in Ferrite's settings"
                    .into());
            }
            let name = s.status(&hash).map_err(e)?.name;
            s.remove(&hash, delete).map_err(e)?;
            Ok(json!({ "removed": name, "deleted_files": delete }))
        }
        "settings.list" => {
            let cfg = ctrl.config();
            let list: Vec<Value> = FIELDS
                .iter()
                .map(|f| {
                    let mut v = json!({
                        "key": f.key,
                        "value": cfg.get(f.key),
                        "type": kind_name(f.kind),
                        "label": f.label,
                        "help": f.help,
                        "needs_restart": f.restart,
                        "user_only": f.user_only,
                    });
                    match f.kind {
                        Kind::Int { min, max, unit, .. } => {
                            v["min"] = json!(min);
                            v["max"] = json!(max);
                            if !unit.is_empty() {
                                v["unit"] = json!(unit);
                            }
                        }
                        Kind::Choice(options) => v["options"] = json!(options),
                        _ => {}
                    }
                    v
                })
                .collect();
            Ok(Value::Array(list))
        }
        "settings.set" => {
            let key = str_param(params, "key")?;
            let value = match params.get("value") {
                Some(Value::String(s)) => s.clone(),
                Some(v @ (Value::Bool(_) | Value::Number(_))) => v.to_string(),
                _ => return Err("missing parameter 'value'".into()),
            };
            // Some settings would let a client escalate: grant itself the right
            // to delete data, or have Ferrite run a program of its choosing.
            if ferrite_config::field(key).is_some_and(|f| f.user_only) {
                return Err(format!("{key} can only be changed by the user, in Ferrite's settings or config file"));
            }
            ctrl.set(key, &value)?;
            let field = ferrite_config::field(key).expect("set succeeded");
            Ok(json!({ "key": key, "value": ctrl.config().get(key), "needs_restart": field.restart }))
        }
        _ => Err(format!("unknown method '{method}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrite_engine::SessionConfig;

    fn controller(dir: &Path) -> Controller {
        let mut cfg = SessionConfig::new(dir);
        cfg.listen_port = 0;
        cfg.dht = false;
        let session = Session::new(cfg, tokio::runtime::Handle::current()).unwrap();
        let mut config = Config::default();
        config.downloads.save_path = dir.to_path_buf();
        Controller::new(session, config, dir.join("config.toml"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn methods() {
        let dir = tempfile::tempdir().unwrap();
        let c = controller(dir.path());
        let hash = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
        let added = call(&c, "torrents.add", &json!({ "source": hash, "paused": true })).unwrap();
        assert_eq!((added["hash"].as_str(), added["state"].as_str()), (Some(hash), Some("paused")));
        assert!(call(&c, "torrents.add", &json!({ "source": hash })).is_err(), "duplicate");

        let list = call(&c, "torrents.list", &json!({})).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(call(&c, "torrents.list", &json!({ "state": "seeding" })).unwrap(), json!([]));
        assert_eq!(call(&c, "torrents.resume", &json!({ "hash": "c12fe1" })).unwrap()["affected"], 1);
        assert_eq!(call(&c, "torrents.get", &json!({ "hash": hash })).unwrap()["state"], "fetching_metadata");
        assert_eq!(call(&c, "status", &json!({})).unwrap()["torrents"], 1);

        // Settings change the live session and land in the file.
        let r = call(&c, "settings.set", &json!({ "key": "speed.download_limit", "value": 512 })).unwrap();
        assert_eq!((r["value"].as_str(), r["needs_restart"].as_bool()), (Some("512"), Some(false)));
        assert_eq!(c.session.settings().download_limit, 512 * 1024);
        assert_eq!(Config::load(c.config_path()).unwrap().speed.download_limit, 512);
        assert!(call(&c, "settings.set", &json!({ "key": "speed.download_limit", "value": "x" })).is_err());
        let all = call(&c, "settings.list", &json!({})).unwrap();
        assert_eq!(all.as_array().unwrap().len(), FIELDS.len());

        // Deleting data is opt-in, and not something a client can opt itself into.
        assert!(call(&c, "torrents.remove", &json!({ "hash": hash, "delete_files": true })).is_err());
        assert!(call(&c, "settings.set", &json!({ "key": "agents.allow_delete_files", "value": true })).is_err());
        assert!(call(&c, "settings.set", &json!({ "key": "downloads.run_on_finished", "value": "calc.exe" })).is_err());
        assert_eq!(call(&c, "torrents.remove", &json!({ "hash": hash })).unwrap()["deleted_files"], false);
        assert!(call(&c, "nope", &json!({})).is_err());

        // Hand edits to the file are picked up.
        let mut edited = c.config();
        edited.speed.upload_limit = 64;
        std::thread::sleep(std::time::Duration::from_millis(20));
        edited.save(c.config_path()).unwrap();
        assert_eq!(c.reload_if_changed(), Ok(true));
        assert_eq!(c.session.settings().upload_limit, 64 * 1024);
        assert_eq!(c.reload_if_changed(), Ok(false));
    }
}
