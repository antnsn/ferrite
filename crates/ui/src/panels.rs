//! The panels that open over the torrent list: one torrent's details,
//! categories and tags, RSS feeds, and what a cross-seed search found.
//!
//! A panel never touches the engine. It asks for data and changes through
//! [`Request`]s, which name a method of the control API (the same one the
//! web interface and agents use) and its parameters; the shell runs them and
//! hands each answer back with the request's [`Tag`].

use serde_json::{Value, json};

use crate::format_size;
use crate::scene::Align;
use crate::sheet::{Cell, Item, Sheet, SheetEvent, Style, Tone, Width};

const REMOVE: char = '\u{E711}';

/// What an answer is for.
#[derive(Clone, PartialEq, Debug)]
pub enum Tag {
    Torrent,
    Files,
    Categories,
    Tags,
    Rss,
    /// A change was made: say so, then close the panel or load it again.
    Done { toast: Option<String>, close: bool },
    /// The result of a cross-seed search.
    Found,
    /// Something the details pane under the list shows, about this torrent.
    Pane { what: crate::pane::Load, hash: String },
}

#[derive(Clone, PartialEq, Debug)]
pub struct Request {
    pub method: &'static str,
    pub params: Value,
    pub tag: Tag,
}

impl Request {
    fn load(method: &'static str, params: Value, tag: Tag) -> Request {
        Request { method, params, tag }
    }
    fn change(method: &'static str, params: Value) -> Request {
        Request { method, params, tag: Tag::Done { toast: None, close: false } }
    }
    fn told(method: &'static str, params: Value, toast: &str, close: bool) -> Request {
        Request { method, params, tag: Tag::Done { toast: Some(toast.into()), close } }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum PanelEvent {
    None,
    Redraw,
    Close,
    Copy(String),
    /// Show a native folder picker; answer with [`Panel::folder_picked`].
    BrowseFolder,
    /// Show a native picker for a `.torrent`; answer with [`Panel::torrent_picked`].
    PickTorrent,
    /// Something the user should be told, e.g. a value that makes no sense.
    Toast(String),
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// A seeding limit as it is written in a field: empty follows the
/// defaults, `none` lifts the limit.
fn share_text(v: &Value) -> String {
    match v.as_f64() {
        None => String::new(),
        Some(n) if n < 0.0 => "none".into(),
        Some(n) if n.fract() == 0.0 => format!("{n:.0}"),
        Some(n) => n.to_string(),
    }
}

/// The other way round. `unset` and `none` are how the method at hand
/// spells "follow the defaults" and "no limit".
fn share_value(field: &str, unset: Value, none: Value) -> Result<Value, String> {
    let field = field.trim();
    if field.is_empty() {
        return Ok(unset);
    }
    if field.eq_ignore_ascii_case("none") {
        return Ok(none);
    }
    match field.replace(',', ".").parse::<f64>() {
        Ok(n) if n >= 0.0 => Ok(json!(n)),
        _ => Err("Write a number, none, or leave it empty.".into()),
    }
}

fn kv(key: &str, value: impl Into<String>) -> Item {
    Item::Fact(key.into(), value.into())
}

fn state_text(t: &Value) -> String {
    let done = t["size_bytes"].as_u64().unwrap_or(0) > 0 && t["completed_bytes"] == t["size_bytes"];
    match t["state"].as_str().unwrap_or("") {
        "fetching_metadata" => "Fetching metadata".into(),
        "checking" => "Checking".into(),
        "downloading" if t["download_rate"].as_u64() == Some(0) => "Stalled".into(),
        "downloading" => "Downloading".into(),
        "seeding" => "Seeding".into(),
        "queued" => "Queued".into(),
        "moving" => "Moving".into(),
        "paused" if done => "Completed".into(),
        "paused" => "Paused".into(),
        "error" => match t["error"].as_str() {
            Some(e) => format!("Error: {e}"),
            None => "Error".into(),
        },
        other => other.to_string(),
    }
}

// ---- details -------------------------------------------------------------

struct FileRow {
    index: u64,
    path: String,
    size: u64,
    wanted: bool,
}

pub struct Details {
    hash: String,
    torrent: Value,
    files: Vec<FileRow>,
    files_known: bool,
    /// The save path as edited; moving happens on "Move".
    path: String,
    /// The save path the torrent last reported.
    known_path: Option<String>,
    searching: bool,
    sheet: Sheet,
}

impl Details {
    fn new(hash: String, name: String) -> Details {
        let mut d = Details {
            hash,
            torrent: Value::Null,
            files: Vec::new(),
            files_known: false,
            path: String::new(),
            known_path: None,
            searching: false,
            sheet: Sheet::new(name, 760.0),
        };
        d.rebuild();
        d
    }

    fn loads(&self) -> Vec<Request> {
        let mut out = vec![Request::load("torrents.get", json!({ "hash": self.hash }), Tag::Torrent)];
        if !self.files_known {
            out.push(Request::load("torrents.files", json!({ "hash": self.hash }), Tag::Files));
        }
        out
    }

    fn response(&mut self, tag: &Tag, value: &Value) {
        match tag {
            Tag::Torrent => {
                if value["hash"].as_str().is_some_and(|h| h != self.hash) {
                    return; // an answer about a torrent shown earlier
                }
                // A path being typed is kept until the torrent itself moves.
                let path = text(&value["save_path"]);
                if self.known_path.as_ref() != Some(&path) {
                    self.path = path.clone();
                    self.known_path = Some(path);
                }
                self.torrent = value.clone();
                self.sheet.values_loaded();
                self.sheet.show_value("path", self.path.clone());
            }
            Tag::Files => {
                self.files = value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|f| FileRow {
                        index: f["index"].as_u64().unwrap_or(0),
                        path: text(&f["path"]),
                        size: f["size_bytes"].as_u64().unwrap_or(0),
                        wanted: f["download"].as_bool().unwrap_or(true),
                    })
                    .collect();
                self.files_known = !self.files.is_empty();
            }
            _ => {}
        }
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let t = &self.torrent;
        if t.is_null() {
            self.sheet.items = vec![Item::Note("Loading…".into(), Tone::Dim)];
            self.sheet.footer = vec![Cell::button("close", "Close")];
            return;
        }
        let bytes = |key: &str| t[key].as_u64().unwrap_or(0);
        let (size, completed, uploaded) = (bytes("size_bytes"), bytes("completed_bytes"), bytes("uploaded_bytes"));
        let ratio = if size > 0 { uploaded as f64 / size as f64 } else { 0.0 };
        self.sheet.title = text(&t["name"]);
        self.sheet.subtitle = state_text(t);
        let mut items = vec![
            kv("Size", format!("{} of {}", format_size(completed), format_size(size))),
            kv("Uploaded", format!("{} (ratio {ratio:.2})", format_size(uploaded))),
            kv("Peers", format!("{} connected, {} seeds", bytes("peers"), bytes("seeds"))),
        ];
        if let Some(source) = t["cross_seed_of"].as_str() {
            items.push(kv("Cross-seed of", source));
        }
        let waiting = t["download_path"].as_str();
        if let Some(dir) = waiting {
            items.push(kv("Downloading in", dir));
        }
        items.push(Item::Row(vec![
            (Width::Fixed(130.0), Cell::dim("Info-hash")),
            (Width::Flex(1.0), Cell::label(self.hash.clone())),
            (Width::Fixed(70.0), Cell::button("copy.hash", "Copy")),
        ]));

        items.push(Item::Heading(if waiting.is_some() { "Save path (moved here when complete)" } else { "Save path" }.into()));
        items.push(Item::Row(vec![
            (Width::Flex(1.0), Cell::field("path", self.path.clone(), "Folder")),
            (Width::Fixed(84.0), Cell::button("browse", "Browse")),
            (Width::Fixed(70.0), Cell::button("move", "Move")),
        ]));

        let tags: Vec<&str> = t["tags"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        items.push(Item::Heading("Labels and limits".into()));
        items.push(Item::Row(vec![(Width::Flex(1.0), Cell::caption("Category")), (Width::Flex(1.0), Cell::caption("Tags (comma-separated)"))]));
        items.push(Item::Row(vec![
            (Width::Flex(1.0), Cell::field("category", text(&t["category"]), "None")),
            (Width::Flex(1.0), Cell::field("tags", tags.join(", "), "None")),
        ]));
        let rate = |key: &str| match t[key].as_u64() {
            Some(0) | None => String::new(),
            Some(n) => n.to_string(),
        };
        items.push(Item::Row(vec![
            (Width::Flex(1.0), Cell::caption("Download limit (KiB/s)")),
            (Width::Flex(1.0), Cell::caption("Upload limit (KiB/s)")),
            (Width::Flex(1.0), Cell::caption("Stop at ratio")),
            (Width::Flex(1.0), Cell::caption("Stop after (minutes)")),
        ]));
        items.push(Item::Row(vec![
            (Width::Flex(1.0), Cell::field("down", rate("download_limit"), "Unlimited")),
            (Width::Flex(1.0), Cell::field("up", rate("upload_limit"), "Unlimited")),
            (Width::Flex(1.0), Cell::field("ratio", share_text(&t["ratio_limit"]), "Default")),
            (Width::Flex(1.0), Cell::field("minutes", share_text(&t["seed_minutes"]), "Default")),
        ]));
        items.push(Item::Note(
            "Leave a seeding limit empty to follow the category and the settings, or write none to seed without it.".into(),
            Tone::Dim,
        ));

        let done = size > 0 && completed == size && waiting.is_none();
        if done && t["cross_seed_of"].is_null() {
            items.push(Item::Heading("Cross-seed".into()));
            items.push(Item::Note(
                "Seed these files for the same release on another tracker, without downloading them again.".into(),
                Tone::Dim,
            ));
            let search = if self.searching { "Searching…" } else { "Search the indexers" };
            items.push(Item::Row(vec![
                (Width::Fixed(170.0), Cell::styled("cross.search", search, Style::Plain, !self.searching)),
                (Width::Fixed(150.0), Cell::button("cross.file", "Add its .torrent…")),
                (Width::Flex(1.0), Cell::Empty),
            ]));
        }

        items.push(Item::Heading("Files".into()));
        if self.files.is_empty() {
            items.push(Item::Note("The file list is known once the metadata has been fetched.".into(), Tone::Dim));
        } else {
            let wanted = self.files.iter().filter(|f| f.wanted);
            let summary = format!(
                "{} of {} files, {}",
                wanted.clone().count(),
                self.files.len(),
                format_size(wanted.map(|f| f.size).sum())
            );
            items.push(Item::Row(vec![
                (Width::Flex(1.0), Cell::caption(summary)),
                (Width::Fixed(60.0), Cell::button("files.all", "All")),
                (Width::Fixed(60.0), Cell::button("files.none", "None")),
            ]));
            // The folder every file is in is the torrent's name, shown above already.
            let root = self.files[0].path.split(['/', '\\']).next().unwrap_or("").to_string();
            let cut = if self.files.len() > 1 && !root.is_empty() && self.files.iter().all(|f| {
                f.path.strip_prefix(root.as_str()).is_some_and(|rest| rest.starts_with(['/', '\\']))
            }) {
                root.len() + 1
            } else {
                0
            };
            for (i, f) in self.files.iter().enumerate() {
                items.push(Item::Row(vec![
                    (Width::Fixed(24.0), Cell::Check { id: format!("file:{i}"), on: f.wanted }),
                    (Width::Flex(1.0), if f.wanted { Cell::label(&f.path[cut..]) } else { Cell::dim(&f.path[cut..]) }),
                    (Width::Fixed(90.0), Cell::toned(format_size(f.size), Tone::Dim, Align::Right)),
                ]));
            }
        }
        self.sheet.items = items;

        let mut footer = vec![Cell::button("close", "Close")];
        if !self.files.is_empty() {
            footer.push(Cell::button("recheck", "Check files again"));
        }
        if self.files.len() > 1 {
            let any = self.files.iter().any(|f| f.wanted);
            footer.push(Cell::styled("apply", "Apply file selection", Style::Primary, any));
        }
        self.sheet.footer = footer;
    }

    fn event(&mut self, ev: SheetEvent, out: &mut Vec<Request>) -> PanelEvent {
        let hash = self.hash.clone();
        match ev {
            SheetEvent::Commit { id, value } => {
                let limits = |key: &str, v: Value| Request::change("torrents.set_limits", json!({ "hash": hash, key: v }));
                let share = |key: &str| share_value(&value, json!("default"), json!("none")).map(|v| limits(key, v));
                let rate = |key: &str| match value.parse::<u64>() {
                    Ok(n) => Ok(limits(key, json!(n))),
                    Err(_) if value.is_empty() => Ok(limits(key, json!(0))),
                    Err(_) => Err("Write a whole number of KiB/s, or leave it empty for no limit.".to_string()),
                };
                let request = match id.as_str() {
                    "path" => {
                        self.path = value;
                        return PanelEvent::Redraw;
                    }
                    "category" => Ok(Request::change("torrents.set_category", json!({ "hash": hash, "category": value }))),
                    "tags" => Ok(Request::change("torrents.set_tags", json!({ "hash": hash, "clear": true, "add": value }))),
                    "down" => rate("download_limit"),
                    "up" => rate("upload_limit"),
                    "ratio" => share("ratio_limit"),
                    "minutes" => share("seed_minutes"),
                    _ => return PanelEvent::Redraw,
                };
                match request {
                    Ok(r) => {
                        out.push(r);
                        PanelEvent::Redraw
                    }
                    Err(e) => {
                        self.sheet.values_loaded();
                        PanelEvent::Toast(e)
                    }
                }
            }
            SheetEvent::Click(id) => match id.as_str() {
                "close" => PanelEvent::Close,
                "copy.hash" => PanelEvent::Copy(hash),
                "browse" => PanelEvent::BrowseFolder,
                "move" => {
                    if self.path.trim().is_empty() {
                        return PanelEvent::Toast("Write the folder to move the files to.".into());
                    }
                    out.push(Request::told("torrents.set_location", json!({ "hash": hash, "path": self.path.trim() }), "Moving the files", false));
                    PanelEvent::Redraw
                }
                "cross.search" => {
                    self.searching = true;
                    self.rebuild();
                    out.push(Request { method: "torrents.find_cross_seeds", params: json!({ "hash": hash }), tag: Tag::Found });
                    PanelEvent::Redraw
                }
                "cross.file" => PanelEvent::PickTorrent,
                "recheck" => {
                    out.push(Request::told("torrents.recheck", json!({ "hash": hash }), "Checking the files again", true));
                    PanelEvent::Redraw
                }
                "apply" => {
                    let skip: Vec<u64> = self.files.iter().filter(|f| !f.wanted).map(|f| f.index).collect();
                    out.push(Request::told("torrents.select_files", json!({ "hash": hash, "skip": skip }), "File selection applied", true));
                    PanelEvent::Redraw
                }
                "files.all" | "files.none" => {
                    for f in &mut self.files {
                        f.wanted = id == "files.all";
                    }
                    self.rebuild();
                    PanelEvent::Redraw
                }
                other => {
                    if let Some(f) = other.strip_prefix("file:").and_then(|i| i.parse::<usize>().ok()).and_then(|i| self.files.get_mut(i)) {
                        f.wanted = !f.wanted;
                        self.rebuild();
                    }
                    PanelEvent::Redraw
                }
            },
            SheetEvent::Close => PanelEvent::Close,
            SheetEvent::Redraw => PanelEvent::Redraw,
            SheetEvent::None => PanelEvent::None,
        }
    }
}

// ---- categories and tags -------------------------------------------------

pub struct Labels {
    categories: Vec<Value>,
    tags: Vec<String>,
    loaded: bool,
    sheet: Sheet,
}

impl Labels {
    fn new() -> Labels {
        let mut l = Labels { categories: Vec::new(), tags: Vec::new(), loaded: false, sheet: Sheet::new("Categories and tags", 780.0) };
        l.rebuild();
        l
    }

    fn loads(&self) -> Vec<Request> {
        vec![Request::load("categories.list", json!({}), Tag::Categories), Request::load("tags.list", json!({}), Tag::Tags)]
    }

    fn response(&mut self, tag: &Tag, value: &Value) {
        match tag {
            Tag::Categories => {
                self.categories = value.as_array().cloned().unwrap_or_default();
                self.loaded = true;
                self.sheet.values_loaded();
            }
            Tag::Tags => self.tags = value.as_array().into_iter().flatten().map(text).collect(),
            _ => {}
        }
        self.rebuild();
    }

    fn rebuild(&mut self) {
        const COLS: [Width; 5] = [Width::Fixed(160.0), Width::Flex(1.0), Width::Fixed(100.0), Width::Fixed(120.0), Width::Fixed(30.0)];
        let mut items = vec![Item::Heading("Categories".into())];
        if !self.loaded {
            items.push(Item::Note("Loading…".into(), Tone::Dim));
        } else if self.categories.is_empty() {
            items.push(Item::Note("No categories yet.".into(), Tone::Dim));
        } else {
            let captions = ["Name", "Save path", "Stop at ratio", "Stop after (min)", ""];
            items.push(Item::Row(COLS.iter().zip(captions).map(|(w, c)| (*w, Cell::caption(c))).collect()));
            for c in &self.categories {
                let name = text(&c["name"]);
                items.push(Item::Row(vec![
                    (COLS[0], Cell::label(name.clone())),
                    (COLS[1], Cell::field(format!("cat.path:{name}"), text(&c["save_path"]), "Default save path")),
                    (COLS[2], Cell::field(format!("cat.ratio:{name}"), share_text(&c["ratio_limit"]), "Default")),
                    (COLS[3], Cell::field(format!("cat.minutes:{name}"), share_text(&c["seed_minutes"]), "Default")),
                    (COLS[4], Cell::Icon { id: format!("cat.remove:{name}"), glyph: REMOVE }),
                ]));
            }
        }
        items.push(Item::Note(
            "Torrents in a category are saved to its path and follow its seeding limits, unless they have their own. Write none for no limit.".into(),
            Tone::Dim,
        ));
        items.push(Item::Row(vec![(Width::Flex(1.0), Cell::field("new.category", "", "New category")), (Width::Fixed(70.0), Cell::button("add", "Add"))]));

        items.push(Item::Heading("Tags".into()));
        if self.loaded && self.tags.is_empty() {
            items.push(Item::Note("No tags yet.".into(), Tone::Dim));
        }
        for row in self.tags.chunks(3) {
            let mut cells = Vec::new();
            for n in 0..3 {
                match row.get(n) {
                    Some(tag) => {
                        cells.push((Width::Flex(1.0), Cell::label(tag.clone())));
                        cells.push((Width::Fixed(30.0), Cell::Icon { id: format!("tag.remove:{tag}"), glyph: REMOVE }));
                    }
                    None => {
                        cells.push((Width::Flex(1.0), Cell::Empty));
                        cells.push((Width::Fixed(30.0), Cell::Empty));
                    }
                }
            }
            items.push(Item::Row(cells));
        }
        items.push(Item::Row(vec![(Width::Flex(1.0), Cell::field("new.tag", "", "New tag")), (Width::Fixed(70.0), Cell::button("add", "Add"))]));
        self.sheet.items = items;
        self.sheet.footer = vec![Cell::styled("close", "Done", Style::Primary, true)];
    }

    fn event(&mut self, ev: SheetEvent, out: &mut Vec<Request>) -> PanelEvent {
        match ev {
            SheetEvent::Commit { id, value } => {
                let (kind, name) = id.split_once(':').unwrap_or((id.as_str(), ""));
                let limit = |key: &str| share_value(&value, Value::Null, json!(-1)).map(|v| json!({ "name": name, key: v }));
                let params = match kind {
                    "new.category" => Ok(json!({ "name": value })),
                    "new.tag" => {
                        out.push(Request::change("tags.create", json!({ "tags": [value] })));
                        return PanelEvent::Redraw;
                    }
                    "cat.path" => Ok(json!({ "name": name, "save_path": value })),
                    "cat.ratio" => limit("ratio_limit"),
                    "cat.minutes" => limit("seed_minutes"),
                    _ => return PanelEvent::Redraw,
                };
                match params {
                    Ok(p) => {
                        out.push(Request::change("categories.create", p));
                        PanelEvent::Redraw
                    }
                    Err(e) => {
                        self.sheet.values_loaded();
                        PanelEvent::Toast(e)
                    }
                }
            }
            SheetEvent::Click(id) => {
                match id.split_once(':') {
                    Some(("cat.remove", name)) => out.push(Request::change("categories.remove", json!({ "name": name }))),
                    Some(("tag.remove", tag)) => out.push(Request::change("tags.remove", json!({ "tags": [tag] }))),
                    _ if id == "close" => return PanelEvent::Close,
                    _ => {}
                }
                PanelEvent::Redraw
            }
            SheetEvent::Close => PanelEvent::Close,
            SheetEvent::Redraw => PanelEvent::Redraw,
            SheetEvent::None => PanelEvent::None,
        }
    }
}

// ---- RSS -----------------------------------------------------------------

pub struct Feeds {
    rss: Value,
    /// Address of the feed whose items are listed.
    shown: String,
    reading: bool,
    sheet: Sheet,
}

impl Feeds {
    fn new() -> Feeds {
        let mut f = Feeds { rss: Value::Null, shown: String::new(), reading: false, sheet: Sheet::new("RSS", 860.0) };
        f.rebuild();
        f
    }

    fn loads(&self) -> Vec<Request> {
        vec![Request::load("rss.list", json!({}), Tag::Rss)]
    }

    fn feeds(&self) -> &[Value] {
        self.rss["feeds"].as_array().map_or(&[], Vec::as_slice)
    }

    fn response(&mut self, tag: &Tag, value: &Value) {
        if *tag == Tag::Rss {
            self.rss = value.clone();
            self.reading = false;
            self.sheet.values_loaded();
        }
        self.rebuild();
    }

    fn rebuild(&mut self) {
        if self.rss.is_null() {
            self.sheet.items = vec![Item::Note("Loading…".into(), Tone::Dim)];
            self.sheet.footer = vec![Cell::styled("close", "Done", Style::Primary, true)];
            return;
        }
        if !self.feeds().iter().any(|f| f["url"] == self.shown.as_str()) {
            self.shown = self.feeds().first().map(|f| text(&f["url"])).unwrap_or_default();
        }
        let mut items = vec![Item::Heading("Feeds".into())];
        if self.feeds().is_empty() {
            items.push(Item::Note("No feeds yet.".into(), Tone::Dim));
        }
        for f in self.feeds() {
            let count = f["items"].as_array().map_or(0, Vec::len);
            let (status, tone) = match f["error"].as_str() {
                Some(e) => (e.to_string(), Tone::Bad),
                None if f["fetched"].is_null() => ("Not read yet".to_string(), Tone::Dim),
                None => (format!("{count} item{}", if count == 1 { "" } else { "s" }), Tone::Dim),
            };
            items.push(Item::Row(vec![
                (Width::Fixed(240.0), Cell::label(text(&f["name"]))),
                (Width::Flex(1.0), Cell::toned(status, tone, Align::Left)),
                (Width::Fixed(30.0), Cell::Icon { id: format!("feed.remove:{}", text(&f["url"])), glyph: REMOVE }),
            ]));
        }
        let read = if self.reading { "Reading…" } else { "Read now" };
        items.push(Item::Row(vec![
            (Width::Flex(1.0), Cell::field("new.feed", "", "Feed address (https://…)")),
            (Width::Fixed(70.0), Cell::button("add", "Add")),
            (Width::Fixed(100.0), Cell::styled("refresh", read, Style::Plain, !self.reading && !self.feeds().is_empty())),
        ]));

        const COLS: [Width; 7] = [
            Width::Fixed(24.0),
            Width::Fixed(150.0),
            Width::Flex(1.0),
            Width::Flex(1.0),
            Width::Fixed(110.0),
            Width::Fixed(110.0),
            Width::Fixed(30.0),
        ];
        items.push(Item::Heading("Download rules".into()));
        let rules = self.rss["rules"].as_array().cloned().unwrap_or_default();
        if rules.is_empty() {
            items.push(Item::Note("No rules yet.".into(), Tone::Dim));
        } else {
            let captions = ["", "Name", "Title must contain", "Must not contain", "Category", "Tags", ""];
            items.push(Item::Row(COLS.iter().zip(captions).map(|(w, c)| (*w, Cell::caption(c))).collect()));
        }
        for r in &rules {
            let name = text(&r["name"]);
            let tags: Vec<&str> = r["tags"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            items.push(Item::Row(vec![
                (COLS[0], Cell::Check { id: format!("rule.enabled:{name}"), on: r["enabled"].as_bool().unwrap_or(false) }),
                (COLS[1], Cell::label(name.clone())),
                (COLS[2], Cell::field(format!("rule.must_contain:{name}"), text(&r["must_contain"]), "Anything")),
                (COLS[3], Cell::field(format!("rule.must_not_contain:{name}"), text(&r["must_not_contain"]), "Nothing")),
                (COLS[4], Cell::field(format!("rule.category:{name}"), text(&r["category"]), "None")),
                (COLS[5], Cell::field(format!("rule.tags:{name}"), tags.join(", "), "None")),
                (COLS[6], Cell::Icon { id: format!("rule.remove:{name}"), glyph: REMOVE }),
            ]));
        }
        items.push(Item::Note(
            "A rule adds new items whose title has every word: \"show 1080p | show 720p\" means show and 1080p, or show and 720p. \
             * and ? stand for any text and any one character. Rules look at items that arrive after the feed was first read; \
             older ones can be added below."
                .into(),
            Tone::Dim,
        ));
        items.push(Item::Row(vec![(Width::Flex(1.0), Cell::field("new.rule", "", "New rule")), (Width::Fixed(70.0), Cell::button("add", "Add"))]));

        items.push(Item::Heading("Items".into()));
        let feed = self.feeds().iter().find(|f| f["url"] == self.shown.as_str());
        if self.feeds().len() > 1 {
            let name = feed.map(|f| text(&f["name"])).unwrap_or_default();
            items.push(Item::Row(vec![(Width::Flex(1.0), Cell::label(name)), (Width::Fixed(110.0), Cell::button("feed.next", "Next feed"))]));
        }
        let list = feed.and_then(|f| f["items"].as_array()).cloned().unwrap_or_default();
        if list.is_empty() {
            let why = if feed.is_some() { "Nothing in this feed yet." } else { "Add a feed to see its items." };
            items.push(Item::Note(why.into(), Tone::Dim));
        }
        for item in &list {
            let action = if item["added"].is_null() {
                Cell::button(format!("item.add:{}", text(&item["id"])), "Add")
            } else {
                Cell::toned("Added", Tone::Dim, Align::Center)
            };
            items.push(Item::Row(vec![
                (Width::Flex(1.0), Cell::label(text(&item["title"]))),
                (Width::Fixed(170.0), Cell::toned(text(&item["error"]), Tone::Bad, Align::Right)),
                (Width::Fixed(70.0), action),
            ]));
        }
        self.sheet.items = items;
        self.sheet.footer = vec![Cell::styled("close", "Done", Style::Primary, true)];
    }

    fn event(&mut self, ev: SheetEvent, out: &mut Vec<Request>) -> PanelEvent {
        match ev {
            SheetEvent::Commit { id, value } => {
                match id.split_once(':').unwrap_or((id.as_str(), "")) {
                    ("new.feed", _) => {
                        self.reading = true;
                        self.rebuild();
                        out.push(Request::change("rss.add_feed", json!({ "url": value })));
                    }
                    ("new.rule", _) => out.push(Request::change("rss.set_rule", json!({ "name": value }))),
                    (kind, name) => {
                        if let Some(key) = kind.strip_prefix("rule.") {
                            out.push(Request::change("rss.set_rule", json!({ "name": name, key: value })));
                        }
                    }
                }
                PanelEvent::Redraw
            }
            SheetEvent::Click(id) => {
                match id.split_once(':') {
                    Some(("feed.remove", url)) => out.push(Request::change("rss.remove_feed", json!({ "url": url }))),
                    Some(("rule.remove", name)) => out.push(Request::change("rss.remove_rule", json!({ "name": name }))),
                    Some(("rule.enabled", name)) => {
                        let on = self.rss["rules"].as_array().into_iter().flatten().find(|r| r["name"] == name).and_then(|r| r["enabled"].as_bool());
                        out.push(Request::change("rss.set_rule", json!({ "name": name, "enabled": !on.unwrap_or(false) })));
                    }
                    Some(("item.add", item)) => out.push(Request::change("rss.download", json!({ "feed": self.shown, "id": item }))),
                    _ => match id.as_str() {
                        "close" => return PanelEvent::Close,
                        "refresh" => {
                            self.reading = true;
                            self.rebuild();
                            out.push(Request::change("rss.refresh", json!({})));
                        }
                        "feed.next" => {
                            let urls: Vec<String> = self.feeds().iter().map(|f| text(&f["url"])).collect();
                            if let Some(i) = urls.iter().position(|u| *u == self.shown) {
                                self.shown = urls[(i + 1) % urls.len()].clone();
                            }
                            self.rebuild();
                        }
                        _ => {}
                    },
                }
                PanelEvent::Redraw
            }
            SheetEvent::Close => PanelEvent::Close,
            SheetEvent::Redraw => PanelEvent::Redraw,
            SheetEvent::None => PanelEvent::None,
        }
    }
}

// ---- what a cross-seed search found --------------------------------------

fn found_sheet(found: &Value) -> Sheet {
    let mut sheet = Sheet::new(format!("Cross-seeds of {}", text(&found["name"])), 720.0);
    let results = found["results"].as_array().cloned().unwrap_or_default();
    let added = found["added"].as_u64().unwrap_or(0);
    let summary = if added > 0 { format!("Added {added} of {} found.", results.len()) } else { "Nothing new to add.".to_string() };
    let mut items = vec![Item::Note(summary, Tone::Normal)];
    for r in &results {
        let (title, indexer) = (text(&r["title"]), text(&r["indexer"]));
        let (word, tone) = if r["added"].as_bool() == Some(true) {
            ("Added", Tone::Good)
        } else if r["error"].is_string() {
            ("Failed", Tone::Bad)
        } else {
            ("Skipped", Tone::Dim)
        };
        items.push(Item::Row(vec![
            (Width::Flex(1.0), Cell::label(if title.is_empty() { indexer.clone() } else { title.clone() })),
            (Width::Fixed(70.0), Cell::toned(word, tone, Align::Right)),
        ]));
        let mut why = if word == "Added" {
            "Added; it starts once its data has been checked.".to_string()
        } else {
            r["skipped"].as_str().or(r["error"].as_str()).unwrap_or("").to_string()
        };
        if !title.is_empty() && word != "Added" {
            why = format!("{why} · {indexer}");
        }
        items.push(Item::Note(why, Tone::Dim));
    }
    sheet.items = items;
    sheet.footer = vec![Cell::styled("close", "Done", Style::Primary, true)];
    sheet
}

// ---- the panel on screen -------------------------------------------------

pub enum Panel {
    Details(Details),
    Labels(Labels),
    Feeds(Feeds),
    Found(Sheet),
}

impl Panel {
    pub fn details(hash: String, name: String) -> Panel {
        Panel::Details(Details::new(hash, name))
    }
    pub fn labels() -> Panel {
        Panel::Labels(Labels::new())
    }
    pub fn feeds() -> Panel {
        Panel::Feeds(Feeds::new())
    }
    pub fn found(result: &Value) -> Panel {
        Panel::Found(found_sheet(result))
    }

    pub fn sheet(&self) -> &Sheet {
        match self {
            Panel::Details(p) => &p.sheet,
            Panel::Labels(p) => &p.sheet,
            Panel::Feeds(p) => &p.sheet,
            Panel::Found(s) => s,
        }
    }

    pub fn sheet_mut(&mut self) -> &mut Sheet {
        match self {
            Panel::Details(p) => &mut p.sheet,
            Panel::Labels(p) => &mut p.sheet,
            Panel::Feeds(p) => &mut p.sheet,
            Panel::Found(s) => s,
        }
    }

    /// The requests that fetch what the panel shows.
    pub fn loads(&self) -> Vec<Request> {
        match self {
            Panel::Details(p) => p.loads(),
            Panel::Labels(p) => p.loads(),
            Panel::Feeds(p) => p.loads(),
            Panel::Found(_) => Vec::new(),
        }
    }

    /// The hash of the torrent a details panel is about.
    pub fn torrent(&self) -> Option<&str> {
        match self {
            Panel::Details(p) => Some(&p.hash),
            _ => None,
        }
    }

    pub fn response(&mut self, tag: &Tag, value: &Value) {
        match self {
            Panel::Details(p) => p.response(tag, value),
            Panel::Labels(p) => p.response(tag, value),
            Panel::Feeds(p) => p.response(tag, value),
            Panel::Found(_) => {}
        }
    }

    pub fn event(&mut self, ev: SheetEvent, out: &mut Vec<Request>) -> PanelEvent {
        match self {
            Panel::Details(p) => p.event(ev, out),
            Panel::Labels(p) => p.event(ev, out),
            Panel::Feeds(p) => p.event(ev, out),
            Panel::Found(_) => match ev {
                SheetEvent::Close => PanelEvent::Close,
                SheetEvent::Click(id) if id == "close" => PanelEvent::Close,
                SheetEvent::None => PanelEvent::None,
                _ => PanelEvent::Redraw,
            },
        }
    }

    /// A search that was running has ended without a result.
    pub fn idle(&mut self) {
        if let Panel::Details(p) = self {
            p.searching = false;
            p.rebuild();
        }
    }

    /// The folder chosen after [`PanelEvent::BrowseFolder`].
    pub fn folder_picked(&mut self, dir: String) {
        if let Panel::Details(p) = self {
            p.sheet.show_value("path", dir.clone());
            p.path = dir;
            p.rebuild();
        }
    }

    /// The `.torrent` chosen after [`PanelEvent::PickTorrent`].
    pub fn torrent_picked(&mut self, path: String, out: &mut Vec<Request>) {
        if let Panel::Details(p) = self {
            out.push(Request::told(
                "torrents.cross_seed",
                json!({ "hash": p.hash, "source": path }),
                "Checking the other torrent against the data",
                false,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn torrent() -> Value {
        json!({
            "hash": "aa", "name": "pack", "state": "paused", "size_bytes": 2000, "completed_bytes": 2000,
            "uploaded_bytes": 1000, "peers": 2, "seeds": 1, "save_path": "D:\\dl", "category": "movies",
            "tags": ["a", "b"], "download_limit": 0, "upload_limit": 64, "ratio_limit": 2.0, "seed_minutes": -1,
            "cross_seed_of": null, "download_path": null, "download_rate": 0, "error": null,
        })
    }

    #[test]
    fn details_turns_edits_into_requests() {
        let mut p = Panel::details("aa".into(), "pack".into());
        assert_eq!(p.loads().len(), 2);
        p.response(&Tag::Torrent, &torrent());
        p.response(&Tag::Files, &json!([
            { "index": 0, "path": "pack/a.bin", "size_bytes": 1000, "download": true },
            { "index": 1, "path": "pack/b.bin", "size_bytes": 1000, "download": true },
        ]));
        assert_eq!(p.loads().len(), 1); // the files are known now
        let labels: Vec<String> = p.sheet().items.iter().filter_map(|i| match i {
            Item::Row(cells) => cells.iter().find_map(|(_, c)| if let Cell::Label { text, .. } = c { Some(text.clone()) } else { None }),
            _ => None,
        }).collect();
        assert!(labels.contains(&"a.bin".to_string()), "{labels:?}");
        assert_eq!(p.sheet().subtitle, "Completed");

        let mut out = Vec::new();
        let commit = |id: &str, value: &str| SheetEvent::Commit { id: id.into(), value: value.into() };
        p.event(commit("ratio", "1,5"), &mut out);
        p.event(commit("minutes", ""), &mut out);
        p.event(commit("up", ""), &mut out);
        p.event(commit("tags", "x, y"), &mut out);
        assert_eq!(out[0].params, json!({ "hash": "aa", "ratio_limit": 1.5 }));
        assert_eq!(out[1].params, json!({ "hash": "aa", "seed_minutes": "default" }));
        assert_eq!(out[2].params, json!({ "hash": "aa", "upload_limit": 0 }));
        assert_eq!(out[3].method, "torrents.set_tags");
        assert_eq!(p.event(commit("ratio", "lots"), &mut out), PanelEvent::Toast("Write a number, none, or leave it empty.".into()));
        assert_eq!(out.len(), 4);

        // Unticking a file and applying sends the files to skip.
        p.event(SheetEvent::Click("file:1".into()), &mut out);
        p.event(SheetEvent::Click("apply".into()), &mut out);
        assert_eq!(out[4].params, json!({ "hash": "aa", "skip": [1] }));
        assert_eq!(out[4].tag, Tag::Done { toast: Some("File selection applied".into()), close: true });

        // The save path is only moved on request.
        p.event(commit("path", "E:\\other"), &mut out);
        assert_eq!(out.len(), 5);
        p.event(SheetEvent::Click("move".into()), &mut out);
        assert_eq!(out[5].params["path"], "E:\\other");
        assert_eq!(p.event(SheetEvent::Click("cross.file".into()), &mut out), PanelEvent::PickTorrent);
    }

    #[test]
    fn labels_and_feeds() {
        let mut p = Panel::labels();
        p.response(&Tag::Categories, &json!([{ "name": "movies", "save_path": "", "ratio_limit": null, "seed_minutes": 90 }]));
        p.response(&Tag::Tags, &json!(["a", "b", "c", "d"]));
        let mut out = Vec::new();
        let commit = |id: &str, value: &str| SheetEvent::Commit { id: id.into(), value: value.into() };
        p.event(commit("cat.ratio:movies", "none"), &mut out);
        p.event(commit("new.tag", "fresh"), &mut out);
        p.event(SheetEvent::Click("cat.remove:movies".into()), &mut out);
        assert_eq!(out[0].params, json!({ "name": "movies", "ratio_limit": -1 }));
        assert_eq!(out[1].method, "tags.create");
        assert_eq!(out[2].method, "categories.remove");

        let mut p = Panel::feeds();
        p.response(&Tag::Rss, &json!({
            "feeds": [{ "url": "https://a/feed", "name": "A", "fetched": 1, "error": null,
                        "items": [{ "id": "1", "title": "One", "added": null, "error": null }] }],
            "rules": [{ "name": "r", "enabled": true, "must_contain": "x", "must_not_contain": "", "category": "", "tags": [] }],
        }));
        let mut out = Vec::new();
        p.event(SheetEvent::Click("rule.enabled:r".into()), &mut out);
        p.event(SheetEvent::Click("item.add:1".into()), &mut out);
        p.event(commit("rule.category:r", "tv"), &mut out);
        assert_eq!(out[0].params, json!({ "name": "r", "enabled": false }));
        assert_eq!(out[1].params, json!({ "feed": "https://a/feed", "id": "1" }));
        assert_eq!(out[2].params, json!({ "name": "r", "category": "tv" }));

        let found = Panel::found(&json!({ "name": "pack", "added": 1, "results": [
            { "title": "pack.other", "indexer": "ix", "added": true },
            { "title": "", "indexer": "iy", "error": "timeout" },
        ] }));
        assert!(found.sheet().items.len() >= 5);
    }
}
