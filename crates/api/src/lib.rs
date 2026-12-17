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
pub mod web;

use std::path::{Path, PathBuf};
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
}

fn stamp_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl Controller {
    pub fn new(session: Session, config: Config, path: PathBuf) -> Controller {
        let stamp = stamp_of(&path);
        Controller { session, config: Mutex::new(config), path, stamp: Mutex::new(stamp), generation: AtomicU64::new(0), ticks: AtomicU64::new(0) }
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
        if self.ticks.fetch_add(1, Ordering::Relaxed) % 4 == 0 {
            self.scan_watch_folder();
        }
        changed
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

fn torrent_json(t: &TorrentStatus) -> Value {
    json!({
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
            let list: Vec<Value> = s
                .torrents()
                .iter()
                .filter(|t| wanted.is_none_or(|w| state_name(t.state) == w))
                .map(torrent_json)
                .collect();
            Ok(Value::Array(list))
        }
        "torrents.get" => {
            let hash = find_hash(&s.torrents(), str_param(params, "hash")?)?;
            Ok(torrent_json(&s.status(&hash).map_err(e)?))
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
            let save = params.get("save_path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(PathBuf::from);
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
                return Ok(torrent_json(&s.status(&hash).map_err(e)?));
            }
            let source = str_param(params, "source")?.trim();
            let is_hash = source.len() == 40 && source.bytes().all(|b| b.is_ascii_hexdigit());
            let hash = if source.starts_with("magnet:") || is_hash {
                s.add_magnet(source, save).map_err(e)?
            } else {
                s.add_torrent_file(Path::new(source), save).map_err(|err| format!("{source}: {err}"))?
            };
            match params.get("paused").and_then(Value::as_bool) {
                Some(true) => s.pause(&hash).map_err(e)?,
                Some(false) => s.resume(&hash).map_err(e)?,
                None => {}
            }
            Ok(torrent_json(&s.status(&hash).map_err(e)?))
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
