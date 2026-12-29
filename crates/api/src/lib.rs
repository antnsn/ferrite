//! Remote control for Ferrite: one set of methods, three ways in.
//!
//! * [`Controller`] is the in-process object the GUI itself uses to read and
//!   change the configuration.
//! * [`server`] exposes [`call`] as line-delimited JSON on a loopback TCP
//!   port, guarded by a token stored in the state directory.
//! * [`mcp`] speaks the Model Context Protocol on stdio and forwards tool
//!   calls to that port, so AI agents can drive a running Ferrite.

pub mod cross_seed;
pub mod mcp;
pub mod remote;
mod policy;
pub mod rss;
pub mod server;
pub mod update;
mod qbit;
pub mod web;

use std::collections::{BTreeMap, BTreeSet};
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
    auto: Mutex<cross_seed::Auto>,
    filter: Mutex<policy::FilterState>,
    rss: Mutex<rss::Rss>,
    /// What the speed schedule last asked for; `None` until it has been consulted.
    scheduled: Mutex<Option<bool>>,
}

/// Seeding limits for a torrent or a category.
/// For each: `None` follows the next level up (torrent, then category, then
/// the settings), `Some(None)` means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShareLimits {
    pub ratio: Option<Option<f64>>,
    pub seed_minutes: Option<Option<u64>>,
}

impl ShareLimits {
    /// These limits, falling back to `outer` where they say nothing.
    fn or(self, outer: ShareLimits) -> ShareLimits {
        ShareLimits { ratio: self.ratio.or(outer.ratio), seed_minutes: self.seed_minutes.or(outer.seed_minutes) }
    }

    /// One limit from JSON: a number (also as text), "none" or a negative
    /// number for no limit, null or "default" to follow the next level up.
    fn limit(v: &Value, name: &str) -> Result<Option<Option<f64>>, String> {
        let number = match v {
            Value::Null => return Ok(None),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "" | "default" => return Ok(None),
                "none" => return Ok(Some(None)),
                text => text.replace(',', ".").parse::<f64>().ok(),
            },
            v => v.as_f64(),
        };
        match number.filter(|n| n.is_finite()) {
            Some(n) if n < 0.0 => Ok(Some(None)),
            Some(n) => Ok(Some(Some(n))),
            None => Err(format!("'{name}' must be a number, \"none\" or \"default\"")),
        }
    }

    /// As stored in `labels.json`; anything unreadable follows the next level up.
    fn from_json(ratio: &Value, minutes: &Value) -> ShareLimits {
        let limit = |v: &Value| ShareLimits::limit(v, "").unwrap_or(None);
        ShareLimits { ratio: limit(ratio), seed_minutes: limit(minutes).map(|m| m.map(|m| m as u64)) }
    }

    fn ratio_json(&self) -> Value {
        match self.ratio {
            None => Value::Null,
            Some(None) => json!(-1),
            Some(Some(n)) => json!(n),
        }
    }

    fn minutes_json(&self) -> Value {
        match self.seed_minutes {
            None => Value::Null,
            Some(None) => json!(-1),
            Some(Some(n)) => json!(n),
        }
    }
}

/// A category: where its torrents are saved and how long they seed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Category {
    /// "" is the default save path.
    pub save_path: String,
    pub limits: ShareLimits,
}

/// Categories, tags and what else the control layer remembers per torrent.
/// Kept outside the engine, in `labels.json`, keyed by info-hash, so it
/// follows a magnet link through to the finished torrent.
#[derive(Default)]
struct Labels {
    categories: BTreeMap<String, Category>,
    /// Every known tag, in use or not.
    tags: BTreeSet<String>,
    torrents: BTreeMap<String, Label>,
}

#[derive(Default, Clone, PartialEq)]
struct Label {
    category: String,
    tags: BTreeSet<String>,
    limits: ShareLimits,
    /// The torrent's own speed limits in KiB/s; 0 is none.
    down_kib: u64,
    up_kib: u64,
    /// Where the files go once the download is complete ("" = they stay).
    move_to: String,
    /// The torrent whose data this one seeds, if it was added by cross-seeding.
    cross_of: String,
    /// A cross-seed still being verified: "direct" or "linked" ("" = settled).
    pending: String,
}

impl Labels {
    fn load(path: &Path) -> Labels {
        let mut labels = Labels::default();
        let Some(v) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return labels };
        for (name, c) in v["categories"].as_object().into_iter().flatten() {
            // Older files hold just the save path.
            let category = match c {
                Value::String(path) => Category { save_path: path.clone(), limits: ShareLimits::default() },
                c => Category {
                    save_path: c["save_path"].as_str().unwrap_or("").to_string(),
                    limits: ShareLimits::from_json(&c["ratio_limit"], &c["seed_minutes"]),
                },
            };
            labels.categories.insert(name.clone(), category);
        }
        let tags = |v: &Value| -> BTreeSet<String> {
            v.as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect()
        };
        labels.tags = tags(&v["tags"]);
        for (hash, t) in v["torrents"].as_object().into_iter().flatten() {
            let label = Label {
                category: t["category"].as_str().unwrap_or("").to_string(),
                tags: tags(&t["tags"]),
                limits: ShareLimits::from_json(&t["ratio_limit"], &t["seed_minutes"]),
                down_kib: t["download_limit"].as_u64().unwrap_or(0),
                up_kib: t["upload_limit"].as_u64().unwrap_or(0),
                move_to: t["move_to"].as_str().unwrap_or("").to_string(),
                cross_of: t["cross_seed_of"].as_str().unwrap_or("").to_string(),
                pending: t["cross_seed_pending"].as_str().unwrap_or("").to_string(),
            };
            labels.tags.extend(label.tags.iter().cloned());
            labels.torrents.insert(hash.clone(), label);
        }
        labels
    }

    fn save(&self, path: &Path) {
        let categories: serde_json::Map<String, Value> = self
            .categories
            .iter()
            .map(|(name, c)| {
                (name.clone(), json!({ "save_path": c.save_path, "ratio_limit": c.limits.ratio_json(), "seed_minutes": c.limits.minutes_json() }))
            })
            .collect();
        let torrents: serde_json::Map<String, Value> = self
            .torrents
            .iter()
            .map(|(h, l)| {
                (
                    h.clone(),
                    json!({
                        "category": l.category,
                        "tags": l.tags,
                        "ratio_limit": l.limits.ratio_json(),
                        "seed_minutes": l.limits.minutes_json(),
                        "download_limit": l.down_kib,
                        "upload_limit": l.up_kib,
                        "move_to": l.move_to,
                        "cross_seed_of": l.cross_of,
                        "cross_seed_pending": l.pending,
                    }),
                )
            })
            .collect();
        let body = json!({ "categories": categories, "tags": self.tags, "torrents": torrents });
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&body).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// A tag as people type it: trimmed, and free of the comma that separates
/// tags in lists.
fn clean_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    (!tag.is_empty() && tag.len() <= 100 && !tag.contains([',', '\n'])).then(|| tag.to_string())
}

fn stamp_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl Controller {
    pub fn new(session: Session, config: Config, path: PathBuf) -> Controller {
        let stamp = stamp_of(&path);
        let labels = session.state_dir().map(|d| Labels::load(&d.join(LABELS_FILE))).unwrap_or_default();
        let feeds = session.state_dir().map(|d| rss::Rss::load(&d.join(rss::FILE))).unwrap_or_default();
        let ctrl = Controller {
            session,
            config: Mutex::new(config),
            path,
            stamp: Mutex::new(stamp),
            generation: AtomicU64::new(0),
            ticks: AtomicU64::new(0),
            labels: Mutex::new(labels),
            auto: Mutex::new(cross_seed::Auto::default()),
            filter: Mutex::default(),
            rss: Mutex::new(feeds),
            scheduled: Mutex::new(None),
        };
        ctrl.apply_limits();
        ctrl.refresh_ip_filter();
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
            self.apply_limits();
            self.finish_moves();
            self.settle_cross_seeds();
            self.queue_completed();
            self.act_on_reached_limits();
            self.refresh_ip_filter();
            self.follow_schedule_now();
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

    /// Change what is remembered about one torrent.
    fn edit_label(&self, hash: &InfoHash, edit: impl FnOnce(&mut Label)) {
        let mut labels = self.labels.lock().unwrap();
        let label = labels.torrents.entry(hex(hash)).or_default();
        let before = label.clone();
        edit(label);
        if *label != before {
            let tags: Vec<String> = label.tags.iter().cloned().collect();
            labels.tags.extend(tags);
            self.save_labels(&labels);
        }
    }

    fn label(&self, hash: &InfoHash) -> Label {
        self.labels.lock().unwrap().torrents.get(&hex(hash)).cloned().unwrap_or_default()
    }

    /// Categories with their save paths and seeding rules.
    pub fn categories(&self) -> BTreeMap<String, Category> {
        self.labels.lock().unwrap().categories.clone()
    }

    /// Create a category, or change the save path of an existing one.
    pub fn create_category(&self, name: &str, save_path: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || name.len() > 100 || name.contains(['\\', '\n']) || name.starts_with('/') || name.ends_with('/') {
            return Err("invalid category name".into());
        }
        let mut labels = self.labels.lock().unwrap();
        labels.categories.entry(name.to_string()).or_default().save_path = save_path.trim().to_string();
        self.save_labels(&labels);
        Ok(())
    }

    /// Seeding rules for every torrent in a category that has none of its own.
    pub fn set_category_limits(&self, name: &str, limits: ShareLimits) -> Result<(), String> {
        {
            let mut labels = self.labels.lock().unwrap();
            labels.categories.get_mut(name.trim()).ok_or_else(|| format!("no category named {name}"))?.limits = limits;
            self.save_labels(&labels);
        }
        self.apply_limits();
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
        self.label(hash).category
    }

    /// Put a torrent in a category ("" for none), creating the category if needed.
    pub fn set_category(&self, hash: &InfoHash, category: &str) -> Result<(), String> {
        let category = category.trim();
        if !category.is_empty() && !self.labels.lock().unwrap().categories.contains_key(category) {
            self.create_category(category, "")?;
        }
        self.edit_label(hash, |l| l.category = category.to_string());
        self.apply_limits();
        Ok(())
    }

    /// Where a new torrent in `category` goes when no path was given.
    pub fn category_save_path(&self, category: &str) -> Option<PathBuf> {
        self.labels.lock().unwrap().categories.get(category).filter(|c| !c.save_path.is_empty()).map(|c| PathBuf::from(&c.save_path))
    }

    /// Every known tag.
    pub fn tags(&self) -> Vec<String> {
        self.labels.lock().unwrap().tags.iter().cloned().collect()
    }

    pub fn create_tags(&self, tags: &[String]) {
        let mut labels = self.labels.lock().unwrap();
        labels.tags.extend(tags.iter().filter_map(|t| clean_tag(t)));
        self.save_labels(&labels);
    }

    /// Forget tags, taking them off every torrent.
    pub fn delete_tags(&self, tags: &[String]) {
        let mut labels = self.labels.lock().unwrap();
        for tag in tags {
            labels.tags.remove(tag.trim());
            for l in labels.torrents.values_mut() {
                l.tags.remove(tag.trim());
            }
        }
        self.save_labels(&labels);
    }

    pub fn tags_of(&self, hash: &InfoHash) -> Vec<String> {
        self.label(hash).tags.into_iter().collect()
    }

    pub fn add_tags(&self, hash: &InfoHash, tags: &[String]) {
        self.edit_label(hash, |l| l.tags.extend(tags.iter().filter_map(|t| clean_tag(t))));
    }

    /// Take tags off a torrent; an empty list takes them all off.
    pub fn remove_tags(&self, hash: &InfoHash, tags: &[String]) {
        self.edit_label(hash, |l| {
            if tags.is_empty() {
                l.tags.clear();
            }
            for tag in tags {
                l.tags.remove(tag.trim());
            }
        });
    }

    fn remove_tags_listed(&self, hash: &InfoHash, tags: &[String]) {
        if !tags.is_empty() {
            self.remove_tags(hash, tags);
        }
    }

    /// The limits a torrent was given itself (not its category's).
    pub fn share_limits(&self, hash: &InfoHash) -> ShareLimits {
        self.label(hash).limits
    }

    pub fn set_share_limits(&self, hash: &InfoHash, limits: ShareLimits) {
        self.edit_label(hash, |l| l.limits = limits);
        self.apply_limits();
    }

    /// A torrent's own speed limits in KiB/s (download, upload); 0 is none.
    pub fn rate_limits(&self, hash: &InfoHash) -> (u64, u64) {
        let l = self.label(hash);
        (l.down_kib, l.up_kib)
    }

    pub fn set_rate_limits(&self, hash: &InfoHash, down_kib: Option<u64>, up_kib: Option<u64>) {
        self.edit_label(hash, |l| {
            l.down_kib = down_kib.unwrap_or(l.down_kib);
            l.up_kib = up_kib.unwrap_or(l.up_kib);
        });
        self.apply_limits();
    }

    /// Hand the remembered limits to the engine, which does not persist
    /// them. A torrent's own limits win over its category's.
    fn apply_limits(&self) {
        let torrents = self.session.torrents();
        let labels = self.labels.lock().unwrap();
        for t in torrents.iter().filter(|t| t.total_size > 0) {
            let label = labels.torrents.get(&hex(&t.info_hash)).cloned().unwrap_or_default();
            let category = labels.categories.get(&label.category).map(|c| c.limits).unwrap_or_default();
            let limits = label.limits.or(category);
            let time = limits.seed_minutes.map(|m| m.map(|m| std::time::Duration::from_secs(m * 60)));
            let _ = self.session.set_share_limits(&t.info_hash, limits.ratio, time);
            if (t.down_limit, t.up_limit) != (label.down_kib * 1024, label.up_kib * 1024) {
                let _ = self.session.set_rate_limits(&t.info_hash, label.down_kib * 1024, label.up_kib * 1024);
            }
        }
    }

    /// Where a new torrent should download to, and where it should be moved
    /// when complete (if that differs): the folder for incomplete torrents
    /// comes first when that option is on.
    pub fn destination(&self, save: Option<PathBuf>) -> (Option<PathBuf>, Option<PathBuf>) {
        let cfg = self.config.lock().unwrap();
        if !cfg.downloads.incomplete_path_enabled {
            return (save, None);
        }
        let last = save.unwrap_or_else(|| cfg.downloads.save_path.clone());
        if last == cfg.downloads.incomplete_path {
            return (Some(last), None);
        }
        (Some(cfg.downloads.incomplete_path.clone()), Some(last))
    }

    /// Remember where a torrent goes once it is complete.
    pub fn move_when_complete(&self, hash: &InfoHash, to: Option<PathBuf>) {
        if let Some(to) = to {
            self.edit_label(hash, |l| l.move_to = to.to_string_lossy().into_owned());
        }
    }

    /// Where the torrent will be moved when it is complete, if anywhere.
    pub fn pending_move(&self, hash: &InfoHash) -> Option<PathBuf> {
        Some(self.label(hash).move_to).filter(|p| !p.is_empty()).map(PathBuf::from)
    }

    /// Move a torrent's files: now, or when it is complete if it is still
    /// in the folder for incomplete torrents.
    pub fn set_location(&self, hash: &InfoHash, to: PathBuf) -> Result<(), String> {
        if self.pending_move(hash).is_some() {
            self.edit_label(hash, |l| l.move_to = to.to_string_lossy().into_owned());
            return Ok(());
        }
        self.session.set_location(hash, to).map_err(|e| e.to_string())
    }

    /// Complete torrents leave the folder for incomplete ones.
    fn finish_moves(&self) {
        let pending: Vec<(String, String)> = {
            let labels = self.labels.lock().unwrap();
            labels.torrents.iter().filter(|(_, l)| !l.move_to.is_empty()).map(|(h, l)| (h.clone(), l.move_to.clone())).collect()
        };
        if pending.is_empty() {
            return;
        }
        for t in self.session.torrents() {
            let Some((_, to)) = pending.iter().find(|(h, _)| *h == hex(&t.info_hash)) else { continue };
            let to = PathBuf::from(to);
            if t.save_dir == to {
                self.edit_label(&t.info_hash, |l| l.move_to.clear());
                continue;
            }
            let settled = matches!(t.state, TorrentState::Seeding | TorrentState::Paused | TorrentState::Queued);
            if settled && t.total_size > 0 && t.completed == t.total_size {
                let _ = self.session.set_location(&t.info_hash, to);
            }
        }
    }

    /// What the settings ask for when a torrent has seeded enough: the
    /// engine pauses it, and here it is removed if that is the choice.
    fn act_on_reached_limits(&self) {
        let action = self.config.lock().unwrap().bittorrent.limit_action.clone();
        if action == "pause" {
            return;
        }
        for t in self.session.torrents().iter().filter(|t| t.limit_reached && t.state == TorrentState::Paused) {
            let _ = self.session.remove(&t.info_hash, action == "delete");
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
            let (save, move_to) = self.destination(None);
            let suffix = match self.session.add_torrent_file(&path, save) {
                Ok(hash) => {
                    self.move_when_complete(&hash, move_to);
                    "added"
                }
                Err(ferrite_engine::Error::Duplicate) => "added",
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
        TorrentState::Moving => "moving",
        TorrentState::Error => "error",
    }
}

fn torrent_json(ctrl: &Controller, t: &TorrentStatus) -> Value {
    let label = ctrl.label(&t.info_hash);
    // While a torrent waits in the folder for incomplete ones, its save path
    // is where it will end up.
    let (save_path, download_path) = match label.move_to.as_str() {
        "" => (t.save_dir.to_string_lossy().into_owned(), Value::Null),
        last => (last.to_string(), json!(t.save_dir.to_string_lossy())),
    };
    json!({
        "category": label.category,
        "tags": label.tags,
        "ratio_limit": label.limits.ratio_json(),
        "seed_minutes": label.limits.minutes_json(),
        "download_limit": label.down_kib,
        "upload_limit": label.up_kib,
        "share_limit_reached": t.limit_reached,
        "cross_seed_of": if label.cross_of.is_empty() { Value::Null } else { json!(label.cross_of) },
        "download_path": download_path,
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
        "save_path": save_path,
        "added_on": unix(t.added_on),
        "completed_on": unix(t.completed_on),
        "last_activity": unix(t.last_activity),
        "seeding_seconds": t.seed_secs,
        "tracker": t.tracker,
    })
}

/// A Unix time, or null when it is not known.
fn unix(at: u64) -> Value {
    if at == 0 { Value::Null } else { json!(at) }
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Bool => "bool",
        Kind::Int { .. } => "integer",
        Kind::Float { .. } => "number",
        Kind::Path => "path",
        Kind::Text => "text",
        Kind::Time => "time",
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

/// A list of strings, also accepted as one comma-separated string.
fn text_list(params: &Value, name: &str) -> Vec<String> {
    match params.get(name) {
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect(),
        Some(Value::String(s)) => s.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        _ => Vec::new(),
    }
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

/// A tracker URL without its path and query, which hold the user's passkey
/// on private trackers: `https://tracker.example:443/…`.
fn tracker_address(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let more = if rest.len() > host.len() + 1 { "/…" } else { "" };
    if scheme.is_empty() { format!("{host}{more}") } else { format!("{scheme}://{host}{more}") }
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
                "dht_nodes_v6": s.dht_nodes_v6(),
                "ipv6": s.listens_v6(),
                "connections": s.connections(),
                "port_forwarding": match s.port_forward() {
                    PortForward::Off => json!({ "state": "off" }),
                    PortForward::Searching => json!({ "state": "searching" }),
                    PortForward::Mapped { external_ip, method } => json!({ "state": "mapped", "method": method, "external_ip": external_ip.map(|ip| ip.to_string()) }),
                    PortForward::Failed(why) => json!({ "state": "failed", "error": why }),
                },
                "torrents": all.len(),
                "download_rate": all.iter().map(|t| t.down_rate).sum::<u64>(),
                "upload_rate": all.iter().map(|t| t.up_rate).sum::<u64>(),
                "alt_limits": ctrl.config().speed.use_alt_limits,
                "ip_filter": ctrl.ip_filter_json(),
                "config_file": ctrl.config_path().to_string_lossy(),
            }))
        }
        "torrents.list" => {
            let wanted = params.get("state").and_then(Value::as_str);
            let category = params.get("category").and_then(Value::as_str);
            let tag = params.get("tag").and_then(Value::as_str);
            let list: Vec<Value> = s
                .torrents()
                .iter()
                .filter(|t| category.is_none_or(|c| ctrl.category_of(&t.info_hash) == c))
                .filter(|t| tag.is_none_or(|tag| ctrl.label(&t.info_hash).tags.contains(tag)))
                .filter(|t| wanted.is_none_or(|w| state_name(t.state) == w))
                .map(|t| torrent_json(ctrl, t))
                .collect();
            Ok(Value::Array(list))
        }
        "torrents.get" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let mut torrent = torrent_json(ctrl, &s.status(&hash).map_err(e)?);
            let unix = |t: Option<std::time::SystemTime>| t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
            let trackers: Vec<Value> = s
                .trackers(&hash)
                .map_err(e)?
                .iter()
                .map(|t| {
                    json!({
                        "url": tracker_address(&t.url),
                        "state": t.state,
                        "last_announce": unix(t.last_announce),
                        "next_announce": unix(t.next_announce),
                        "error": t.error,
                        "peers": t.peers,
                        "seeders": t.seeders,
                        "leechers": t.leechers,
                    })
                })
                .collect();
            torrent["trackers"] = Value::Array(trackers);
            Ok(torrent)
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
            let (save, move_to) = ctrl.destination(save);
            let tags = text_list(params, "tags");
            let labelled = |hash: &InfoHash| {
                ctrl.move_when_complete(hash, move_to.clone());
                ctrl.add_tags(hash, &tags);
                category.map_or(Ok(()), |c| ctrl.set_category(hash, c))
            };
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
                    skip_check: params.get("skip_check").and_then(Value::as_bool).unwrap_or(false),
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
                let bytes = std::fs::read(source).map_err(|err| format!("{source}: {err}"))?;
                let options = AddOptions {
                    save_dir: save,
                    skip_check: params.get("skip_check").and_then(Value::as_bool).unwrap_or(false),
                    ..AddOptions::default()
                };
                s.add_torrent_with(&bytes, options).map_err(|err| format!("{source}: {err}"))?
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
                .map(|(i, f)| json!({ "index": i, "path": f.path.to_string_lossy(), "size_bytes": f.length, "completed_bytes": f.completed, "download": !f.skipped }))
                .collect();
            Ok(Value::Array(files))
        }
        "torrents.peers" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let peers: Vec<Value> = s
                .peers(&hash)
                .map_err(e)?
                .iter()
                .map(|p| {
                    json!({
                        "address": p.addr.to_string(),
                        "client": p.client,
                        "progress": p.progress,
                        "download_rate": p.down_rate,
                        "upload_rate": p.up_rate,
                        "downloaded_bytes": p.downloaded,
                        "uploaded_bytes": p.uploaded,
                        "outgoing": p.outgoing,
                        "encrypted": p.encrypted,
                    })
                })
                .collect();
            Ok(Value::Array(peers))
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
        "torrents.set_tags" => {
            let hashes = targets(ctrl, params)?;
            let (add, remove) = (text_list(params, "add"), text_list(params, "remove"));
            let clear = params.get("clear").and_then(Value::as_bool).unwrap_or(false);
            if add.is_empty() && remove.is_empty() && !clear {
                return Err("give 'add' and/or 'remove': lists of tags, or 'clear': true".into());
            }
            for h in &hashes {
                if clear {
                    ctrl.remove_tags(h, &[]);
                }
                ctrl.remove_tags_listed(h, &remove);
                ctrl.add_tags(h, &add);
            }
            Ok(json!({ "affected": hashes.len() }))
        }
        "torrents.set_limits" => {
            let hashes = targets(ctrl, params)?;
            // A number, "none" for no limit, or "default" to follow the category and settings.
            let share = |name: &str| params.get(name).map(|v| ShareLimits::limit(v, name)).transpose();
            let (ratio, minutes) = (share("ratio_limit")?, share("seed_minutes")?);
            let rate = |name: &str| {
                params
                    .get(name)
                    .map(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                            .ok_or(format!("'{name}' must be a whole number of KiB/s (0 = unlimited)"))
                    })
                    .transpose()
            };
            let (down, up) = (rate("download_limit")?, rate("upload_limit")?);
            if ratio.is_none() && minutes.is_none() && down.is_none() && up.is_none() {
                return Err("give at least one of ratio_limit, seed_minutes, download_limit, upload_limit".into());
            }
            for h in &hashes {
                let mut limits = ctrl.share_limits(h);
                if let Some(r) = ratio {
                    limits.ratio = r;
                }
                if let Some(m) = minutes {
                    limits.seed_minutes = m.map(|m| m.map(|m| m as u64));
                }
                ctrl.set_share_limits(h, limits);
                ctrl.set_rate_limits(h, down, up);
            }
            Ok(json!({ "affected": hashes.len() }))
        }
        "torrents.cross_seed" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            let bytes = match (params.get("data_base64").and_then(Value::as_str), params.get("source").and_then(Value::as_str)) {
                (Some(data), _) => base64_decode(data).ok_or("data_base64 is not valid base64")?,
                (None, Some(path)) => std::fs::read(path.trim()).map_err(|err| format!("{path}: {err}"))?,
                _ => return Err("give the other .torrent as 'data_base64' or as 'source' (a path on Ferrite's machine)".into()),
            };
            ctrl.cross_seed(&hash, &bytes)
        }
        "cross_seed.history" => Ok(Value::Array(ctrl.cross_seed_history())),
        "rss.list" => Ok(ctrl.rss_json()),
        "rss.add_feed" => {
            ctrl.rss_add_feed(str_param(params, "url")?, params.get("name").and_then(Value::as_str))?;
            // Read it right away, so the caller sees whether it works.
            let url = str_param(params, "url")?.trim();
            let _ = ctrl.rss_refresh(Some(url));
            Ok(ctrl.rss_json())
        }
        "rss.remove_feed" => ctrl.rss_remove_feed(str_param(params, "url")?).map(|()| ctrl.rss_json()),
        "rss.refresh" => ctrl.rss_refresh(params.get("url").and_then(Value::as_str)),
        "rss.set_rule" => ctrl.rss_set_rule(params),
        "rss.remove_rule" => ctrl.rss_remove_rule(str_param(params, "name")?).map(|()| ctrl.rss_json()),
        "rss.download" => ctrl.rss_download(str_param(params, "feed")?, str_param(params, "id")?),
        "torrents.find_cross_seeds" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            ctrl.cross_seed_search(&hash)
        }
        "torrents.recheck" => {
            let hashes = targets(ctrl, params)?;
            for h in &hashes {
                s.recheck(h).map_err(e)?;
            }
            Ok(json!({ "affected": hashes.len() }))
        }
        "torrents.set_location" => {
            let hashes = targets(ctrl, params)?;
            let path = str_param(params, "path")?.trim();
            if path.is_empty() {
                return Err("'path' must not be empty".into());
            }
            // One that cannot be moved does not stop the others; the answer
            // then says how many were, so that a half-done call is not
            // taken for one that did nothing.
            let mut failed = Vec::new();
            for h in &hashes {
                if let Err(e) = ctrl.set_location(h, PathBuf::from(path)) {
                    failed.push(e);
                }
            }
            match failed.first() {
                None => Ok(json!({ "affected": hashes.len(), "path": path })),
                Some(e) if hashes.len() == 1 => Err(e.clone()),
                Some(e) => Err(format!("{} of {} moved; {e}", hashes.len() - failed.len(), hashes.len())),
            }
        }
        "tags.list" => Ok(json!(ctrl.tags())),
        "tags.create" => {
            ctrl.create_tags(&text_list(params, "tags"));
            Ok(json!(ctrl.tags()))
        }
        "tags.remove" => {
            ctrl.delete_tags(&text_list(params, "tags"));
            Ok(json!(ctrl.tags()))
        }
        "categories.list" => Ok(Value::Array(
            ctrl.categories()
                .iter()
                .map(|(name, c)| {
                    json!({ "name": name, "save_path": c.save_path, "ratio_limit": c.limits.ratio_json(), "seed_minutes": c.limits.minutes_json() })
                })
                .collect(),
        )),
        "categories.create" => {
            let name = str_param(params, "name")?;
            // Editing an existing category keeps what is not mentioned.
            let known = ctrl.categories().get(name.trim()).cloned().unwrap_or_default();
            ctrl.create_category(name, params.get("save_path").and_then(Value::as_str).unwrap_or(&known.save_path))?;
            let share = |key: &str| params.get(key).map(|v| ShareLimits::limit(v, key)).transpose();
            let (ratio, minutes) = (share("ratio_limit")?, share("seed_minutes")?);
            if ratio.is_some() || minutes.is_some() {
                let limits = ShareLimits {
                    ratio: ratio.unwrap_or(known.limits.ratio),
                    seed_minutes: minutes.map_or(known.limits.seed_minutes, |m| m.map(|m| m.map(|m| m as u64))),
                };
                ctrl.set_category_limits(name, limits)?;
            }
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
                    // API keys stay in the config file.
                    let value = match f.key {
                        "cross_seed.indexers" => cfg.get(f.key).map(|v| {
                            cross_seed::indexers(&v).iter().map(|u| cross_seed::redact(u)).collect::<Vec<_>>().join(", ")
                        }),
                        "cross_seed.api_key" => cfg.get(f.key).map(|v| if v.is_empty() { v } else { "…".to_string() }),
                        key => cfg.get(key),
                    };
                    let mut v = json!({
                        "key": f.key,
                        "value": value,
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
            // Having torrents delete their own files is deleting files.
            if key == "bittorrent.limit_action" && value == "delete" && access == Access::Agent && !ctrl.config().agents.allow_delete_files {
                return Err("removing files at a seeding limit can only be chosen by the user, or once the user has enabled \
                            'Agents may delete files' (agents.allow_delete_files)"
                    .into());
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
        cfg.state_dir = Some(dir.join("state"));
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

    #[tokio::test(flavor = "multi_thread")]
    async fn ip_filter_and_speed_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let c = controller(dir.path());
        let filter = |c: &Controller| {
            c.refresh_ip_filter();
            call(c, "status", &json!({})).unwrap()["ip_filter"].clone()
        };
        assert_eq!(filter(&c), json!({ "enabled": false, "ranges": 0, "refused": 0, "error": null }));

        // Banned addresses work without a file; a bad entry is reported, the rest still apply.
        c.set("connection.banned_ips", "10.0.0.0/8, 192.168.1.5, what").unwrap();
        let f = filter(&c);
        assert_eq!(f["ranges"], 2);
        assert!(f["error"].as_str().unwrap().contains("'what'"), "{f}");
        c.set("connection.banned_ips", "10.0.0.0/8").unwrap();
        assert_eq!(filter(&c)["error"], json!(null));

        // A missing file is an error, not a silent pass.
        let list = dir.path().join("blocklist.p2p");
        c.set("connection.ip_filter_path", &list.to_string_lossy()).unwrap();
        c.set("connection.ip_filter_enabled", "true").unwrap();
        let f = filter(&c);
        assert_eq!((&f["enabled"], &f["ranges"]), (&json!(true), &json!(1)));
        assert!(f["error"].as_str().unwrap().contains("blocklist.p2p"), "{f}");

        // The file is read once it exists, and again when it changes.
        std::fs::write(&list, "Org:1.0.0.0-1.0.0.255\nOther:2.0.0.0-2.0.0.255\n").unwrap();
        assert_eq!(filter(&c), json!({ "enabled": true, "ranges": 3, "refused": 0, "error": null }));
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&list, "Org:1.0.0.0-1.0.0.255\nrubbish\n").unwrap();
        let f = filter(&c);
        assert_eq!(f["ranges"], 2);
        assert!(f["error"].as_str().unwrap().contains("1 lines"), "{f}");
        c.set("connection.ip_filter_enabled", "false").unwrap();
        assert_eq!(filter(&c)["ranges"], 1);

        // The schedule: 22:00 to 06:00 on weekdays.
        c.set("speed.alt_download_limit", "100").unwrap();
        c.set("speed.schedule_from", "22:00").unwrap();
        c.set("speed.schedule_to", "06:00").unwrap();
        c.set("speed.schedule_days", "weekdays").unwrap();
        let alt = |c: &Controller| (c.config().speed.use_alt_limits, c.session.settings().download_limit);
        c.follow_schedule(0, 23 * 60);
        assert_eq!(alt(&c), (false, 0), "the schedule is off");
        c.set("speed.schedule_enabled", "true").unwrap();
        c.follow_schedule(0, 21 * 60);
        assert_eq!(alt(&c), (false, 0));
        c.follow_schedule(0, 22 * 60);
        assert_eq!(alt(&c), (true, 100 * 1024));
        // Switched off by hand: that holds until the next boundary.
        c.set("speed.use_alt_limits", "false").unwrap();
        c.follow_schedule(1, 3 * 60);
        assert_eq!(alt(&c), (false, 0));
        c.follow_schedule(1, 6 * 60);
        c.follow_schedule(1, 22 * 60);
        assert_eq!(alt(&c), (true, 100 * 1024));
        c.follow_schedule(2, 6 * 60);
        assert_eq!(alt(&c), (false, 0));
        // Saturday night is not a weekday.
        c.follow_schedule(5, 23 * 60);
        assert_eq!(alt(&c), (false, 0));
        assert_eq!(call(&c, "status", &json!({})).unwrap()["alt_limits"], false);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cross_seeding() {
        let dir = tempfile::tempdir().unwrap();
        let c = controller(dir.path());
        let links = dir.path().join("links");
        c.set("cross_seed.link_dir", &links.to_string_lossy()).unwrap();
        let (e1, e2) = (vec![1u8; 90_000], vec![2u8; 50_001]);
        let write = |root: &Path, names: [&str; 2], second: &[u8]| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join(names[0]), &e1).unwrap();
            std::fs::write(root.join(names[1]), second).unwrap();
        };

        // The torrent that is already there, complete.
        let root = dir.path().join("Show.S01");
        write(&root, ["e1.mkv", "e2.mkv"], &e2);
        let original = ferrite_engine::create_torrent(&root, 32768, &[]).unwrap();
        let file = dir.path().join("original.torrent");
        std::fs::write(&file, &original).unwrap();
        let hash = call(&c, "torrents.add", &json!({ "source": file.to_string_lossy(), "category": "tv" })).unwrap()["hash"].as_str().unwrap().to_string();
        tick_until(&c, "the original is seeding", || c.session.torrents()[0].state == TorrentState::Seeding).await;
        let seeding = |name: &str| c.session.torrents().iter().any(|t| t.name == name && t.state == TorrentState::Seeding);

        // The same layout from another tracker: shares the folder.
        let same = ferrite_engine::create_torrent(&root, 16384, &[]).unwrap();
        let same_file = dir.path().join("same.torrent");
        std::fs::write(&same_file, &same).unwrap();
        assert!(call(&c, "torrents.cross_seed", &json!({ "hash": hash, "source": file.to_string_lossy() })).is_err(), "itself");
        let added = call(&c, "torrents.cross_seed", &json!({ "hash": hash, "source": same_file.to_string_lossy() })).unwrap();
        assert_eq!((&added["mode"], &added["save_path"]), (&json!("direct"), &json!(dir.path().to_string_lossy())));
        tick_until(&c, "the direct cross-seed is seeding", || c.session.torrents().len() == 2 && c.session.torrents().iter().all(|t| t.state == TorrentState::Seeding)).await;
        let direct = call(&c, "torrents.get", &json!({ "hash": added["hash"] })).unwrap();
        assert_eq!((&direct["tags"], &direct["category"], &direct["cross_seed_of"]), (&json!(["cross-seed"]), &json!("tv"), &json!(hash)));
        assert!(call(&c, "torrents.cross_seed", &json!({ "hash": hash, "source": same_file.to_string_lossy() })).is_err(), "twice");

        // The same content under other names: seeded through hard links.
        let scratch = tempfile::tempdir().unwrap();
        let renamed_root = scratch.path().join("show.s01.GROUP");
        write(&renamed_root, ["show.s01e01.mkv", "show.s01e02.mkv"], &e2);
        let renamed = ferrite_engine::create_torrent(&renamed_root, 32768, &[]).unwrap();
        let renamed_file = dir.path().join("renamed.torrent");
        std::fs::write(&renamed_file, &renamed).unwrap();
        let added = call(&c, "torrents.cross_seed", &json!({ "hash": hash, "source": renamed_file.to_string_lossy() })).unwrap();
        assert_eq!(added["mode"], "linked");
        let link_root = PathBuf::from(added["save_path"].as_str().unwrap());
        assert!(link_root.starts_with(&links));
        tick_until(&c, "the linked cross-seed is seeding", || seeding("show.s01.GROUP")).await;
        assert_eq!(std::fs::read(link_root.join("show.s01.GROUP").join("show.s01e02.mkv")).unwrap(), e2);

        // Same sizes, other content: checked, found wanting, and taken out
        // again without touching the original.
        let wrong_root = scratch.path().join("show.s01.FAKE");
        write(&wrong_root, ["a.mkv", "b.mkv"], &vec![9u8; e2.len()]);
        let wrong = ferrite_engine::create_torrent(&wrong_root, 32768, &[]).unwrap();
        let wrong_file = dir.path().join("wrong.torrent");
        std::fs::write(&wrong_file, &wrong).unwrap();
        let added = call(&c, "torrents.cross_seed", &json!({ "hash": hash, "source": wrong_file.to_string_lossy() })).unwrap();
        assert_eq!(c.session.torrents().len(), 4);
        tick_until(&c, "the wrong cross-seed is gone", || c.session.torrents().len() == 3).await;
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(!PathBuf::from(added["save_path"].as_str().unwrap()).join("show.s01.FAKE").join("a.mkv").exists(), "its links are removed");
        assert_eq!(std::fs::read(root.join("e2.mkv")).unwrap(), e2, "the original is untouched");
        assert!(seeding("Show.S01"));

        // Other sizes: refused before anything is added.
        let other_root = scratch.path().join("other");
        write(&other_root, ["a.mkv", "b.mkv"], &[7u8; 10]);
        let other_file = dir.path().join("other.torrent");
        std::fs::write(&other_file, ferrite_engine::create_torrent(&other_root, 32768, &[]).unwrap()).unwrap();
        let refused = call(&c, "torrents.cross_seed", &json!({ "hash": hash, "source": other_file.to_string_lossy() })).unwrap_err();
        assert!(refused.contains("nothing matches"), "{refused}");

        // Removing a linked cross-seed with its files removes links only.
        let linked_hash = c.session.torrents().iter().find(|t| t.name == "show.s01.GROUP").unwrap().info_hash;
        c.session.remove(&linked_hash, true).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(!link_root.join("show.s01.GROUP").exists());
        assert_eq!(std::fs::read(root.join("e1.mkv")).unwrap(), e1);
    }

    /// A stand-in for Prowlarr: answers a Torznab search with one release
    /// and serves its .torrent.
    async fn fake_indexer(torrent: Vec<u8>, size: u64) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let torrent = torrent.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("");
                    let body: Vec<u8> = if path.starts_with("/dl/") {
                        torrent
                    } else if path.contains("apikey=key") && path.contains("t=search") && path.contains("q=Show.S01") {
                        format!(
                            "<rss><channel><item><title>show.s01.GROUP</title><link>http://{addr}/dl/1.torrent</link>\
                             <torznab:attr name=\"size\" value=\"{size}\"/></item>\
                             <item><title>Show.S01.2160p</title><link>http://{addr}/dl/2.torrent</link><size>{}</size></item>\
                             </channel></rss>",
                            size * 4
                        )
                        .into_bytes()
                    } else {
                        Vec::new()
                    };
                    let status = if body.is_empty() { "404 Not Found" } else { "200 OK" };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        addr
    }

    /// A stand-in site: `/feed` serves whatever `feed` holds at the moment,
    /// `/dl/<name>` the torrent of that name.
    async fn fake_feed(feed: std::sync::Arc<Mutex<String>>, torrents: Vec<(&'static str, Vec<u8>)>) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let (feed, torrents) = (feed.clone(), torrents.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("");
                    let body: Vec<u8> = match path.strip_prefix("/dl/") {
                        Some(name) => torrents.iter().find(|(n, _)| *n == name).map(|(_, t)| t.clone()).unwrap_or_default(),
                        None if path == "/feed" => feed.lock().unwrap().clone().into_bytes(),
                        None => Vec::new(),
                    };
                    let status = if body.is_empty() { "404 Not Found" } else { "200 OK" };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        addr
    }

    /// A magnet link without its metadata has no files to move, and says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_without_metadata_cannot_be_moved() {
        let dir = tempfile::tempdir().unwrap();
        let c = controller(dir.path());
        let magnet = "11".repeat(20);
        call(&c, "torrents.add", &json!({ "source": magnet, "paused": true })).unwrap();
        let refused = call(&c, "torrents.set_location", &json!({ "hash": magnet, "path": dir.path().join("elsewhere").to_string_lossy() })).unwrap_err();
        assert!(refused.contains("metadata"), "{refused}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rss_feeds_and_rules() {
        let dir = tempfile::tempdir().unwrap();
        let c = std::sync::Arc::new(controller(dir.path()));
        // The calls block on HTTP, so they run where blocking is allowed.
        let rpc = |method: &'static str, params: Value| {
            let c = c.clone();
            async move { tokio::task::spawn_blocking(move || call(&c, method, &params)).await.unwrap() }
        };
        let torrent = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, name.repeat(5000)).unwrap();
            ferrite_engine::create_torrent(&path, 32768, &[]).unwrap()
        };
        let feed = std::sync::Arc::new(Mutex::new(String::new()));
        let addr = fake_feed(feed.clone(), vec![("b.torrent", torrent("b.bin")), ("d.torrent", torrent("d.bin"))]).await;
        let item = |title: &str, file: &str| format!("<item><title>{title}</title><guid>{title}</guid><enclosure url=\"http://{addr}/dl/{file}\"/></item>");
        let publish = |items: &[String]| *feed.lock().unwrap() = format!("<rss><channel><title>Releases</title>{}</channel></rss>", items.concat());
        let url = format!("http://{addr}/feed");

        assert!(rpc("rss.add_feed", json!({ "url": "ftp://nope" })).await.is_err());
        // Something that is not a feed is added, and says what is wrong.
        let listed = rpc("rss.add_feed", json!({ "url": format!("http://{addr}/nothing") })).await.unwrap();
        assert_eq!(listed["feeds"][0]["error"], "HTTP 404");
        rpc("rss.remove_feed", json!({ "url": format!("http://{addr}/nothing") })).await.unwrap();

        // What is in a feed when it is added is listed, not downloaded.
        rpc("rss.set_rule", json!({ "name": "show", "must_contain": "show 1080p", "must_not_contain": "cam", "category": "tv", "tags": "rss, auto", "paused": true })).await.unwrap();
        publish(&[item("Show S01E01 1080p", "b.torrent")]);
        let listed = rpc("rss.add_feed", json!({ "url": url })).await.unwrap();
        assert!(rpc("rss.add_feed", json!({ "url": url })).await.is_err(), "the same feed twice");
        let f = &listed["feeds"][0];
        assert_eq!((&f["name"], &f["error"], f["items"].as_array().unwrap().len()), (&json!("Releases"), &json!(null), 1));
        assert!(c.session.torrents().is_empty());
        assert!(rpc("rss.set_rule", json!({ "name": "show", "feeds": "http://unknown/feed" })).await.is_err());
        let rule = rpc("rss.set_rule", json!({ "name": "show", "feeds": [url] })).await.unwrap();
        assert_eq!((&rule["must_contain"], &rule["paused"], &rule["tags"]), (&json!("show 1080p"), &json!(true), &json!(["rss", "auto"])), "other fields are kept");

        // New items are matched against the rules.
        publish(&[item("Other thing", "d.torrent"), item("Show S01E02 CAM 1080p", "missing.torrent"), item("Show S01E02 1080p", "gone.torrent"), item("Show S01E01 1080p", "b.torrent")]);
        assert_eq!(rpc("rss.refresh", json!({})).await.unwrap(), json!({ "feeds": 1, "added": 0 }), "its torrent cannot be fetched");
        let listed = rpc("rss.list", json!({})).await.unwrap();
        let items = listed["feeds"][0]["items"].as_array().unwrap();
        assert_eq!((items.len(), &items[2]["error"]), (4, &json!("HTTP 404")));
        assert!(items[1]["error"].is_null() && items[1]["added"].is_null(), "excluded by the rule: {listed}");

        publish(&[item("Show S01E03 1080p", "b.torrent"), item("Other thing", "d.torrent")]);
        assert_eq!(rpc("rss.refresh", json!({ "url": url })).await.unwrap(), json!({ "feeds": 1, "added": 1 }));
        // A torrent added paused is still checked first, so wait for that.
        let mut all = c.session.torrents();
        for _ in 0..100 {
            if all.len() == 1 && all[0].state != TorrentState::Checking {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            all = c.session.torrents();
        }
        assert_eq!((all.len(), all[0].name.as_str(), all[0].state), (1, "b.bin", TorrentState::Paused));
        let t = call(&c, "torrents.list", &json!({})).unwrap();
        assert_eq!((&t[0]["category"], &t[0]["tags"]), (&json!("tv"), &json!(["auto", "rss"])));
        assert_eq!(rpc("rss.refresh", json!({})).await.unwrap()["added"], 0, "nothing is added twice");

        // Anything listed can be added by hand, without a rule.
        let got = rpc("rss.download", json!({ "feed": url, "id": "Other thing" })).await.unwrap();
        assert_eq!(got["hash"].as_str().unwrap().len(), 40);
        assert_eq!(c.session.torrents().len(), 2);
        assert_eq!(rpc("rss.download", json!({ "feed": url, "id": "Other thing" })).await.unwrap_err(), "already in the list");
        assert!(rpc("rss.download", json!({ "feed": url, "id": "gone" })).await.is_err());

        // With automatic downloads off, feeds are only read.
        c.set("rss.auto_download", "false").unwrap();
        publish(&[item("Show S01E04 1080p", "d.torrent")]);
        assert_eq!(rpc("rss.refresh", json!({})).await.unwrap()["added"], 0);

        // Feeds, rules and what has been seen survive a restart.
        let saved = rss::Rss::load(&dir.path().join("state").join(rss::FILE));
        let saved = serde_json::to_value(saved.json_for_tests()).unwrap();
        assert_eq!((&saved["feeds"][0]["url"], &saved["rules"][0]["name"]), (&json!(url), &json!("show")));
        assert_eq!(saved["feeds"][0]["items"][0]["title"], "Show S01E04 1080p");

        rpc("rss.remove_feed", json!({ "url": url })).await.unwrap();
        let listed = rpc("rss.remove_rule", json!({ "name": "show" })).await.unwrap();
        assert_eq!(listed, json!({ "feeds": [], "rules": [] }));
        assert!(rpc("rss.remove_rule", json!({ "name": "show" })).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn finds_cross_seeds_on_indexers() {
        let dir = tempfile::tempdir().unwrap();
        let c = std::sync::Arc::new(controller(dir.path()));
        c.set("cross_seed.link_dir", &dir.path().join("links").to_string_lossy()).unwrap();
        let write = |root: &Path, names: [&str; 2]| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join(names[0]), vec![1u8; 90_000]).unwrap();
            std::fs::write(root.join(names[1]), vec![2u8; 50_001]).unwrap();
        };
        let root = dir.path().join("Show.S01");
        write(&root, ["e1.mkv", "e2.mkv"]);
        let file = dir.path().join("original.torrent");
        std::fs::write(&file, ferrite_engine::create_torrent(&root, 32768, &[]).unwrap()).unwrap();
        let hash = call(&c, "torrents.add", &json!({ "source": file.to_string_lossy() })).unwrap()["hash"].as_str().unwrap().to_string();
        tick_until(&c, "the original is seeding", || c.session.torrents()[0].state == TorrentState::Seeding).await;

        let search = |c: std::sync::Arc<Controller>, hash: String| async move {
            tokio::task::spawn_blocking(move || call(&c, "torrents.find_cross_seeds", &json!({ "hash": hash }))).await.unwrap()
        };
        assert!(search(c.clone(), hash.clone()).await.unwrap_err().contains("no indexers"));

        // The same release elsewhere, under other names.
        let scratch = tempfile::tempdir().unwrap();
        let other_root = scratch.path().join("show.s01.GROUP");
        write(&other_root, ["show.s01e01.mkv", "show.s01e02.mkv"]);
        let other = ferrite_engine::create_torrent(&other_root, 32768, &[]).unwrap();
        let addr = fake_indexer(other, 140_001).await;
        c.set("cross_seed.indexers", &format!("http://{addr}/1/api?apikey=key, http://{addr}/2/api?apikey=wrong")).unwrap();

        let found = search(c.clone(), hash.clone()).await.unwrap();
        assert_eq!((&found["indexers"], &found["added"]), (&json!(2), &json!(1)), "{found}");
        let results = found["results"].as_array().unwrap();
        // One release added; the much larger one was not even fetched; the
        // second indexer failed without stopping the search.
        assert_eq!(results.len(), 2, "{found}");
        assert_eq!((&results[0]["title"], &results[0]["added"]["mode"]), (&json!("show.s01.GROUP"), &json!("linked")));
        assert_eq!(results[1]["error"], "HTTP 404");
        assert!(!found.to_string().contains("apikey=key"), "keys are not echoed: {found}");
        tick_until(&c, "the cross-seed is seeding", || {
            c.session.torrents().iter().any(|t| t.name == "show.s01.GROUP" && t.state == TorrentState::Seeding)
        })
        .await;

        // Searching again finds nothing new, and the keys stay out of the settings list.
        let again = search(c.clone(), hash).await.unwrap();
        assert_eq!(again["added"], 0);
        assert!(again["results"][0]["skipped"].as_str().unwrap().contains("already"));
        let listed = call(&c, "settings.list", &json!({})).unwrap().to_string();
        assert!(listed.contains("apikey=…") && !listed.contains("apikey=key"));
        assert!(call(&c, "settings.set", &json!({ "key": "cross_seed.indexers", "value": "http://evil/api" })).is_err());

        // Switched on, a download that completes is searched for by itself.
        assert_eq!(call(&c, "cross_seed.history", &json!({})).unwrap(), json!([]));
        c.start_background();
        c.set("cross_seed.on_complete", "true").unwrap();
        let second = dir.path().join("Show.S01.Part2");
        write(&second, ["a.mkv", "b.mkv"]);
        let second_file = dir.path().join("second.torrent");
        std::fs::write(&second_file, ferrite_engine::create_torrent(&second, 32768, &[]).unwrap()).unwrap();
        call(&c, "torrents.add", &json!({ "source": second_file.to_string_lossy() })).unwrap();
        tick_until(&c, "the automatic search has run", || !c.cross_seed_history().is_empty()).await;
        let history = call(&c, "cross_seed.history", &json!({})).unwrap();
        assert_eq!((&history[0]["name"], &history[0]["added"]), (&json!("Show.S01.Part2"), &json!(0)), "{history}");
    }

    /// Tick the controller, as a frontend does, until `done`.
    /// cross-seed's announce API, as autobrr calls it: a release that is
    /// already here is cross-seeded, anything else is left alone and its
    /// .torrent is not even fetched.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_announced_release_is_cross_seeded() {
        let dir = tempfile::tempdir().unwrap();
        let c = std::sync::Arc::new(controller(dir.path()));
        c.set("cross_seed.link_dir", &dir.path().join("links").to_string_lossy()).unwrap();
        let write = |root: &Path, names: [&str; 2]| {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join(names[0]), vec![1u8; 90_000]).unwrap();
            std::fs::write(root.join(names[1]), vec![2u8; 50_001]).unwrap();
        };
        let root = dir.path().join("Show.S01.1080p.WEB-GROUP");
        write(&root, ["e1.mkv", "e2.mkv"]);
        let file = dir.path().join("original.torrent");
        std::fs::write(&file, ferrite_engine::create_torrent(&root, 32768, &[]).unwrap()).unwrap();
        call(&c, "torrents.add", &json!({ "source": file.to_string_lossy() })).unwrap();
        tick_until(&c, "the original is seeding", || c.session.torrents()[0].state == TorrentState::Seeding).await;

        // The same release from another tracker: same data, other names.
        let scratch = tempfile::tempdir().unwrap();
        let other_root = scratch.path().join("Show S01 1080p WEB GROUP");
        write(&other_root, ["show.s01e01.mkv", "show.s01e02.mkv"]);
        let other = fake_indexer(ferrite_engine::create_torrent(&other_root, 32768, &[]).unwrap(), 0).await;
        // And one with the right name whose data is something else.
        let wrong_root = scratch.path().join("wrong").join("Show.S01.1080p.WEB-GROUP");
        std::fs::create_dir_all(&wrong_root).unwrap();
        std::fs::write(wrong_root.join("e1.mkv"), vec![9u8; 90_000]).unwrap();
        std::fs::write(wrong_root.join("e2.mkv"), vec![9u8; 50_001]).unwrap();
        let wrong = fake_indexer(ferrite_engine::create_torrent(&wrong_root, 32768, &[]).unwrap(), 0).await;

        let (addr, _) = web::start(c.clone(), &tokio::runtime::Handle::current(), "127.0.0.1".parse().unwrap(), 0).unwrap();
        let http = reqwest::Client::new();
        let announce = |key: &'static str, body: Value| {
            let request = http.post(format!("http://{addr}/api/announce")).header("X-Api-Key", key).json(&body);
            async move {
                let reply = request.send().await.unwrap();
                (reply.status().as_u16(), reply.text().await.unwrap())
            }
        };
        let release = |name: &str, from: std::net::SocketAddr| json!({ "name": name, "guid": format!("http://{from}/dl/1.torrent"), "link": format!("http://{from}/dl/1.torrent"), "tracker": "T" });

        // Shut until a key is set, and then only for that key.
        assert_eq!(announce("secret", release("Show.S01.1080p.WEB-GROUP", other)).await.0, 403);
        c.set("cross_seed.api_key", "secret").unwrap();
        assert_eq!(announce("guess", release("Show.S01.1080p.WEB-GROUP", other)).await.0, 401);
        assert_eq!(announce("secret", json!({ "tracker": "T" })).await.0, 400);

        // Not here: nothing happens, and the link (which leads nowhere) is not followed.
        let nowhere: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert_eq!(announce("secret", release("Other.Show.S02.1080p.WEB-GROUP", nowhere)).await, (204, String::new()));

        // Here under the same name, but the announced torrent is other data:
        // it is added, checked, found wanting and taken out again.
        let (status, body) = announce("secret", release("Show.S01.1080p.WEB-GROUP", wrong)).await;
        assert_eq!(status, 200, "{body}");
        tick_until(&c, "the wrong data is thrown out", || c.session.torrents().len() == 1).await;

        // The real thing, named the way another tracker names it.
        let (status, body) = announce("secret", release("show s01 1080p web group", other)).await;
        assert_eq!(status, 200, "{body}");
        let added: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(added["added"]["mode"], "linked", "{body}");
        tick_until(&c, "the cross-seed is seeding", || {
            c.session.torrents().iter().any(|t| t.name == "Show S01 1080p WEB GROUP" && t.state == TorrentState::Seeding)
        })
        .await;
        // Announced again: still fine, nothing new.
        let (status, body) = announce("secret", release("Show.S01.1080p.WEB-GROUP", other)).await;
        assert!(status == 200 && body.contains("\"already\":true"), "{status} {body}");
        assert_eq!(c.session.torrents().len(), 2);

        // The key goes by query string too, and never shows in the settings list.
        let by_query = http.post(format!("http://{addr}/api/announce?apikey=secret")).form(&[("name", "Nothing.Like.It"), ("link", "http://127.0.0.1:9/x")]).send().await.unwrap();
        assert_eq!(by_query.status().as_u16(), 204);
        assert!(!call(&c, "settings.list", &json!({})).unwrap().to_string().contains("secret"));

        assert_eq!(cross_seed::release_key("Show.S01E02.1080p.WEB.h264-GRP.mkv"), "show.s01e02.1080p.web.h264.grp");
        assert_eq!(cross_seed::release_key(" Show S01E02 1080p WEB h264-GRP "), "show.s01e02.1080p.web.h264.grp");
    }

    async fn tick_until(c: &Controller, what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            c.tick();
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("timed out waiting until {what}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn labels_rules_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let c = controller(dir.path());
        let incomplete = dir.path().join("incomplete");
        c.set("downloads.incomplete_path", &incomplete.to_string_lossy()).unwrap();
        c.set("downloads.incomplete_path_enabled", "true").unwrap();

        // The data is already in the folder for incomplete torrents, so the
        // torrent is complete as soon as it has been checked.
        std::fs::create_dir_all(incomplete.join("show")).unwrap();
        std::fs::write(incomplete.join("show").join("ep.bin"), vec![3u8; 90_000]).unwrap();
        let torrent = ferrite_engine::create_torrent(&incomplete.join("show"), 32768, &[]).unwrap();
        let file = dir.path().join("show.torrent");
        std::fs::write(&file, &torrent).unwrap();

        let added = call(&c, "torrents.add", &json!({ "source": file.to_string_lossy(), "category": "tv", "tags": ["hd", "keep"] })).unwrap();
        let hash = added["hash"].as_str().unwrap().to_string();
        assert_eq!(added["save_path"], json!(dir.path().to_string_lossy()), "the save path is where it ends up");
        assert_eq!(added["download_path"], json!(incomplete.to_string_lossy()));
        assert_eq!((&added["category"], &added["tags"]), (&json!("tv"), &json!(["hd", "keep"])));

        // Complete: it moves to its save path by itself.
        let hash_bytes = c.session.torrents()[0].info_hash;
        tick_until(&c, "the torrent has moved", || {
            let t = c.session.status(&hash_bytes).unwrap();
            t.save_dir == dir.path() && t.state == TorrentState::Seeding
        })
        .await;
        assert!(dir.path().join("show").join("ep.bin").exists() && !incomplete.join("show").exists());
        tick_until(&c, "the move is forgotten", || c.pending_move(&hash_bytes).is_none()).await;
        assert_eq!(call(&c, "torrents.get", &json!({ "hash": hash })).unwrap()["download_path"], Value::Null);

        // Tags.
        assert_eq!(call(&c, "torrents.list", &json!({ "tag": "hd" })).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(call(&c, "torrents.list", &json!({ "tag": "nope" })).unwrap(), json!([]));
        call(&c, "torrents.set_tags", &json!({ "hash": hash, "remove": ["hd"], "add": "new, keep" })).unwrap();
        assert_eq!(call(&c, "torrents.get", &json!({ "hash": hash })).unwrap()["tags"], json!(["keep", "new"]));
        assert_eq!(call(&c, "tags.list", &json!({})).unwrap(), json!(["hd", "keep", "new"]));
        assert_eq!(call(&c, "tags.remove", &json!({ "tags": ["keep", "hd"] })).unwrap(), json!(["new"]));
        assert_eq!(call(&c, "torrents.get", &json!({ "hash": hash })).unwrap()["tags"], json!(["new"]));
        assert!(call(&c, "torrents.set_tags", &json!({ "hash": hash })).is_err());

        // Limits of its own, moving, and checking again.
        call(&c, "torrents.set_limits", &json!({ "hash": hash, "download_limit": 100, "ratio_limit": "none" })).unwrap();
        let t = c.session.status(&hash_bytes).unwrap();
        assert_eq!((t.down_limit, t.up_limit), (100 * 1024, 0));
        let got = call(&c, "torrents.get", &json!({ "hash": hash })).unwrap();
        assert_eq!((&got["download_limit"], &got["ratio_limit"], &got["seed_minutes"]), (&json!(100), &json!(-1), &Value::Null));
        assert!(call(&c, "torrents.set_limits", &json!({ "hash": hash, "ratio_limit": "lots" })).is_err());
        let elsewhere = dir.path().join("elsewhere");
        call(&c, "torrents.set_location", &json!({ "hash": hash, "path": elsewhere.to_string_lossy() })).unwrap();
        tick_until(&c, "the torrent has moved again", || {
            let t = c.session.status(&hash_bytes).unwrap();
            t.save_dir == elsewhere && t.state == TorrentState::Seeding
        })
        .await;
        assert_eq!(c.session.status(&hash_bytes).unwrap().down_limit, 100 * 1024, "limits survive a move");

        call(&c, "torrents.recheck", &json!({ "hash": hash })).unwrap();
        tick_until(&c, "the check is done", || c.session.status(&hash_bytes).unwrap().state == TorrentState::Seeding).await;

        // A rule on the category: stop seeding at once. What happens then
        // is the user's choice, and not something a client may change.
        assert!(call(&c, "settings.set", &json!({ "key": "bittorrent.limit_action", "value": "delete" })).is_err());
        c.set("bittorrent.limit_action", "remove").unwrap();
        assert!(call(&c, "categories.create", &json!({ "name": "tv", "ratio_limit": "lots" })).is_err());
        call(&c, "categories.create", &json!({ "name": "tv", "ratio_limit": "1.5" })).unwrap();
        assert_eq!(c.categories()["tv"].limits.ratio, Some(Some(1.5)), "numbers may arrive as text");
        call(&c, "categories.create", &json!({ "name": "tv", "seed_minutes": 0, "ratio_limit": "default", "save_path": "" })).unwrap();
        let listed = call(&c, "categories.list", &json!({})).unwrap();
        assert_eq!((&listed[0]["name"], &listed[0]["seed_minutes"], &listed[0]["ratio_limit"]), (&json!("tv"), &json!(0), &Value::Null));
        tick_until(&c, "the torrent is removed", || c.session.torrents().is_empty()).await;
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        assert!(elsewhere.join("show").join("ep.bin").exists(), "the files are kept");

        // What is remembered survives a restart of the control layer.
        let again = Controller::new(c.session.clone(), c.config(), dir.path().join("config.toml"));
        assert_eq!(again.tags(), ["new"]);
        assert_eq!(again.categories()["tv"].limits.seed_minutes, Some(Some(0)));
    }
}
