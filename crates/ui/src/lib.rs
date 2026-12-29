//! Toolkit-independent presentation logic shared by every native frontend:
//! which columns the torrent list has and how each cell is worded. The
//! per-OS apps only host the GPU surface and provide native chrome.

pub mod dialog;
pub mod edit;
pub mod pane;
pub mod panels;
pub mod scene;
pub mod settings;
pub mod sheet;
pub mod view;

use std::time::Duration;

use ferrite_engine::{TorrentState, TorrentStatus};

pub const APP_NAME: &str = "Ferrite";

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    // Three significant digits, as in the web interface.
    match unit {
        0 => format!("{bytes} B"),
        _ if v >= 100.0 => format!("{v:.0} {}", UNITS[unit]),
        _ if v >= 10.0 => format!("{v:.1} {}", UNITS[unit]),
        _ => format!("{v:.2} {}", UNITS[unit]),
    }
}

pub fn format_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 { String::new() } else { format!("{}/s", format_size(bytes_per_sec)) }
}

pub fn format_eta(eta: Option<Duration>) -> String {
    let Some(eta) = eta else { return String::new() };
    let s = eta.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ if s < 100 * 86400 => format!("{}d {}h", s / 86400, s % 86400 / 3600),
        _ => "∞".to_string(),
    }
}

/// A length of time, in its two largest units.
pub fn format_span(secs: u64) -> String {
    match secs {
        0 => String::new(),
        1..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d {}h", secs / 86400, secs % 86400 / 3600),
    }
}

/// A moment, as the date and time it was here; nothing for 0, "not known".
pub fn format_date(unix: u64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(unix as i64, 0).single() {
        Some(at) if unix > 0 => at.format("%Y-%m-%d %H:%M").to_string(),
        _ => String::new(),
    }
}

/// The host of a tracker's URL.
pub fn tracker_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?']).next().unwrap_or(rest);
    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    }
}

pub fn format_state(t: &TorrentStatus) -> String {
    match t.state {
        TorrentState::Metadata => "Fetching metadata".into(),
        TorrentState::Checking => "Checking".into(),
        TorrentState::Downloading if t.down_rate == 0 => "Stalled".into(),
        TorrentState::Downloading => "Downloading".into(),
        TorrentState::Seeding => "Seeding".into(),
        TorrentState::Queued => "Queued".into(),
        TorrentState::Moving => "Moving".into(),
        TorrentState::Paused if t.total_size > 0 && t.completed == t.total_size => "Completed".into(),
        TorrentState::Paused => "Paused".into(),
        TorrentState::Error => match &t.error {
            Some(e) => format!("Error: {e}"),
            None => "Error".into(),
        },
    }
}

/// The text of one torrent's row, one string per table column.
pub fn row_cells(t: &TorrentStatus) -> [String; 9] {
    [
        t.name.clone(),
        if t.total_size == 0 { String::new() } else { format_size(t.total_size) },
        format!("{:.1}%", (t.progress * 1000.0).floor() / 10.0),
        format_state(t),
        t.seeds.to_string(),
        (t.peers - t.seeds).to_string(),
        format_rate(t.down_rate),
        format_rate(t.up_rate),
        format_eta(t.eta),
    ]
}

/// One-line summary for a status bar.
pub fn status_line(torrents: &[TorrentStatus], listen_port: u16) -> String {
    let down: u64 = torrents.iter().map(|t| t.down_rate).sum();
    let up: u64 = torrents.iter().map(|t| t.up_rate).sum();
    format!(
        "{} torrents    ↓ {}/s    ↑ {}/s    Port {}",
        torrents.len(),
        format_size(down),
        format_size(up),
        listen_port
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.50 KiB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.00 GiB");
        assert_eq!(format_size(82 * 1024 * 1024), "82.0 MiB");
        assert_eq!(format_size(758 * 1024 * 1024), "758 MiB");
        assert_eq!(format_rate(0), "");
        assert_eq!(format_eta(Some(Duration::from_secs(59))), "59s");
        assert_eq!(format_eta(Some(Duration::from_secs(3725))), "1h 2m");
        assert_eq!(format_eta(None), "");
        assert_eq!((format_span(0), format_span(59), format_span(3725), format_span(200_000)), ("".into(), "59s".into(), "1h 2m".into(), "2d 7h".into()));
        assert_eq!(format_date(0), "");
        assert_eq!(format_date(1_800_000_000).len(), 16);
        assert_eq!(tracker_host("udp://tracker.example.org:1337/announce"), "tracker.example.org");
        assert_eq!(tracker_host("https://t.example/a/announce?x=1"), "t.example");
        assert_eq!(tracker_host(""), "");
    }
}
