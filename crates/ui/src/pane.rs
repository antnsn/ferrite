//! The details pane under the torrent list: what the selected torrent is
//! doing, its trackers, its peers and its files. It shows while exactly
//! one torrent is selected, folds down to its tab strip, and its height is
//! dragged by its top edge.
//!
//! Like the panels it never touches the engine: it asks for what it shows
//! through [`Request`]s and gets the answers back with their [`Tag`].

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferrite_engine::{TorrentState, TorrentStatus};
use serde_json::{Value, json};

use crate::panels::{Request, Tag};
use crate::scene::{Align, Font, Rect, Rgba, Scene, Text};
use crate::view::{Labels, Theme};
use crate::{format_eta, format_rate, format_size, format_state};

/// The tab strip, which is all that shows of a folded pane.
pub const HEAD_H: f32 = 34.0;
pub const MIN_H: f32 = 120.0;
pub const DEFAULT_H: f32 = 240.0;
const GRIP: f32 = 4.0;
const ROW_H: f32 = 28.0;
const FACT_H: f32 = 26.0;
const PAD: f32 = 16.0;
/// How many facts the General tab lists.
const FACTS: usize = 14;
const TEXT: f32 = 13.0;
const SMALL: f32 = 12.0;
const CHEVRON_DOWN: char = '\u{E70D}';
const CHEVRON_UP: char = '\u{E70E}';
const CHECK: char = '\u{E73E}';

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    General,
    Trackers,
    Peers,
    Files,
}

const TABS: [(Tab, &str, f32); 4] =
    [(Tab::General, "General", 78.0), (Tab::Trackers, "Trackers", 84.0), (Tab::Peers, "Peers", 66.0), (Tab::Files, "Files", 60.0)];

/// What an answer holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
    Torrent,
    Peers,
    Files,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PaneHit {
    /// The top edge, which drags the height.
    Grip,
    Tab(usize),
    Fold,
    /// The tick box of a file, by its index in the torrent.
    File(usize),
    Other,
}

/// What a click did.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Clicked {
    Nothing,
    Redraw,
    /// Folded or unfolded: worth remembering.
    Open(bool),
}

enum Cell {
    Text(String, Rgba),
    Bar(f32, String),
    Check(bool),
}

struct Column {
    title: &'static str,
    /// Fixed when positive; otherwise a share of what is left.
    width: f32,
    align: Align,
}

const fn col(title: &'static str, width: f32, align: Align) -> Column {
    Column { title, width, align }
}

const TRACKER_COLS: [Column; 7] = [
    col("Tracker", -2.0, Align::Left),
    col("Status", -2.0, Align::Left),
    col("Peers", 70.0, Align::Right),
    col("Seeds", 70.0, Align::Right),
    col("Downloading", 100.0, Align::Right),
    col("Last announce", 120.0, Align::Right),
    col("Next announce", 120.0, Align::Right),
];
const PEER_COLS: [Column; 8] = [
    col("Address", -1.4, Align::Left),
    col("Client", -1.0, Align::Left),
    col("Progress", 150.0, Align::Left),
    col("Down", 90.0, Align::Right),
    col("Up", 90.0, Align::Right),
    col("Downloaded", 100.0, Align::Right),
    col("Uploaded", 100.0, Align::Right),
    col("Connection", 150.0, Align::Left),
];
const FILE_COLS: [Column; 4] =
    [col("", 34.0, Align::Left), col("File", -1.0, Align::Left), col("Size", 100.0, Align::Right), col("Progress", 170.0, Align::Left)];

pub struct Pane {
    /// Unfolded.
    pub open: bool,
    /// The height when unfolded, tab strip included, as the user left it.
    pub height: f32,
    tab: Tab,
    /// The torrent the answers below are about.
    hash: String,
    trackers: Option<Vec<Value>>,
    peers: Option<Vec<Value>>,
    files: Option<Vec<Value>>,
    scroll: f32,
    /// While the top edge is dragged: how far above the edge the pointer took hold.
    drag: Option<f32>,
}

impl Default for Pane {
    fn default() -> Pane {
        Pane { open: true, height: DEFAULT_H, tab: Tab::General, hash: String::new(), trackers: None, peers: None, files: None, scroll: 0.0, drag: None }
    }
}

impl Pane {
    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Show this torrent ("" for none). Returns true if it is another one
    /// than before, and what is known about the old one is forgotten.
    pub fn show(&mut self, hash: &str) -> bool {
        if self.hash == hash {
            return false;
        }
        self.hash = hash.to_string();
        self.trackers = None;
        self.peers = None;
        self.files = None;
        self.scroll = 0.0;
        true
    }

    /// What the tab that shows needs from the control API.
    pub fn loads(&self) -> Vec<Request> {
        if self.hash.is_empty() || !self.open {
            return Vec::new();
        }
        let (method, what) = match self.tab {
            Tab::General => return Vec::new(),
            Tab::Trackers => ("torrents.get", Load::Torrent),
            Tab::Peers => ("torrents.peers", Load::Peers),
            Tab::Files => ("torrents.files", Load::Files),
        };
        vec![Request { method, params: json!({ "hash": self.hash }), tag: Tag::Pane { what, hash: self.hash.clone() } }]
    }

    /// An answer to one of [`Pane::loads`]. Returns true if it is shown.
    pub fn response(&mut self, what: Load, hash: &str, result: Result<Value, String>) -> bool {
        if hash != self.hash {
            return false;
        }
        // An error means it is not known yet: the metadata is still being fetched.
        let list = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
        let value = result.ok();
        match what {
            Load::Torrent => self.trackers = Some(list(value.as_ref().map(|v| &v["trackers"]))),
            Load::Peers => self.peers = Some(list(value.as_ref())),
            Load::Files => self.files = Some(list(value.as_ref())),
        }
        true
    }

    // ---- layout ----------------------------------------------------------

    /// How tall the pane is in a list area of this height; 0 when it
    /// does not fit at all.
    pub fn shown_height(&self, available: f32) -> f32 {
        if available < HEAD_H + 3.0 * 38.0 {
            0.0
        } else if self.open {
            self.height.clamp(MIN_H, (available - 3.0 * 38.0).max(MIN_H)).min(available)
        } else {
            HEAD_H
        }
    }

    fn head(&self, r: Rect) -> Rect {
        Rect::new(r.x, r.y, r.w, HEAD_H)
    }

    fn body(&self, r: Rect) -> Rect {
        Rect::new(r.x, r.y + HEAD_H, r.w, (r.h - HEAD_H).max(0.0))
    }

    fn tab_rect(&self, r: Rect, i: usize) -> Rect {
        let x = r.x + 8.0 + TABS[..i].iter().map(|t| t.2).sum::<f32>();
        Rect::new(x, r.y + 1.0, TABS[i].2, HEAD_H - 1.0)
    }

    fn fold_rect(&self, r: Rect) -> Rect {
        Rect::new(r.right() - 38.0, r.y + 4.0, 28.0, HEAD_H - 7.0)
    }

    fn columns(&self) -> &'static [Column] {
        match self.tab {
            Tab::General => &[],
            Tab::Trackers => &TRACKER_COLS,
            Tab::Peers => &PEER_COLS,
            Tab::Files => &FILE_COLS,
        }
    }

    /// Where each column starts and how wide it is.
    fn column_rects(&self, body: Rect) -> Vec<(f32, f32)> {
        let cols = self.columns();
        let inner = (body.w - 2.0 * PAD).max(0.0);
        let fixed: f32 = cols.iter().map(|c| c.width.max(0.0)).sum();
        let shares: f32 = cols.iter().map(|c| (-c.width).max(0.0)).sum();
        let per_share = if shares > 0.0 { ((inner - fixed) / shares).max(60.0) } else { 0.0 };
        let mut x = body.x + PAD;
        cols.iter()
            .map(|c| {
                let w = if c.width > 0.0 { c.width } else { -c.width * per_share };
                let at = x;
                x += w;
                (at, w)
            })
            .collect()
    }

    fn rows(&self) -> usize {
        match self.tab {
            Tab::General => 0,
            Tab::Trackers => self.trackers.as_ref().map_or(0, Vec::len),
            Tab::Peers => self.peers.as_ref().map_or(0, Vec::len),
            Tab::Files => self.files.as_ref().map_or(0, Vec::len),
        }
    }

    fn fact_columns(body: Rect) -> usize {
        (((body.w - 2.0 * PAD) / 360.0) as usize).clamp(1, 3)
    }

    fn content_height(&self, body: Rect) -> f32 {
        match self.tab {
            Tab::General => FACTS.div_ceil(Self::fact_columns(body)) as f32 * FACT_H + 20.0,
            _ => ROW_H + self.rows() as f32 * ROW_H + 6.0,
        }
    }

    fn max_scroll(&self, r: Rect) -> f32 {
        let body = self.body(r);
        (self.content_height(body) - body.h).max(0.0)
    }

    // ---- input -----------------------------------------------------------

    pub fn hit(&self, r: Rect, x: f32, y: f32) -> PaneHit {
        if self.open && y < r.y + GRIP {
            return PaneHit::Grip;
        }
        if self.head(r).contains(x, y) {
            if self.fold_rect(r).contains(x, y) {
                return PaneHit::Fold;
            }
            return (0..TABS.len()).find(|&i| self.tab_rect(r, i).contains(x, y)).map_or(PaneHit::Other, PaneHit::Tab);
        }
        if self.open && self.tab == Tab::Files {
            let body = self.body(r);
            let top = body.y + ROW_H;
            let (cx, cw) = self.column_rects(body)[0];
            if y >= top && x >= cx - 6.0 && x < cx + cw {
                let i = ((y - top + self.scroll) / ROW_H) as usize;
                if let Some(index) = self.files.as_ref().and_then(|f| f.get(i)).and_then(|f| f["index"].as_u64()) {
                    return PaneHit::File(index as usize);
                }
            }
        }
        PaneHit::Other
    }

    /// The button went down on the top edge.
    pub fn grab(&mut self, r: Rect, y: f32) {
        self.drag = Some(y - r.y);
    }

    /// The pointer moved with the top edge held. `bottom` is where the pane
    /// ends and `available` the height it shares with the list.
    pub fn drag_to(&mut self, y: f32, bottom: f32, available: f32) -> bool {
        let Some(offset) = self.drag else { return false };
        let before = self.height;
        self.height = (bottom - (y - offset)).clamp(MIN_H, (available - 3.0 * 38.0).max(MIN_H)).round();
        before != self.height
    }

    /// The button came up. Returns true if the top edge was held.
    pub fn release(&mut self) -> bool {
        self.drag.take().is_some()
    }

    /// The button came up where it went down.
    pub fn click(&mut self, hit: PaneHit, out: &mut Vec<Request>) -> Clicked {
        match hit {
            PaneHit::Tab(i) => {
                let was_open = self.open;
                if self.tab != TABS[i].0 || !was_open {
                    self.tab = TABS[i].0;
                    self.open = true;
                    self.scroll = 0.0;
                    out.extend(self.loads());
                }
                if was_open { Clicked::Redraw } else { Clicked::Open(true) }
            }
            PaneHit::Fold => {
                self.open = !self.open;
                out.extend(self.loads());
                Clicked::Open(self.open)
            }
            PaneHit::File(index) => {
                let Some(files) = &mut self.files else { return Clicked::Nothing };
                // Shown at once; the next answer says what really holds.
                for f in files.iter_mut().filter(|f| f["index"].as_u64() == Some(index as u64)) {
                    f["download"] = json!(!f["download"].as_bool().unwrap_or(true));
                }
                let skip: Vec<u64> = files.iter().filter(|f| f["download"] == false).filter_map(|f| f["index"].as_u64()).collect();
                out.push(Request {
                    method: "torrents.select_files",
                    params: json!({ "hash": self.hash, "skip": skip }),
                    tag: Tag::Done { toast: None, close: false },
                });
                Clicked::Redraw
            }
            PaneHit::Grip | PaneHit::Other => Clicked::Nothing,
        }
    }

    pub fn wheel(&mut self, r: Rect, lines: f32) -> bool {
        let before = self.scroll;
        self.scroll = (self.scroll + lines * ROW_H).clamp(0.0, self.max_scroll(r));
        before != self.scroll
    }

    // ---- painting --------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn paint(&self, s: &mut Scene, th: &Theme, r: Rect, t: &TorrentStatus, labels: Option<&Labels>, hover: Option<PaneHit>, state_color: Rgba) {
        s.fill(r, th.bg, 0.0);
        if self.open {
            let body = self.body(r);
            let facts = self.facts(t, labels);
            debug_assert_eq!(facts.len(), FACTS);
            let scroll = self.scroll.min(self.max_scroll(r));
            match self.tab {
                Tab::General => self.paint_facts(s, th, body, &facts, scroll, state_color),
                _ => self.paint_table(s, th, body, t, scroll),
            }
            let content = self.content_height(body);
            if content > body.h && body.h > 0.0 {
                let thumb = (body.h * body.h / content).max(24.0);
                let y = body.y + (body.h - thumb) * (scroll / (content - body.h));
                s.fill(Rect::new(body.right() - 9.0, y + 2.0, 5.0, thumb - 4.0), th.text_dim.alpha(110), 2.5);
            }
        }

        // The tab strip, above whatever scrolled under it.
        let head = self.head(r);
        s.fill(head, th.panel, 0.0);
        s.fill(Rect::new(r.x, r.y, r.w, 1.0), th.hairline, 0.0);
        if self.open {
            s.fill(Rect::new(r.x, head.bottom() - 1.0, r.w, 1.0), th.hairline, 0.0);
        }
        if self.open && (hover == Some(PaneHit::Grip) || self.drag.is_some()) {
            s.fill(Rect::new(r.x, r.y, r.w, 2.0), th.accent, 0.0);
        }
        let mut right = head.x;
        for (i, (tab, title, _)) in TABS.iter().enumerate() {
            let rect = self.tab_rect(r, i);
            let on = self.open && *tab == self.tab;
            let color = if on || hover == Some(PaneHit::Tab(i)) { th.text } else { th.text_dim };
            s.text(*title, rect, TEXT, color, Font::Semibold, Align::Center);
            if on {
                s.fill(Rect::new(rect.x + 12.0, head.bottom() - 2.0, rect.w - 24.0, 2.0), th.accent, 1.0);
            }
            right = rect.right();
        }
        let fold = self.fold_rect(r);
        if hover == Some(PaneHit::Fold) {
            s.fill(fold, th.hover, 6.0);
        }
        s.text(if self.open { CHEVRON_DOWN } else { CHEVRON_UP }, fold, 10.0, th.text_dim, Font::Icon, Align::Center);
        let name = Rect::new(right + 16.0, head.y, (fold.x - right - 28.0).max(0.0), HEAD_H);
        s.text(t.name.clone(), name, SMALL, th.text_dim, Font::Regular, Align::Right);
    }

    fn facts(&self, t: &TorrentStatus, labels: Option<&Labels>) -> [(&'static str, String); FACTS] {
        let done = t.total_size > 0 && t.completed == t.total_size;
        let ratio = if t.total_size == 0 { 0.0 } else { t.uploaded as f64 / t.total_size as f64 };
        let dash = |s: String| if s.is_empty() { "\u{2013}".to_string() } else { s };
        [
            ("Status", match (&t.error, t.state) {
                (Some(e), TorrentState::Error) => format!("{}: {e}", format_state(t)),
                _ => format_state(t),
            }),
            ("Progress", format!("{:.1}%", (t.progress * 1000.0).floor() / 10.0)),
            ("Size", if done || t.total_size == 0 { dash(if t.total_size == 0 { String::new() } else { format_size(t.total_size) }) } else { format!("{} of {}", format_size(t.completed), format_size(t.total_size)) }),
            ("Downloaded", format_size(t.downloaded)),
            ("Uploaded", format_size(t.uploaded)),
            ("Ratio", format!("{ratio:.2}")),
            ("Download speed", format_rate(t.down_rate)),
            ("Upload speed", format_rate(t.up_rate)),
            ("Time left", dash(format_eta(t.eta))),
            ("Peers", format!("{} connected, {} of them seeds", t.peers, t.seeds)),
            ("Category", dash(labels.map(|l| l.category.clone()).unwrap_or_default())),
            ("Tags", dash(labels.map(|l| l.tags.join(", ")).unwrap_or_default())),
            ("Save path", t.save_dir.to_string_lossy().into_owned()),
            ("Info-hash", ferrite_engine::hex(&t.info_hash)),
        ]
    }

    fn paint_facts(&self, s: &mut Scene, th: &Theme, body: Rect, facts: &[(&'static str, String)], scroll: f32, state_color: Rgba) {
        let n = Self::fact_columns(body);
        let w = (body.w - 2.0 * PAD) / n as f32;
        // Down each column in turn, so related facts stay together.
        let per_col = facts.len().div_ceil(n);
        for (i, (label, value)) in facts.iter().enumerate() {
            let (c, row) = (i / per_col, i % per_col);
            let x = body.x + PAD + c as f32 * w;
            let y = body.y + 10.0 + row as f32 * FACT_H - scroll;
            if y + FACT_H < body.y || y > body.bottom() {
                continue;
            }
            let color = if *label == "Status" { state_color } else { th.text };
            push(s, (*label).into(), Rect::new(x, y, 118.0, FACT_H), body, SMALL, th.text_dim, Font::Regular, Align::Left);
            push(s, value.clone(), Rect::new(x + 124.0, y, (w - 140.0).max(0.0), FACT_H), body, TEXT, color, Font::Regular, Align::Left);
        }
    }

    fn table(&self, th: &Theme, t: &TorrentStatus) -> Result<Vec<Vec<Cell>>, &'static str> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let dim = |s: String| Cell::Text(s, th.text_dim);
        let waiting = t.state == TorrentState::Metadata;
        match self.tab {
            Tab::General => Ok(Vec::new()),
            Tab::Trackers => {
                let Some(list) = &self.trackers else { return Err("") };
                if list.is_empty() {
                    return Err(if waiting { "The trackers are listed once the metadata has been fetched." } else { "This torrent has no trackers. Peers come from the DHT and peer exchange." });
                }
                let count = |v: &Value| v.as_u64().map(|n| n.to_string()).unwrap_or_default();
                Ok(list
                    .iter()
                    .map(|k| {
                        let state = k["state"].as_str().unwrap_or_default();
                        let status = match state {
                            "error" => Cell::Text(k["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("Error").to_string(), th.red),
                            "working" => Cell::Text("Working".into(), th.green),
                            _ => dim("Not asked yet".into()),
                        };
                        vec![
                            Cell::Text(text(&k["url"]), th.text),
                            status,
                            dim(if state == "working" { count(&k["peers"]) } else { String::new() }),
                            dim(count(&k["seeders"])),
                            dim(count(&k["leechers"])),
                            dim(when(k["last_announce"].as_u64())),
                            dim(when(k["next_announce"].as_u64())),
                        ]
                    })
                    .collect())
            }
            Tab::Peers => {
                let Some(list) = &self.peers else { return Err("") };
                if list.is_empty() {
                    return Err("Not connected to any peers.");
                }
                let size = |v: &Value| v.as_u64().filter(|&n| n > 0).map(format_size).unwrap_or_default();
                Ok(list
                    .iter()
                    .map(|k| {
                        let progress = k["progress"].as_f64().unwrap_or(0.0) as f32;
                        let mut how = if k["outgoing"] == true { "Outgoing".to_string() } else { "Incoming".to_string() };
                        if k["encrypted"] == true {
                            how.push_str(", encrypted");
                        }
                        vec![
                            Cell::Text(text(&k["address"]), th.text),
                            dim(text(&k["client"])),
                            Cell::Bar(progress, percent(progress)),
                            dim(format_rate(k["download_rate"].as_u64().unwrap_or(0))),
                            dim(format_rate(k["upload_rate"].as_u64().unwrap_or(0))),
                            dim(size(&k["downloaded_bytes"])),
                            dim(size(&k["uploaded_bytes"])),
                            dim(how),
                        ]
                    })
                    .collect())
            }
            Tab::Files => {
                let Some(list) = &self.files else { return Err("") };
                if list.is_empty() {
                    return Err("The file list is known once the metadata has been fetched.");
                }
                // Inside the torrent's own folder, its name says nothing.
                let parts: Vec<Vec<&str>> = list.iter().map(|f| f["path"].as_str().unwrap_or_default().split(['/', '\\']).collect()).collect();
                let cut = if parts.iter().all(|p| p.len() > 1 && p[0] == parts[0][0]) { parts[0][0].len() + 1 } else { 0 };
                Ok(list
                    .iter()
                    .map(|f| {
                        let size = f["size_bytes"].as_u64().unwrap_or(0);
                        let progress = if size == 0 { 1.0 } else { f["completed_bytes"].as_u64().unwrap_or(0) as f32 / size as f32 };
                        let wanted = f["download"].as_bool().unwrap_or(true);
                        let path = f["path"].as_str().unwrap_or_default();
                        vec![
                            Cell::Check(wanted),
                            Cell::Text(path.get(cut..).unwrap_or(path).to_string(), if wanted { th.text } else { th.text_dim }),
                            dim(format_size(size)),
                            Cell::Bar(progress, percent(progress)),
                        ]
                    })
                    .collect())
            }
        }
    }

    fn paint_table(&self, s: &mut Scene, th: &Theme, body: Rect, t: &TorrentStatus, scroll: f32) {
        let cols = self.columns();
        let rects = self.column_rects(body);
        let rows = match self.table(th, t) {
            Ok(rows) => rows,
            Err(why) => {
                s.text(why, Rect::new(body.x, body.y, body.w, body.h.min(90.0)), TEXT, th.text_dim, Font::Regular, Align::Center);
                return;
            }
        };
        let area = Rect::new(body.x, body.y + ROW_H, body.w, (body.h - ROW_H).max(0.0));
        for (i, row) in rows.iter().enumerate() {
            let y = area.y + i as f32 * ROW_H - scroll;
            if y + ROW_H <= area.y || y >= area.bottom() {
                continue;
            }
            for ((cell, &(x, w)), column) in row.iter().zip(&rects).zip(cols) {
                let rect = Rect::new(x, y, (w - 18.0).max(0.0), ROW_H);
                match cell {
                    Cell::Text(text, color) => push(s, text.clone(), rect, area, TEXT, *color, Font::Regular, column.align),
                    Cell::Bar(progress, label) => {
                        // A bar that would poke out of the pane is left to its number.
                        let bar = Rect::new(x, y + ROW_H / 2.0 - 2.5, (w - 70.0).max(0.0), 5.0);
                        if bar.y >= area.y && bar.bottom() <= area.bottom() {
                            s.fill(bar, th.track, 2.5);
                            let filled = bar.w * progress.clamp(0.0, 1.0);
                            if filled > 0.5 {
                                s.fill(Rect::new(bar.x, bar.y, filled.max(5.0), bar.h), if *progress >= 1.0 { th.green } else { th.blue }, 2.5);
                            }
                        }
                        push(s, label.clone(), Rect::new(bar.right() + 6.0, y, 52.0, ROW_H), area, SMALL, th.text_dim, Font::Regular, Align::Right);
                    }
                    Cell::Check(on) => {
                        let b = Rect::new(x, y + ROW_H / 2.0 - 8.0, 16.0, 16.0);
                        if b.y >= area.y && b.bottom() <= area.bottom() {
                            if *on {
                                s.fill(b, th.accent, 4.0);
                                push(s, CHECK.to_string(), b, area, 10.0, th.on_accent(), Font::Icon, Align::Center);
                            } else {
                                s.stroke(b, Rgba::TRANSPARENT, 4.0, 1.0, th.text_dim);
                            }
                        }
                    }
                }
            }
        }
        // Column titles stay put.
        let head = Rect::new(body.x, body.y, body.w, ROW_H);
        s.fill(head, th.bg, 0.0);
        for (c, &(x, w)) in cols.iter().zip(&rects) {
            s.text(c.title, Rect::new(x, head.y, (w - 18.0).max(0.0), ROW_H), SMALL, th.text_dim, Font::Semibold, c.align);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push(s: &mut Scene, text: String, rect: Rect, clip: Rect, size: f32, color: Rgba, font: Font, align: Align) {
    if !text.is_empty() && rect.w > 0.0 {
        s.texts.push(Text { text, rect, clip: Some(clip), size, color, font, align, caret: None });
    }
}

fn percent(progress: f32) -> String {
    format!("{:.1}%", (progress.clamp(0.0, 1.0) * 1000.0).floor() / 10.0)
}

/// A moment as seconds since 1970, told as how long ago or how far off it is.
pub(crate) fn when(unix: Option<u64>) -> String {
    let Some(unix) = unix else { return String::new() };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs();
    let span = |secs: u64| match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        3600..86400 => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
        _ => format!("{} d", secs / 86400),
    };
    if unix <= now { format!("{} ago", span(now - unix)) } else { format!("in {}", span(unix - now)) }
}
