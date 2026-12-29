//! Ferrite's configuration: one TOML file that the Settings page, the CLI
//! and automation (AI agents, scripts) all read and write.
//!
//! [`FIELDS`] describes every setting once. The Settings page is generated
//! from it, the file's comments come from it, and the remote-control API
//! uses it for `get`/`set` by key, so the three can never drift apart.

use std::path::{Path, PathBuf};

use ferrite_engine::{Encryption, ProxyKind, SessionConfig, Settings, Transport};
use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "config.toml";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub downloads: Downloads,
    pub connection: Connection,
    pub proxy: Proxy,
    pub speed: Speed,
    pub bittorrent: BitTorrent,
    pub interface: Interface,
    pub agents: Agents,
    pub cross_seed: CrossSeed,
    pub rss: Rss,
    pub web: Web,
}

/// RSS feeds; the feeds and rules themselves live in `rss.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Rss {
    pub enabled: bool,
    pub refresh_minutes: u32,
    pub auto_download: bool,
}

impl Default for Rss {
    fn default() -> Self {
        Rss { enabled: true, refresh_minutes: 30, auto_download: true }
    }
}

/// Seeding existing data for other torrents of the same release.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct CrossSeed {
    pub link_dir: PathBuf,
    /// Torznab URLs with their API keys, separated by commas.
    pub indexers: String,
    /// Search the indexers whenever a download completes.
    pub on_complete: bool,
    /// The key for `POST /api/announce`; empty keeps that door shut.
    pub api_key: String,
}

impl Default for CrossSeed {
    fn default() -> Self {
        CrossSeed { link_dir: Paths::detect().default_download_dir.join("cross-seed"), indexers: String::new(), on_complete: false, api_key: String::new() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Downloads {
    pub save_path: PathBuf,
    pub start_paused: bool,
    pub add_dialog: bool,
    pub incomplete_path_enabled: bool,
    pub incomplete_path: PathBuf,
    pub watch_folder_enabled: bool,
    pub watch_folder: PathBuf,
    pub run_on_finished_enabled: bool,
    pub run_on_finished: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Connection {
    pub listen_port: u16,
    pub max_connections: u32,
    pub max_connections_per_torrent: u32,
    pub upnp: bool,
    pub ip_filter_enabled: bool,
    pub ip_filter_path: PathBuf,
    /// Addresses, CIDR blocks and `from-to` ranges, separated by commas.
    pub banned_ips: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Proxy {
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Kept as typed: the proxy needs the password itself, not a hash.
    pub password: String,
    pub peers: bool,
    pub only: bool,
}

impl Default for Proxy {
    fn default() -> Self {
        Proxy { kind: "none".into(), host: String::new(), port: 1080, username: String::new(), password: String::new(), peers: true, only: false }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Speed {
    pub download_limit: u32,
    pub upload_limit: u32,
    pub use_alt_limits: bool,
    pub alt_download_limit: u32,
    pub alt_upload_limit: u32,
    pub schedule_enabled: bool,
    /// `HH:MM`, local time.
    pub schedule_from: String,
    pub schedule_to: String,
    pub schedule_days: String,
}

impl Speed {
    /// Whether the schedule wants the alternative limits at this moment.
    /// `weekday` counts from Monday = 0, `minute` from midnight. A period
    /// that crosses midnight belongs to the day it starts on; equal start
    /// and end mean the whole day.
    pub fn scheduled(&self, weekday: u8, minute: u16) -> bool {
        let (Some(from), Some(to)) = (parse_time(&self.schedule_from), parse_time(&self.schedule_to)) else { return false };
        let day_ok = |day: u8| match self.schedule_days.as_str() {
            "weekdays" => day < 5,
            "weekends" => day >= 5,
            _ => true,
        };
        if from <= to {
            day_ok(weekday) && (from == to || (from..to).contains(&minute))
        } else {
            (minute >= from && day_ok(weekday)) || (minute < to && day_ok((weekday + 6) % 7))
        }
    }
}

/// Minutes since midnight for `H:MM` or `HH:MM`.
pub fn parse_time(text: &str) -> Option<u16> {
    let (h, m) = text.trim().split_once(':')?;
    let digits = |s: &str, max: usize| (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(h, 2) || !digits(m, 2) || m.len() != 2 {
        return None;
    }
    let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct BitTorrent {
    pub dht: bool,
    pub pex: bool,
    pub encryption: String,
    pub transport: String,
    pub ratio_limit_enabled: bool,
    pub ratio_limit: f64,
    pub seed_time_limit_enabled: bool,
    pub seed_time_limit: u32,
    pub limit_action: String,
    pub queueing: bool,
    pub max_active_downloads: u32,
    pub max_active_uploads: u32,
    pub max_active_torrents: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Interface {
    pub theme: String,
    pub confirm_delete: bool,
    pub minimize_to_tray: bool,
    pub close_to_tray: bool,
    pub start_minimized: bool,
    pub start_on_login: bool,
    /// Open `.torrent` files and magnet links with Ferrite.
    pub default_app: bool,
    /// `auto`, `notify` or `off`.
    pub updates: String,
    /// The details pane under the torrent list is unfolded.
    pub details_pane: bool,
    /// Its height in pixels.
    pub details_height: u32,
    /// The columns of the torrent list, by key, separated by commas.
    pub columns: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Agents {
    pub enabled: bool,
    pub port: u16,
    pub allow_delete_files: bool,
}

/// The browser interface, for headless and remote use.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Web {
    pub enabled: bool,
    pub bind: String,
    pub port: u16,
    /// Stored as a salted hash; see [`hash_password`].
    pub password: String,
}

impl Default for Web {
    fn default() -> Self {
        Web { enabled: false, bind: "127.0.0.1".into(), port: 13005, password: String::new() }
    }
}

impl Default for Downloads {
    fn default() -> Self {
        let paths = Paths::detect();
        Downloads {
            incomplete_path: paths.default_download_dir.join("incomplete"),
            incomplete_path_enabled: false,
            watch_folder: paths.default_download_dir.join("watch"),
            save_path: paths.default_download_dir,
            start_paused: false,
            add_dialog: true,
            watch_folder_enabled: false,
            run_on_finished_enabled: false,
            run_on_finished: String::new(),
        }
    }
}
impl Default for Connection {
    fn default() -> Self {
        Connection {
            listen_port: 13003,
            max_connections: 500,
            max_connections_per_torrent: 60,
            upnp: true,
            ip_filter_enabled: false,
            ip_filter_path: Paths::detect().state_dir.join("ipfilter.dat"),
            banned_ips: String::new(),
        }
    }
}
impl Default for Speed {
    fn default() -> Self {
        Speed {
            download_limit: 0,
            upload_limit: 0,
            use_alt_limits: false,
            alt_download_limit: 1024,
            alt_upload_limit: 256,
            schedule_enabled: false,
            schedule_from: "08:00".into(),
            schedule_to: "20:00".into(),
            schedule_days: "daily".into(),
        }
    }
}
impl Default for BitTorrent {
    fn default() -> Self {
        BitTorrent {
            dht: true,
            pex: true,
            encryption: "allow".into(),
            transport: "both".into(),
            ratio_limit_enabled: false,
            ratio_limit: 2.0,
            seed_time_limit_enabled: false,
            seed_time_limit: 1440,
            limit_action: "pause".into(),
            queueing: true,
            max_active_downloads: 3,
            max_active_uploads: 0,
            max_active_torrents: 0,
        }
    }
}
impl Default for Interface {
    fn default() -> Self {
        Interface {
            theme: "system".into(),
            confirm_delete: true,
            minimize_to_tray: false,
            close_to_tray: false,
            start_minimized: false,
            start_on_login: false,
            default_app: false,
            updates: "auto".into(),
            details_pane: true,
            details_height: 240,
            columns: "num,name,size,progress,status,category,tags,peers,down,up,eta,ratio".into(),
        }
    }
}
impl Default for Agents {
    fn default() -> Self {
        Agents { enabled: true, port: 13004, allow_delete_files: false }
    }
}

const PASSWORD_KEY: &str = "web.password";
const PROXY_PASSWORD_KEY: &str = "proxy.password";
/// What [`Config::get`] returns in place of a stored password.
pub const PASSWORD_MASK: &str = "••••••••";
const HASH_PREFIX: &str = "pbkdf2-sha256:";
const HASH_ROUNDS: u32 = if cfg!(test) { 1_000 } else { 210_000 };

/// `pbkdf2-sha256:<rounds>:<salt hex>:<hash hex>`.
pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).expect("the OS random source works");
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), &salt, HASH_ROUNDS, &mut out);
    format!("{HASH_PREFIX}{HASH_ROUNDS}:{}:{}", ferrite_engine::hex(&salt), ferrite_engine::hex(&out))
}

/// Check a password against a value produced by [`hash_password`].
pub fn verify_password(stored: &str, password: &str) -> bool {
    let unhex = |s: &str| -> Option<Vec<u8>> {
        (s.len() % 2 == 0).then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect())?
    };
    let Some(rest) = stored.strip_prefix(HASH_PREFIX) else { return false };
    let mut parts = rest.split(':');
    let (Some(rounds), Some(salt), Some(hash), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return false };
    let (Ok(rounds), Some(salt), Some(hash)) = (rounds.parse::<u32>(), unhex(salt), unhex(hash)) else { return false };
    if rounds == 0 || rounds > 10_000_000 || hash.is_empty() {
        return false;
    }
    let mut out = vec![0u8; hash.len()];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), &salt, rounds, &mut out);
    // Constant time: fold every byte before deciding.
    out.iter().zip(&hash).fold(0, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Bool,
    /// `zero` is what 0 means, if it is special ("Unlimited").
    Int { min: i64, max: i64, unit: &'static str, zero: Option<&'static str> },
    Float { min: f64, max: f64 },
    Path,
    /// Free text; may be empty.
    Text,
    /// A time of day, `HH:MM`.
    Time,
    Choice(&'static [&'static str]),
}

/// One setting: where it lives in the file and how to present it.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// `section.name`, exactly as in the TOML file.
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    /// Only takes effect the next time the app starts.
    pub restart: bool,
    /// Too sensitive for remote-control clients (agents) to change: only the
    /// Settings page or the file itself may.
    pub user_only: bool,
}

impl Field {
    pub fn section(&self) -> &'static str {
        self.key.split_once('.').map_or("", |(s, _)| s)
    }
    pub fn name(&self) -> &'static str {
        self.key.split_once('.').map_or(self.key, |(_, n)| n)
    }
}

/// Sections in display order: (id in the file, title).
pub const SECTIONS: [(&str, &str); 10] = [
    ("downloads", "Downloads"),
    ("connection", "Connection"),
    ("proxy", "Proxy"),
    ("speed", "Speed"),
    ("bittorrent", "BitTorrent"),
    ("interface", "Interface"),
    ("agents", "Agents & automation"),
    ("cross_seed", "Cross-seeding"),
    ("rss", "RSS"),
    ("web", "Web interface"),
];

const RATE: Kind = Kind::Int { min: 0, max: 4_000_000, unit: "KiB/s", zero: Some("Unlimited") };

pub const FIELDS: &[Field] = &[
    Field { key: "downloads.save_path", label: "Default save path", help: "Where new torrents are saved unless another folder is chosen.", kind: Kind::Path, restart: false, user_only: false },
    Field { key: "downloads.start_paused", label: "Add torrents paused", help: "New torrents wait until you resume them.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "downloads.add_dialog", label: "Ask when adding a torrent", help: "Choose the save path and files before a torrent is added.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "downloads.incomplete_path_enabled", label: "Keep incomplete torrents in another folder", help: "Download there, and move the files to their save path when the torrent is complete.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "downloads.incomplete_path", label: "Folder for incomplete torrents", help: "Used for torrents added while the option above is on.", kind: Kind::Path, restart: false, user_only: false },
    Field { key: "downloads.watch_folder_enabled", label: "Watch a folder", help: "Add .torrent files that appear in the folder below automatically.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "downloads.watch_folder", label: "Watched folder", help: "Added files are renamed to .torrent.added.", kind: Kind::Path, restart: false, user_only: false },
    Field { key: "downloads.run_on_finished_enabled", label: "Run a program when a download finishes", help: "For example to unpack archives.", kind: Kind::Bool, restart: false, user_only: true },
    Field { key: "downloads.run_on_finished", label: "Program to run", help: "Placeholders: %N name, %F content path, %D save path.", kind: Kind::Text, restart: false, user_only: true },
    Field { key: "connection.listen_port", label: "Listening port", help: "TCP port for incoming peers, and UDP port for the DHT.", kind: Kind::Int { min: 1, max: 65535, unit: "", zero: None }, restart: true, user_only: false },
    Field { key: "connection.max_connections", label: "Global connection limit", help: "Peer connections across all torrents.", kind: Kind::Int { min: 0, max: 100_000, unit: "", zero: Some("Unlimited") }, restart: false, user_only: false },
    Field { key: "connection.max_connections_per_torrent", label: "Connections per torrent", help: "Peer connections a single torrent may hold.", kind: Kind::Int { min: 1, max: 5000, unit: "", zero: None }, restart: false, user_only: false },
    Field { key: "connection.upnp", label: "Port forwarding (UPnP / NAT-PMP)", help: "Ask the router to forward the listening port, so peers can reach you.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "connection.ip_filter_enabled", label: "Use an IP filter file", help: "Refuse peers whose address is on a blocklist.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "connection.ip_filter_path", label: "IP filter file", help: "A blocklist in eMule (.dat), PeerGuardian (.p2p) or plain format (addresses, CIDR blocks, from-to ranges). Read again when the file changes.", kind: Kind::Path, restart: false, user_only: false },
    Field { key: "connection.banned_ips", label: "Banned addresses", help: "Always refused, with or without a filter file. Addresses, CIDR blocks or from-to ranges, separated by commas.", kind: Kind::Text, restart: false, user_only: false },
    Field { key: "proxy.kind", label: "Proxy", help: "Reach trackers, and peers if chosen below, through a proxy server.", kind: Kind::Choice(&["none", "socks5", "http"]), restart: false, user_only: true },
    Field { key: "proxy.host", label: "Host", help: "Name or address of the proxy server.", kind: Kind::Text, restart: false, user_only: true },
    Field { key: "proxy.port", label: "Port", help: "Usually 1080 for SOCKS5, 8080 or 3128 for HTTP.", kind: Kind::Int { min: 1, max: 65535, unit: "", zero: None }, restart: false, user_only: true },
    Field { key: "proxy.username", label: "User name", help: "Leave empty if the proxy needs no sign-in.", kind: Kind::Text, restart: false, user_only: true },
    Field { key: "proxy.password", label: "Password", help: "Stored in config.toml as typed, because the proxy needs it.", kind: Kind::Text, restart: false, user_only: true },
    Field { key: "proxy.peers", label: "Use the proxy for peers", help: "Connect to peers through the proxy as well. An HTTP proxy must allow CONNECT to any port for this.", kind: Kind::Bool, restart: false, user_only: true },
    Field { key: "proxy.only", label: "Only through the proxy", help: "Let nothing bypass the proxy: turns off what cannot use it (the DHT, UDP trackers, incoming connections, port forwarding).", kind: Kind::Bool, restart: false, user_only: true },
    Field { key: "speed.download_limit", label: "Download limit", help: "Global download rate.", kind: RATE, restart: false, user_only: false },
    Field { key: "speed.upload_limit", label: "Upload limit", help: "Global upload rate.", kind: RATE, restart: false, user_only: false },
    Field { key: "speed.use_alt_limits", label: "Use alternative limits", help: "Switch to the second pair of limits below, e.g. while working.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "speed.alt_download_limit", label: "Alternative download limit", help: "Download rate while alternative limits are on.", kind: RATE, restart: false, user_only: false },
    Field { key: "speed.alt_upload_limit", label: "Alternative upload limit", help: "Upload rate while alternative limits are on.", kind: RATE, restart: false, user_only: false },
    Field { key: "speed.schedule_enabled", label: "Schedule the alternative limits", help: "Switch the alternative limits on and off at the times below. You can still flip them by hand in between.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "speed.schedule_from", label: "From", help: "When the alternative limits come on. Local time, HH:MM.", kind: Kind::Time, restart: false, user_only: false },
    Field { key: "speed.schedule_to", label: "To", help: "When they go off again. Earlier than the start means the next morning.", kind: Kind::Time, restart: false, user_only: false },
    Field { key: "speed.schedule_days", label: "Days", help: "The days the schedule runs.", kind: Kind::Choice(&["daily", "weekdays", "weekends"]), restart: false, user_only: false },
    Field { key: "bittorrent.dht", label: "DHT", help: "Find peers without a tracker through the distributed hash table.", kind: Kind::Bool, restart: true, user_only: false },
    Field { key: "bittorrent.pex", label: "Peer exchange (PeX)", help: "Learn about more peers from the ones already connected.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "bittorrent.encryption", label: "Protocol encryption", help: "Hide BitTorrent traffic from networks that throttle it. Allow: use it where the peer can. Require: only encrypted peers. Disable: never.", kind: Kind::Choice(&["allow", "require", "disable"]), restart: false, user_only: false },
    Field { key: "bittorrent.transport", label: "Peer connection protocol", help: "µTP runs over UDP, reaches peers that TCP cannot, and slows down before it fills your connection. Both: TCP first, µTP for peers it does not reach.", kind: Kind::Choice(&["both", "tcp", "utp"]), restart: false, user_only: false },
    Field { key: "bittorrent.ratio_limit_enabled", label: "Stop seeding at ratio", help: "Pause a finished torrent once it has uploaded enough.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "bittorrent.ratio_limit", label: "Share ratio limit", help: "Uploaded divided by the torrent's size.", kind: Kind::Float { min: 0.0, max: 9999.0 }, restart: false, user_only: false },
    Field { key: "bittorrent.seed_time_limit_enabled", label: "Stop seeding after a time", help: "Pause a finished torrent once it has seeded this long.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "bittorrent.seed_time_limit", label: "Seeding time limit", help: "Total time spent seeding.", kind: Kind::Int { min: 1, max: 525_600, unit: "min", zero: None }, restart: false, user_only: false },
    Field { key: "bittorrent.limit_action", label: "When a seeding limit is reached", help: "Pause the torrent, remove it from the list, or delete it together with its files.", kind: Kind::Choice(&["pause", "remove", "delete"]), restart: false, user_only: false },
    Field { key: "bittorrent.queueing", label: "Torrent queueing", help: "Run only a few torrents at a time; the rest wait in line.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "bittorrent.max_active_downloads", label: "Maximum active downloads", help: "Torrents downloading at the same time.", kind: Kind::Int { min: 0, max: 10_000, unit: "", zero: Some("Unlimited") }, restart: false, user_only: false },
    Field { key: "bittorrent.max_active_uploads", label: "Maximum active uploads", help: "Finished torrents seeding at the same time.", kind: Kind::Int { min: 0, max: 10_000, unit: "", zero: Some("Unlimited") }, restart: false, user_only: false },
    Field { key: "bittorrent.max_active_torrents", label: "Maximum active torrents", help: "Downloads and uploads together.", kind: Kind::Int { min: 0, max: 10_000, unit: "", zero: Some("Unlimited") }, restart: false, user_only: false },
    Field { key: "interface.theme", label: "Theme", help: "Follow the system, or always use one appearance.", kind: Kind::Choice(&["system", "dark", "light"]), restart: false, user_only: false },
    Field { key: "interface.confirm_delete", label: "Confirm before removing", help: "Ask before a torrent is removed from the list.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.minimize_to_tray", label: "Minimize to tray", help: "Minimizing hides the window and keeps Ferrite in the notification area.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.close_to_tray", label: "Close to tray", help: "Closing the window keeps Ferrite running in the notification area.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.start_minimized", label: "Start minimized", help: "Open without showing the main window.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.start_on_login", label: "Start on login", help: "Launch Ferrite when you sign in to your computer.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.default_app", label: "Open torrent files and magnet links", help: "Make Ferrite the app that opens .torrent files and magnet links on this computer.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.updates", label: "Updates", help: "Auto: new versions install themselves and take effect at the next start. Notify: only tell me. Off: never look.", kind: Kind::Choice(&["auto", "notify", "off"]), restart: false, user_only: false },
    Field { key: "interface.details_pane", label: "Details under the list", help: "Show what the selected torrent is doing, its trackers, peers and files, in a pane under the list.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "interface.details_height", label: "Height of the details", help: "How tall the pane under the list is. Dragging its top edge changes this.", kind: Kind::Int { min: 120, max: 2000, unit: "px", zero: None }, restart: false, user_only: false },
    Field { key: "interface.columns", label: "Columns of the list", help: "What the torrent list shows, separated by commas: num, name, size, progress, status, category, tags, peers, down, up, eta, ratio, added, completed, tracker, uploaded, remaining, seeding, down_limit, up_limit, activity, save_path, hash. A right-click on the list's header chooses them too.", kind: Kind::Text, restart: false, user_only: false },
    Field { key: "agents.enabled", label: "Remote control", help: "Let the Ferrite CLI and AI agents (MCP) control this app. Local connections only, protected by a token.", kind: Kind::Bool, restart: true, user_only: false },
    Field { key: "agents.port", label: "Remote control port", help: "Loopback TCP port the control interface listens on.", kind: Kind::Int { min: 1, max: 65535, unit: "", zero: None }, restart: true, user_only: false },
    Field { key: "agents.allow_delete_files", label: "Agents may delete files", help: "Allow remote-control clients to delete downloaded data when removing a torrent.", kind: Kind::Bool, restart: false, user_only: true },
    Field { key: "cross_seed.link_dir", label: "Folder for links", help: "When a cross-seeded torrent names its files differently, hard links to the existing files are made here. Must be on the same volume as the data.", kind: Kind::Path, restart: false, user_only: false },
    Field { key: "cross_seed.indexers", label: "Indexers", help: "Torznab URLs to search for the same release on other trackers, separated by commas. In Prowlarr: the indexer's Torznab feed with its API key, e.g. http://prowlarr:9696/1/api?apikey=...", kind: Kind::Text, restart: false, user_only: true },
    Field { key: "cross_seed.on_complete", label: "Search when a download completes", help: "Look for the same release on the indexers and seed it there too. Every match is verified against your data before it starts.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "cross_seed.api_key", label: "Announce API key", help: "Lets autobrr and other tools that speak cross-seed's announce API offer new releases: POST /api/announce on the web interface, with this key as X-Api-Key. Empty turns it off.", kind: Kind::Text, restart: false, user_only: true },
    Field { key: "rss.enabled", label: "Read RSS feeds", help: "Fetch the feeds you have added, on the interval below.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "rss.refresh_minutes", label: "Refresh interval", help: "How often the feeds are read.", kind: Kind::Int { min: 5, max: 1440, unit: "min", zero: None }, restart: false, user_only: false },
    Field { key: "rss.auto_download", label: "Download what the rules match", help: "Add new feed items that match a download rule. Off: feeds are only listed.", kind: Kind::Bool, restart: false, user_only: false },
    Field { key: "web.enabled", label: "Web interface", help: "Control Ferrite from a browser; needs a password. The headless daemon always serves it.", kind: Kind::Bool, restart: true, user_only: true },
    Field { key: "web.bind", label: "Listen address", help: "127.0.0.1 for this computer only, 0.0.0.0 for the whole network.", kind: Kind::Text, restart: true, user_only: true },
    Field { key: "web.port", label: "Web port", help: "Port of the web interface.", kind: Kind::Int { min: 1, max: 65535, unit: "", zero: None }, restart: true, user_only: true },
    Field { key: "web.password", label: "Password", help: "Required to sign in. Stored as a salted hash; type a new one to change it.", kind: Kind::Text, restart: false, user_only: true },
];

pub fn field(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.key == key)
}

impl Config {
    /// Read the file; a missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut cfg = Config::parse(&text)?;
                // A password typed into the file by hand: hash it and
                // rewrite the file so the plain text does not linger.
                if !cfg.web.password.is_empty() && !cfg.web.password.starts_with(HASH_PREFIX) {
                    cfg.web.password = hash_password(&cfg.web.password);
                    cfg.save(path).map_err(|e| format!("{}: {e}", path.display()))?;
                }
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let mut cfg: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        cfg.normalize();
        Ok(cfg)
    }

    /// Write the file atomically, with a comment above every key.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, self.to_toml())?;
        std::fs::rename(&tmp, path)
    }

    pub fn to_toml(&self) -> String {
        let mut out = String::from(
            "# Ferrite configuration.\n\
             # The Settings page writes this file; it is also safe to edit by hand.\n\
             # Changes are picked up while Ferrite runs, except where marked \"restart\".\n",
        );
        for (section, title) in SECTIONS {
            out.push_str(&format!("\n# {title}\n[{section}]\n"));
            for f in FIELDS.iter().filter(|f| f.section() == section) {
                out.push_str(&format!("# {}", f.help));
                match f.kind {
                    Kind::Int { unit, zero, .. } => {
                        if !unit.is_empty() {
                            out.push_str(&format!(" Unit: {unit}."));
                        }
                        if let Some(zero) = zero {
                            out.push_str(&format!(" 0 = {}.", zero.to_lowercase()));
                        }
                    }
                    Kind::Choice(options) => out.push_str(&format!(" One of: {}.", options.join(", "))),
                    _ => {}
                }
                if f.restart {
                    out.push_str(" (restart)");
                }
                let value = self.value(f.key).map(|v| v.to_string()).unwrap_or_default();
                out.push_str(&format!("\n{} = {value}\n", f.name()));
            }
        }
        out
    }

    fn value(&self, key: &str) -> Option<toml::Value> {
        let (section, name) = key.split_once('.')?;
        toml::Value::try_from(self).ok()?.get(section)?.get(name).cloned()
    }

    /// The value of a setting as plain text (no quotes), e.g. `"true"`, `"13003"`.
    pub fn get(&self, key: &str) -> Option<String> {
        field(key)?;
        if key == PASSWORD_KEY || key == PROXY_PASSWORD_KEY {
            let stored = if key == PASSWORD_KEY { &self.web.password } else { &self.proxy.password };
            return Some(if stored.is_empty() { String::new() } else { PASSWORD_MASK.to_string() });
        }
        Some(match self.value(key)? {
            toml::Value::String(s) => s,
            v => v.to_string(),
        })
    }

    /// Set a setting from plain text. Numbers are clamped to the field's
    /// range; anything unparsable is rejected and leaves the config untouched.
    pub fn set(&mut self, key: &str, text: &str) -> Result<(), String> {
        let f = field(key).ok_or_else(|| format!("unknown setting '{key}'"))?;
        let text = text.trim();
        if key == PASSWORD_KEY {
            // The mask is what `get` hands out: committing it changes nothing.
            if text != PASSWORD_MASK {
                self.web.password = if text.is_empty() { String::new() } else { hash_password(text) };
            }
            return Ok(());
        }
        if key == PROXY_PASSWORD_KEY {
            if text != PASSWORD_MASK {
                self.proxy.password = text.to_string();
            }
            return Ok(());
        }
        let value = match f.kind {
            Kind::Bool => match text.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => toml::Value::Boolean(true),
                "false" | "0" | "no" | "off" => toml::Value::Boolean(false),
                _ => return Err(format!("{key}: expected true or false")),
            },
            Kind::Int { min, max, .. } => {
                let n: i64 = text.parse().map_err(|_| format!("{key}: expected a whole number"))?;
                toml::Value::Integer(n.clamp(min, max))
            }
            Kind::Float { min, max } => {
                let n: f64 = text.replace(',', ".").parse().map_err(|_| format!("{key}: expected a number"))?;
                if !n.is_finite() {
                    return Err(format!("{key}: expected a number"));
                }
                toml::Value::Float(n.clamp(min, max))
            }
            Kind::Path => {
                if text.is_empty() {
                    return Err(format!("{key}: path must not be empty"));
                }
                toml::Value::String(text.to_string())
            }
            Kind::Text => toml::Value::String(text.to_string()),
            Kind::Time => {
                let minutes = parse_time(text).ok_or_else(|| format!("{key}: expected a time such as 08:30"))?;
                toml::Value::String(format!("{:02}:{:02}", minutes / 60, minutes % 60))
            }
            Kind::Choice(options) => {
                let lower = text.to_ascii_lowercase();
                if !options.contains(&lower.as_str()) {
                    return Err(format!("{key}: expected one of {}", options.join(", ")));
                }
                toml::Value::String(lower)
            }
        };
        let mut root = toml::Value::try_from(&*self).map_err(|e| e.to_string())?;
        let (section, name) = key.split_once('.').expect("field keys are section.name");
        root.get_mut(section)
            .and_then(toml::Value::as_table_mut)
            .ok_or_else(|| format!("unknown setting '{key}'"))?
            .insert(name.to_string(), value);
        *self = root.try_into().map_err(|e: toml::de::Error| e.to_string())?;
        Ok(())
    }

    /// Clamp hand-edited values into their valid ranges.
    fn normalize(&mut self) {
        for f in FIELDS {
            let Some(current) = self.get(f.key) else { continue };
            let valid = match f.kind {
                Kind::Int { min, max, .. } => current.parse::<i64>().is_ok_and(|n| (min..=max).contains(&n)),
                Kind::Float { min, max } => current.parse::<f64>().is_ok_and(|n| (min..=max).contains(&n)),
                Kind::Choice(options) => options.contains(&current.as_str()),
                Kind::Path => !current.is_empty(),
                Kind::Time => parse_time(&current).is_some(),
                Kind::Bool | Kind::Text => true,
            };
            if valid {
                continue;
            }
            // Out of range: clamp numbers, fall back to the default otherwise.
            let fixed = match f.kind {
                Kind::Int { .. } | Kind::Float { .. } => self.set(f.key, &current).is_ok(),
                _ => false,
            };
            if !fixed {
                let default = Config::default().get(f.key).unwrap_or_default();
                let _ = self.set(f.key, &default);
            }
        }
    }

    /// The engine settings this configuration asks for right now.
    pub fn settings(&self) -> Settings {
        let (down, up) = if self.speed.use_alt_limits {
            (self.speed.alt_download_limit, self.speed.alt_upload_limit)
        } else {
            (self.speed.download_limit, self.speed.upload_limit)
        };
        Settings {
            download_dir: self.downloads.save_path.clone(),
            start_paused: self.downloads.start_paused,
            download_limit: down as u64 * 1024,
            upload_limit: up as u64 * 1024,
            max_connections: self.connection.max_connections as usize,
            max_connections_per_torrent: self.connection.max_connections_per_torrent as usize,
            pex: self.bittorrent.pex,
            ratio_limit: self.bittorrent.ratio_limit_enabled.then_some(self.bittorrent.ratio_limit),
            seed_time_limit: self
                .bittorrent
                .seed_time_limit_enabled
                .then(|| std::time::Duration::from_secs(self.bittorrent.seed_time_limit as u64 * 60)),
            on_finished: (self.downloads.run_on_finished_enabled && !self.downloads.run_on_finished.trim().is_empty())
                .then(|| self.downloads.run_on_finished.clone()),
            queueing: self.bittorrent.queueing,
            max_active_downloads: self.bittorrent.max_active_downloads as usize,
            max_active_uploads: self.bittorrent.max_active_uploads as usize,
            max_active_torrents: self.bittorrent.max_active_torrents as usize,
            upnp: self.connection.upnp,
            encryption: match self.bittorrent.encryption.as_str() {
                "require" => Encryption::Require,
                "disable" => Encryption::Disable,
                _ => Encryption::Allow,
            },
            transport: match self.bittorrent.transport.as_str() {
                "tcp" => Transport::Tcp,
                "utp" => Transport::Utp,
                _ => Transport::Both,
            },
            proxy: self.proxy.engine(),
            proxy_peers: self.proxy.peers,
            proxy_only: self.proxy.only,
        }
    }

    pub fn session_config(&self, state_dir: &Path) -> SessionConfig {
        let mut cfg = SessionConfig::new(&self.downloads.save_path);
        cfg.settings = self.settings();
        cfg.listen_port = self.connection.listen_port;
        cfg.dht = self.bittorrent.dht;
        cfg.state_dir = Some(state_dir.to_path_buf());
        cfg
    }
}

impl Proxy {
    /// The proxy the engine should use; none while the kind is "none" or
    /// no host is given.
    fn engine(&self) -> Option<ferrite_engine::Proxy> {
        let kind = match self.kind.as_str() {
            "socks5" => ProxyKind::Socks5,
            "http" => ProxyKind::Http,
            _ => return None,
        };
        let host = self.host.trim();
        if host.is_empty() {
            return None;
        }
        let auth = (!self.username.is_empty()).then(|| (self.username.clone(), self.password.clone()));
        Some(ferrite_engine::Proxy { kind, host: host.to_string(), port: self.port, auth })
    }
}

/// Per-user locations.
#[derive(Clone, Debug)]
pub struct Paths {
    /// Resume data, `.torrent` copies, the DHT table and the control token.
    pub state_dir: PathBuf,
    pub config_file: PathBuf,
    /// Used for `downloads.save_path` until the user picks something else.
    pub default_download_dir: PathBuf,
}

impl Paths {
    /// Honors `FERRITE_STATE_DIR`, `FERRITE_DOWNLOAD_DIR` and
    /// `FERRITE_CONFIG`, e.g. for a portable install or a test profile.
    pub fn detect() -> Paths {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("USERPROFILE").or_else(|| var("HOME")).unwrap_or_else(|| PathBuf::from("."));
        let state_dir = var("FERRITE_STATE_DIR").unwrap_or_else(|| {
            if cfg!(windows) {
                var("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming")).join("ferrite")
            } else if cfg!(target_os = "macos") {
                home.join("Library").join("Application Support").join("ferrite")
            } else {
                var("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local").join("state")).join("ferrite")
            }
        });
        Paths {
            config_file: var("FERRITE_CONFIG").unwrap_or_else(|| state_dir.join(FILE_NAME)),
            default_download_dir: var("FERRITE_DOWNLOAD_DIR").unwrap_or_else(|| home.join("Downloads")),
            state_dir,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_round_trips() {
        let cfg = Config::default();
        for f in FIELDS {
            let v = cfg.get(f.key).unwrap_or_else(|| panic!("{} has no value", f.key));
            let mut copy = cfg.clone();
            copy.set(f.key, &v).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(copy, cfg, "{}", f.key);
            assert!(SECTIONS.iter().any(|(s, _)| *s == f.section()), "{}", f.key);
        }
        // The commented file parses back to the same configuration.
        assert_eq!(Config::parse(&cfg.to_toml()).unwrap(), cfg);
    }

    #[test]
    fn set_validates_and_clamps() {
        let mut cfg = Config::default();
        cfg.set("speed.download_limit", "2048").unwrap();
        cfg.set("bittorrent.ratio_limit", "1,5").unwrap();
        cfg.set("interface.theme", "Dark").unwrap();
        cfg.set("connection.listen_port", "99999").unwrap();
        assert_eq!(cfg.speed.download_limit, 2048);
        assert_eq!(cfg.bittorrent.ratio_limit, 1.5);
        assert_eq!(cfg.interface.theme, "dark");
        assert_eq!(cfg.connection.listen_port, 65535);
        let before = cfg.clone();
        assert!(cfg.set("interface.theme", "pink").is_err());
        assert!(cfg.set("speed.download_limit", "fast").is_err());
        assert!(cfg.set("nope.nothing", "1").is_err());
        assert_eq!(cfg, before);
    }

    #[test]
    fn passwords_are_hashed_and_masked() {
        let mut cfg = Config::default();
        assert_eq!(cfg.get("web.password").unwrap(), "");
        cfg.set("web.password", "hunter2").unwrap();
        assert!(cfg.web.password.starts_with("pbkdf2-sha256:") && !cfg.web.password.contains("hunter2"));
        assert!(verify_password(&cfg.web.password, "hunter2"));
        assert!(!verify_password(&cfg.web.password, "hunter3"));
        assert!(!verify_password("hunter2", "hunter2"), "an unhashed value never matches");
        // The mask is all a reader gets, and writing it back changes nothing.
        assert_eq!(cfg.get("web.password").unwrap(), PASSWORD_MASK);
        let before = cfg.clone();
        cfg.set("web.password", PASSWORD_MASK).unwrap();
        assert_eq!(cfg, before);

        // Plain text typed into the file is hashed on load, and the file rewritten.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[web]\npassword = \"typed in\"\n").unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(verify_password(&loaded.web.password, "typed in"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("typed in"));
    }

    #[test]
    fn partial_and_out_of_range_files() {
        let cfg = Config::parse("[speed]\nupload_limit = 100\nuse_alt_limits = true\n\n[interface]\ntheme = \"neon\"\n").unwrap();
        assert_eq!(cfg.speed.upload_limit, 100);
        assert_eq!(cfg.interface.theme, "system");
        assert_eq!(cfg.connection.listen_port, 13003);
        // Alternative limits win while enabled.
        assert_eq!(cfg.settings().upload_limit, 256 * 1024);
        assert_eq!(cfg.settings().ratio_limit, None);
        assert!(Config::parse("[speed\n").is_err());
    }

    #[test]
    fn transport_setting() {
        let mut cfg = Config::default();
        assert_eq!(cfg.settings().transport, Transport::Both);
        cfg.set("bittorrent.transport", "utp").unwrap();
        assert_eq!(cfg.settings().transport, Transport::Utp);
        cfg.set("bittorrent.transport", "tcp").unwrap();
        assert_eq!(cfg.settings().transport, Transport::Tcp);
        assert!(cfg.set("bittorrent.transport", "carrier pigeon").is_err());
    }

    #[test]
    fn proxy_settings() {
        let mut cfg = Config::default();
        assert_eq!(cfg.settings().proxy, None);
        cfg.set("proxy.kind", "socks5").unwrap();
        assert_eq!(cfg.settings().proxy, None, "no host yet");
        cfg.set("proxy.host", " proxy.example ").unwrap();
        cfg.set("proxy.only", "true").unwrap();
        let s = cfg.settings();
        let p = s.proxy.unwrap();
        assert_eq!((p.kind, p.host.as_str(), p.port, &p.auth), (ProxyKind::Socks5, "proxy.example", 1080, &None));
        assert!(s.proxy_peers && s.proxy_only);

        // The password is kept as typed, and never handed out again.
        cfg.set("proxy.username", "me").unwrap();
        cfg.set("proxy.password", "s3cret").unwrap();
        assert_eq!(cfg.get("proxy.password").unwrap(), PASSWORD_MASK);
        cfg.set("proxy.password", PASSWORD_MASK).unwrap();
        assert_eq!(cfg.settings().proxy.unwrap().auth, Some(("me".into(), "s3cret".into())));
        assert_eq!(Config::parse(&cfg.to_toml()).unwrap(), cfg);
        cfg.set("proxy.kind", "none").unwrap();
        assert_eq!(cfg.settings().proxy, None);
    }

    #[test]
    fn speed_schedule() {
        let mut cfg = Config::default();
        cfg.set("speed.schedule_from", "8:05").unwrap();
        assert_eq!(cfg.speed.schedule_from, "08:05");
        for bad in ["24:00", "12:60", "noon", "12", "1:2", "-1:00"] {
            assert!(cfg.set("speed.schedule_to", bad).is_err(), "{bad}");
        }
        assert_eq!(Config::parse("[speed]\nschedule_to = \"25:99\"\n").unwrap().speed.schedule_to, "20:00");

        // 08:05 to 20:00, every day.
        let s = &cfg.speed;
        assert!(!s.scheduled(0, 8 * 60 + 4) && s.scheduled(0, 8 * 60 + 5) && s.scheduled(6, 19 * 60 + 59) && !s.scheduled(6, 20 * 60));
        cfg.set("speed.schedule_days", "weekdays").unwrap();
        assert!(cfg.speed.scheduled(4, 12 * 60) && !cfg.speed.scheduled(5, 12 * 60));

        // Across midnight: Friday night runs into Saturday morning, and
        // Sunday night does not start one.
        cfg.set("speed.schedule_from", "22:00").unwrap();
        cfg.set("speed.schedule_to", "06:00").unwrap();
        let s = &cfg.speed;
        assert!(s.scheduled(4, 23 * 60) && s.scheduled(5, 5 * 60) && !s.scheduled(5, 6 * 60));
        assert!(!s.scheduled(5, 23 * 60) && !s.scheduled(6, 23 * 60) && !s.scheduled(0, 60) && s.scheduled(1, 60));
        cfg.set("speed.schedule_days", "weekends").unwrap();
        assert!(cfg.speed.scheduled(6, 23 * 60) && cfg.speed.scheduled(0, 60) && !cfg.speed.scheduled(5, 60));

        // The same time twice is the whole day.
        cfg.set("speed.schedule_to", "22:00").unwrap();
        assert!(cfg.speed.scheduled(5, 0) && cfg.speed.scheduled(6, 1439) && !cfg.speed.scheduled(2, 600));
    }

    #[test]
    fn save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join(FILE_NAME);
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        let mut cfg = Config::default();
        cfg.set("downloads.save_path", r"D:\Torrents").unwrap();
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), cfg);
        assert!(std::fs::read_to_string(&path).unwrap().contains("# Global download rate. Unit: KiB/s. 0 = unlimited."));
    }
}
