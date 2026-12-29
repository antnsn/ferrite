//! The part of qBittorrent's Web API (v2) that Sonarr, Radarr, Lidarr,
//! Readarr and Prowlarr use, so Ferrite can be added to them as a
//! "qBittorrent" download client. Served by the web interface under
//! `/api/v2/`, behind the same password.
//!
//! This is a compatibility surface, not a second API: everything maps onto
//! the [`Controller`]. It claims to be qBittorrent 4.6 (Web API 2.9.3), the
//! last version before pause/resume were renamed, and answers the newer
//! names too.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrite_engine::{AddOptions, InfoHash, QueueMove, Session, TorrentState, TorrentStatus, hex};
use serde_json::{Value, json};

use crate::web::{Request, Response};
use crate::{Controller, ShareLimits};

pub const WEBAPI_VERSION: &str = "2.9.3";
pub const APP_VERSION: &str = "v4.6.7";
/// qBittorrent's "no ETA".
const ETA_UNKNOWN: u64 = 8_640_000;

/// Decode `a=b&c=d` (query strings and urlencoded bodies).
pub fn parse_urlencoded(text: &str, into: &mut HashMap<String, String>) {
    let decode = |s: &str| {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                    match u8::from_str_radix(hex, 16) {
                        Ok(b) => {
                            out.push(b);
                            i += 2;
                        }
                        Err(_) => out.push(b'%'),
                    }
                }
                b => out.push(b),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    for pair in text.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        into.insert(decode(k), decode(v));
    }
}

/// The fields and uploaded files of a request, whatever its encoding.
pub struct Form {
    pub fields: HashMap<String, String>,
    /// (field name, file contents)
    pub files: Vec<(String, Vec<u8>)>,
}

impl Form {
    pub fn parse(req: &Request) -> Form {
        let mut form = Form { fields: HashMap::new(), files: Vec::new() };
        parse_urlencoded(&req.query, &mut form.fields);
        let content_type = req.header("content-type").unwrap_or("");
        if let Some(boundary) = content_type.split(';').find_map(|p| p.trim().strip_prefix("boundary=")) {
            form.multipart(&req.body, boundary.trim_matches('"'));
        } else if let Ok(text) = std::str::from_utf8(&req.body) {
            parse_urlencoded(text, &mut form.fields);
        }
        form
    }

    fn multipart(&mut self, body: &[u8], boundary: &str) {
        let delimiter = format!("--{boundary}").into_bytes();
        let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
        let mut rest = body;
        while let Some(start) = find(rest, &delimiter) {
            rest = &rest[start + delimiter.len()..];
            if rest.starts_with(b"--") {
                break;
            }
            let Some(head_end) = find(rest, b"\r\n\r\n") else { break };
            let head = String::from_utf8_lossy(&rest[..head_end]).into_owned();
            let content = &rest[head_end + 4..];
            let end = find(content, &delimiter).unwrap_or(content.len());
            // The part ends with the CRLF that precedes the next delimiter.
            let data = content[..end].strip_suffix(b"\r\n").unwrap_or(&content[..end]);
            let disposition = head.lines().find(|l| l.to_ascii_lowercase().starts_with("content-disposition")).unwrap_or("");
            let attr = |name: &str| {
                disposition.split(';').find_map(|p| p.trim().strip_prefix(name)?.strip_prefix('=').map(|v| v.trim_matches('"').to_string()))
            };
            if let Some(name) = attr("name") {
                if attr("filename").is_some() {
                    self.files.push((name, data.to_vec()));
                } else {
                    self.fields.insert(name, String::from_utf8_lossy(data).into_owned());
                }
            }
            rest = &content[end..];
        }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }

    fn flag(&self, name: &str) -> Option<bool> {
        self.get(name).map(|v| v.eq_ignore_ascii_case("true"))
    }
}

fn parse_hash(text: &str) -> Option<InfoHash> {
    let text = text.trim();
    if text.len() != 40 {
        return None;
    }
    let mut hash = [0u8; 20];
    for (i, b) in hash.iter_mut().enumerate() {
        *b = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(hash)
}

/// `hashes=a|b|c` or `hashes=all`; unknown hashes are skipped, as qBittorrent does.
fn hashes(s: &Session, form: &Form) -> Vec<InfoHash> {
    let all: Vec<InfoHash> = s.torrents().iter().map(|t| t.info_hash).collect();
    match form.get("hashes").or(form.get("hash")) {
        Some("all") => all,
        Some(list) => list.split('|').filter_map(parse_hash).filter(|h| all.contains(h)).collect(),
        None => Vec::new(),
    }
}

fn state_name(t: &TorrentStatus, pending_move: bool) -> &'static str {
    let done = t.total_size > 0 && t.completed == t.total_size;
    // Complete, but not yet out of the folder for incomplete torrents: a
    // client must not pick the files up from there.
    if done && pending_move && t.state != TorrentState::Error && t.state != TorrentState::Checking {
        return "moving";
    }
    match t.state {
        TorrentState::Metadata => "metaDL",
        TorrentState::Checking if done => "checkingUP",
        TorrentState::Checking => "checkingDL",
        // *arr flags stalledDL as a problem; reserve it for "nobody to download from".
        TorrentState::Downloading if t.down_rate == 0 && t.peers == 0 => "stalledDL",
        TorrentState::Downloading => "downloading",
        TorrentState::Seeding if t.up_rate == 0 => "stalledUP",
        TorrentState::Seeding => "uploading",
        TorrentState::Queued if done => "queuedUP",
        TorrentState::Queued => "queuedDL",
        TorrentState::Paused if done => "pausedUP",
        TorrentState::Paused => "pausedDL",
        TorrentState::Moving => "moving",
        TorrentState::Error => "error",
    }
}

fn path_text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The file or folder the torrent's content lives in.
fn content_path(s: &Session, t: &TorrentStatus) -> PathBuf {
    let first = s.files(&t.info_hash).ok().and_then(|f| f.first().map(|f| f.path.clone()));
    match first.as_ref().and_then(|p| p.components().next()) {
        Some(root) => t.save_dir.join(root),
        None => t.save_dir.clone(),
    }
}

fn limit_json(limit: Option<Option<f64>>) -> Value {
    match limit {
        None => json!(-2),
        Some(None) => json!(-1),
        Some(Some(n)) => json!(n),
    }
}

fn torrent_json(ctrl: &Controller, t: &TorrentStatus, position: usize, now: u64) -> Value {
    let s = &ctrl.session;
    let limits = ctrl.share_limits(&t.info_hash);
    let category = ctrl.category_of(&t.info_hash);
    let pending = ctrl.pending_move(&t.info_hash);
    let (down_kib, up_kib) = ctrl.rate_limits(&t.info_hash);
    json!({
        "hash": hex(&t.info_hash),
        "name": t.name,
        "size": t.total_size,
        "total_size": t.total_size,
        "progress": t.progress,
        "eta": t.eta.map_or(ETA_UNKNOWN, |d| d.as_secs().min(ETA_UNKNOWN)),
        "state": state_name(t, pending.is_some()),
        "category": category,
        "tags": ctrl.tags_of(&t.info_hash).join(", "),
        "save_path": path_text(pending.as_deref().unwrap_or(&t.save_dir)),
        "download_path": if pending.is_some() { path_text(&t.save_dir) } else { String::new() },
        "dl_limit": if down_kib == 0 { -1 } else { (down_kib * 1024) as i64 },
        "up_limit": if up_kib == 0 { -1 } else { (up_kib * 1024) as i64 },
        "content_path": path_text(&content_path(s, t)),
        "root_path": "",
        "ratio": if t.total_size > 0 { t.uploaded as f64 / t.total_size as f64 } else { 0.0 },
        "ratio_limit": limit_json(limits.ratio),
        "seeding_time": s.seed_time(&t.info_hash).map_or(0, |d| d.as_secs()),
        "seeding_time_limit": limit_json(limits.seed_minutes.map(|m| m.map(|m| m as f64))),
        "inactive_seeding_time_limit": -2,
        // Not tracked; "just now" keeps inactivity limits from ever firing.
        "last_activity": now,
        "added_on": t.added_on,
        "completion_on": t.completed_on,
        "dlspeed": t.down_rate,
        "upspeed": t.up_rate,
        "downloaded": t.downloaded,
        "uploaded": t.uploaded,
        "completed": t.completed,
        "amount_left": t.total_size.saturating_sub(t.completed),
        "num_seeds": t.seeds,
        "num_leechs": t.peers.saturating_sub(t.seeds),
        "priority": position + 1,
        "force_start": false,
        "auto_tmm": false,
        "tracker": t.tracker,
    })
}

fn preferences(ctrl: &Controller) -> Value {
    let cfg = ctrl.config();
    let time = |text: &str| ferrite_config::parse_time(text).unwrap_or(0);
    let (from, to) = (time(&cfg.speed.schedule_from), time(&cfg.speed.schedule_to));
    json!({
        "save_path": path_text(&cfg.downloads.save_path),
        "max_ratio_enabled": cfg.bittorrent.ratio_limit_enabled,
        "max_ratio": if cfg.bittorrent.ratio_limit_enabled { cfg.bittorrent.ratio_limit } else { -1.0 },
        "max_seeding_time_enabled": cfg.bittorrent.seed_time_limit_enabled,
        "max_seeding_time": if cfg.bittorrent.seed_time_limit_enabled { cfg.bittorrent.seed_time_limit as i64 } else { -1 },
        "max_inactive_seeding_time_enabled": false,
        "max_inactive_seeding_time": -1,
        // 0 = pause, 1 = remove, 3 = remove with files.
        "max_ratio_act": match cfg.bittorrent.limit_action.as_str() { "remove" => 1, "delete" => 3, _ => 0 },
        "temp_path_enabled": cfg.downloads.incomplete_path_enabled,
        "temp_path": path_text(&cfg.downloads.incomplete_path),
        "queueing_enabled": cfg.bittorrent.queueing,
        "max_active_downloads": cfg.bittorrent.max_active_downloads,
        "max_active_uploads": cfg.bittorrent.max_active_uploads,
        "max_active_torrents": cfg.bittorrent.max_active_torrents,
        // 0 = allow, 1 = require, 2 = disable.
        "encryption": match cfg.bittorrent.encryption.as_str() { "require" => 1, "disable" => 2, _ => 0 },
        // 0 = TCP and µTP, 1 = TCP, 2 = µTP.
        "bittorrent_protocol": match cfg.bittorrent.transport.as_str() { "tcp" => 1, "utp" => 2, _ => 0 },
        "dht": cfg.bittorrent.dht,
        "pex": cfg.bittorrent.pex,
        "listen_port": ctrl.session.listen_port(),
        "dl_limit": cfg.speed.download_limit as u64 * 1024,
        "up_limit": cfg.speed.upload_limit as u64 * 1024,
        "alt_dl_limit": cfg.speed.alt_download_limit as u64 * 1024,
        "alt_up_limit": cfg.speed.alt_upload_limit as u64 * 1024,
        "scheduler_enabled": cfg.speed.schedule_enabled,
        "schedule_from_hour": from / 60,
        "schedule_from_min": from % 60,
        "schedule_to_hour": to / 60,
        "schedule_to_min": to % 60,
        // 0 = every day, 1 = weekdays, 2 = weekends.
        "scheduler_days": match cfg.speed.schedule_days.as_str() { "weekdays" => 1, "weekends" => 2, _ => 0 },
        "ip_filter_enabled": cfg.connection.ip_filter_enabled,
        "ip_filter_path": path_text(&cfg.connection.ip_filter_path),
        "banned_IPs": cfg.connection.banned_ips.split(',').map(str::trim).filter(|e| !e.is_empty()).collect::<Vec<_>>().join("\n"),
        "start_paused_enabled": cfg.downloads.start_paused,
        "web_ui_port": cfg.web.port,
    })
}

/// A share limit as qBittorrent sends it: -2 = global, -1 = none.
fn parse_limit(text: Option<&str>) -> Option<Option<Option<f64>>> {
    let n: f64 = text?.trim().parse().ok()?;
    Some(if n <= -2.0 {
        None
    } else if n < 0.0 {
        Some(None)
    } else {
        Some(Some(n))
    })
}

fn add(ctrl: &Controller, form: &Form) -> Result<(), String> {
    let s = &ctrl.session;
    let category = form.get("category").map(str::trim).filter(|c| !c.is_empty());
    let save_dir = form
        .get("savepath")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| category.and_then(|c| ctrl.category_save_path(c)));
    let (save_dir, move_to) = ctrl.destination(save_dir);
    let tags: Vec<String> = form.get("tags").unwrap_or("").split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    let skip_check = form.flag("skip_checking").unwrap_or(false);
    // "stopped" is the name from qBittorrent 5; "paused" the one we advertise.
    let paused = form.flag("paused").or(form.flag("stopped"));
    let limits = ShareLimits {
        ratio: parse_limit(form.get("ratioLimit")).unwrap_or(None),
        seed_minutes: parse_limit(form.get("seedingTimeLimit")).unwrap_or(None).map(|m| m.map(|m| m as u64)),
    };

    let mut added = Vec::new();
    for (_, bytes) in form.files.iter().filter(|(name, _)| name == "torrents") {
        let options = AddOptions { save_dir: save_dir.clone(), paused, skip: Vec::new(), skip_check };
        added.push(s.add_torrent_with(bytes, options).map_err(|e| e.to_string())?);
    }
    for url in form.get("urls").unwrap_or("").lines().map(str::trim).filter(|u| !u.is_empty()) {
        if !url.starts_with("magnet:") {
            return Err("only magnet links and uploaded .torrent files are supported".into());
        }
        let hash = s.add_magnet(url, save_dir.clone()).map_err(|e| e.to_string())?;
        match paused {
            Some(true) => s.pause(&hash).map_err(|e| e.to_string())?,
            Some(false) => s.resume(&hash).map_err(|e| e.to_string())?,
            None => {}
        }
        added.push(hash);
    }
    if added.is_empty() {
        return Err("nothing to add".into());
    }
    for hash in &added {
        ctrl.move_when_complete(hash, move_to.clone());
        ctrl.add_tags(hash, &tags);
        if let Some(c) = category {
            ctrl.set_category(hash, c)?;
        }
        if limits != ShareLimits::default() {
            ctrl.set_share_limits(hash, limits);
        }
    }
    Ok(())
}

fn tag_list(form: &Form) -> Vec<String> {
    form.get("tags").unwrap_or("").split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect()
}

/// Handle a signed-in `/api/v2/...` request. Runs on a blocking thread.
pub fn handle(ctrl: &Controller, req: &Request) -> Response {
    let s = &ctrl.session;
    let form = Form::parse(req);
    let ok = || Response::text("200 OK", "");
    let not_found = || Response::text("404 Not Found", "");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let one = || form.get("hash").and_then(parse_hash).and_then(|h| s.status(&h).ok());

    match req.path.trim_start_matches("/api/v2/") {
        "app/webapiVersion" => Response::text("200 OK", WEBAPI_VERSION),
        "app/version" => Response::text("200 OK", APP_VERSION),
        "app/preferences" => Response::json("200 OK", preferences(ctrl)),
        "app/defaultSavePath" => Response::text("200 OK", &path_text(&s.download_dir())),
        "transfer/info" => {
            let all = s.torrents();
            Response::json(
                "200 OK",
                json!({
                    "dl_info_speed": all.iter().map(|t| t.down_rate).sum::<u64>(),
                    "up_info_speed": all.iter().map(|t| t.up_rate).sum::<u64>(),
                    "dht_nodes": s.dht_nodes().unwrap_or(0),
                    "connection_status": "connected",
                }),
            )
        }
        "transfer/speedLimitsMode" => Response::text("200 OK", if ctrl.config().speed.use_alt_limits { "1" } else { "0" }),
        "transfer/toggleSpeedLimitsMode" => {
            let on = ctrl.config().speed.use_alt_limits;
            match ctrl.set("speed.use_alt_limits", if on { "false" } else { "true" }) {
                Ok(()) => ok(),
                Err(e) => Response::text("500 Internal Server Error", &e),
            }
        }
        "transfer/banPeers" => {
            // host:port|host:port; IPv6 hosts come in brackets.
            let mut banned: Vec<String> = ctrl.config().connection.banned_ips.split(',').map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect();
            for peer in form.get("peers").unwrap_or("").split('|') {
                let host = peer.rsplit_once(':').map_or(peer, |(host, _)| host).trim().trim_matches(['[', ']']);
                if host.parse::<std::net::IpAddr>().is_ok() && !banned.iter().any(|b| b == host) {
                    banned.push(host.to_string());
                }
            }
            match ctrl.set("connection.banned_ips", &banned.join(", ")) {
                Ok(()) => ok(),
                Err(e) => Response::text("500 Internal Server Error", &e),
            }
        }
        "torrents/info" => {
            let category = form.get("category");
            let tag = form.get("tag");
            let wanted: Option<Vec<InfoHash>> = form.get("hashes").map(|l| l.split('|').filter_map(parse_hash).collect());
            let list: Vec<Value> = s
                .torrents()
                .iter()
                .enumerate()
                .filter(|(_, t)| category.is_none_or(|c| ctrl.category_of(&t.info_hash) == c))
                // An empty tag asks for the untagged ones.
                .filter(|(_, t)| tag.is_none_or(|tag| {
                    let tags = ctrl.tags_of(&t.info_hash);
                    if tag.is_empty() { tags.is_empty() } else { tags.iter().any(|t| t == tag) }
                }))
                .filter(|(_, t)| wanted.as_ref().is_none_or(|w| w.contains(&t.info_hash)))
                .map(|(i, t)| torrent_json(ctrl, t, i, now))
                .collect();
            Response::json("200 OK", Value::Array(list))
        }
        "torrents/properties" => match one() {
            Some(t) => Response::json(
                "200 OK",
                json!({
                    "hash": hex(&t.info_hash),
                    "name": t.name,
                    "save_path": path_text(ctrl.pending_move(&t.info_hash).as_deref().unwrap_or(&t.save_dir)),
                    "seeding_time": s.seed_time(&t.info_hash).map_or(0, |d| d.as_secs()),
                    "total_size": t.total_size,
                    "total_downloaded": t.downloaded,
                    "total_uploaded": t.uploaded,
                    "share_ratio": if t.total_size > 0 { t.uploaded as f64 / t.total_size as f64 } else { 0.0 },
                    "dl_speed": t.down_rate,
                    "up_speed": t.up_rate,
                    "peers": t.peers,
                    "seeds": t.seeds,
                    "eta": t.eta.map_or(ETA_UNKNOWN, |d| d.as_secs().min(ETA_UNKNOWN)),
                }),
            ),
            None => not_found(),
        },
        "torrents/files" => match one() {
            Some(t) => {
                let files: Vec<Value> = s
                    .files(&t.info_hash)
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        // qBittorrent always reports forward slashes.
                        let name = f.path.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
                        json!({ "index": i, "name": name, "size": f.length, "priority": if f.skipped { 0 } else { 1 }, "progress": t.progress })
                    })
                    .collect();
                Response::json("200 OK", Value::Array(files))
            }
            None => not_found(),
        },
        "torrents/add" => match add(ctrl, &form) {
            Ok(()) => Response::text("200 OK", "Ok."),
            // Including duplicates, as qBittorrent 4 answers them.
            Err(_) => Response::text("200 OK", "Fails."),
        },
        "torrents/delete" => {
            let delete_files = form.flag("deleteFiles").unwrap_or(false);
            for h in hashes(s, &form) {
                let _ = s.remove(&h, delete_files);
            }
            ok()
        }
        "torrents/pause" | "torrents/stop" => {
            for h in hashes(s, &form) {
                let _ = s.pause(&h);
            }
            ok()
        }
        "torrents/resume" | "torrents/start" => {
            for h in hashes(s, &form) {
                let _ = s.resume(&h);
            }
            ok()
        }
        // There is no forced start; starting is the closest thing.
        "torrents/setForceStart" => {
            if form.flag("value") == Some(true) {
                for h in hashes(s, &form) {
                    let _ = s.resume(&h);
                }
            }
            ok()
        }
        "torrents/topPrio" | "torrents/bottomPrio" => {
            let to = if req.path.ends_with("topPrio") { QueueMove::Top } else { QueueMove::Bottom };
            for h in hashes(s, &form) {
                let _ = s.move_in_queue(&h, to);
            }
            ok()
        }
        "torrents/setShareLimits" => {
            for h in hashes(s, &form) {
                let mut limits = ctrl.share_limits(&h);
                if let Some(ratio) = parse_limit(form.get("ratioLimit")) {
                    limits.ratio = ratio;
                }
                if let Some(time) = parse_limit(form.get("seedingTimeLimit")) {
                    limits.seed_minutes = time.map(|m| m.map(|m| m as u64));
                }
                ctrl.set_share_limits(&h, limits);
            }
            ok()
        }
        "torrents/categories" => {
            let map: serde_json::Map<String, Value> = ctrl
                .categories()
                .into_iter()
                .map(|(name, c)| (name.clone(), json!({ "name": name, "savePath": c.save_path })))
                .collect();
            Response::json("200 OK", Value::Object(map))
        }
        "torrents/createCategory" | "torrents/editCategory" => {
            match ctrl.create_category(form.get("category").unwrap_or(""), form.get("savePath").unwrap_or("")) {
                Ok(()) => ok(),
                Err(e) => Response::text("400 Bad Request", &e),
            }
        }
        "torrents/removeCategories" => {
            for name in form.get("categories").unwrap_or("").lines() {
                ctrl.remove_category(name.trim());
            }
            ok()
        }
        "torrents/setCategory" => {
            let category = form.get("category").unwrap_or("");
            for h in hashes(s, &form) {
                if let Err(e) = ctrl.set_category(&h, category) {
                    return Response::text("409 Conflict", &e);
                }
            }
            ok()
        }
        "torrents/tags" => Response::json("200 OK", json!(ctrl.tags())),
        "torrents/createTags" => {
            ctrl.create_tags(&tag_list(&form));
            ok()
        }
        "torrents/deleteTags" => {
            ctrl.delete_tags(&tag_list(&form));
            ok()
        }
        "torrents/addTags" | "torrents/removeTags" => {
            let tags = tag_list(&form);
            for h in hashes(s, &form) {
                if req.path.ends_with("addTags") {
                    ctrl.add_tags(&h, &tags);
                } else {
                    // No tags given takes them all off, as in qBittorrent.
                    ctrl.remove_tags(&h, &tags);
                }
            }
            ok()
        }
        "torrents/recheck" => {
            for h in hashes(s, &form) {
                let _ = s.recheck(&h);
            }
            ok()
        }
        "torrents/setLocation" => {
            let Some(to) = form.get("location").map(str::trim).filter(|p| !p.is_empty()) else {
                return Response::text("400 Bad Request", "location is empty");
            };
            for h in hashes(s, &form) {
                if let Err(e) = ctrl.set_location(&h, PathBuf::from(to)) {
                    return Response::text("409 Conflict", &e);
                }
            }
            ok()
        }
        "torrents/setDownloadLimit" | "torrents/setUploadLimit" => {
            // Bytes per second; 0 or less means unlimited.
            let Some(limit) = form.get("limit").and_then(|l| l.trim().parse::<i64>().ok()) else {
                return Response::text("400 Bad Request", "limit is missing");
            };
            let kib = (limit.max(0) as u64).div_ceil(1024);
            for h in hashes(s, &form) {
                if req.path.ends_with("setDownloadLimit") {
                    ctrl.set_rate_limits(&h, Some(kib), None);
                } else {
                    ctrl.set_rate_limits(&h, None, Some(kib));
                }
            }
            ok()
        }
        // Accepted and ignored: announces follow the trackers' own intervals.
        "torrents/reannounce" => ok(),
        _ => not_found(),
    }
}
