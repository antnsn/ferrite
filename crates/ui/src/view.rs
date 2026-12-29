//! The main window's content: toolbar, status filters, torrent table and
//! status bar. Pure state + layout: it consumes input events and torrent
//! snapshots and emits a [`Scene`], so every platform shares it and it can
//! be tested without a window.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use ferrite_config::Config;
use ferrite_engine::{InfoHash, TorrentState, TorrentStatus};
use serde_json::Value;

use crate::dialog::{AddDialog, DialogAction};
use crate::edit::TextEdit;
use crate::pane::{Clicked, Pane, PaneHit};
use crate::panels::{Panel, PanelEvent, Request, Tag};
use crate::scene::{Align, Edited, Font, Rect, Rgba, Scene, Text};
use crate::settings::{PageAction, SettingsPage};
use crate::sheet::SheetEvent;
use crate::{format_date, format_eta, format_rate, format_size, format_span, format_state, tracker_host};

const TOOLBAR_H: f32 = 52.0;
const SIDEBAR_W: f32 = 200.0;
const HEADER_H: f32 = 34.0;
const ROW_H: f32 = 38.0;
const STATUS_H: f32 = 30.0;
const CELL_PAD: f32 = 12.0;
const TEXT: f32 = 13.0;
const TEXT_SMALL: f32 = 12.0;

/// Code points in Segoe Fluent Icons / Segoe MDL2 Assets.
mod icon {
    pub const ADD: char = '\u{E710}';
    pub const LINK: char = '\u{E71B}';
    pub const PLAY: char = '\u{E768}';
    pub const PAUSE: char = '\u{E769}';
    pub const DELETE: char = '\u{E74D}';
    pub const LIST: char = '\u{E8FD}';
    pub const DOWNLOAD: char = '\u{E896}';
    pub const UPLOAD: char = '\u{E898}';
    pub const CHECK: char = '\u{E73E}';
    pub const BOLT: char = '\u{E945}';
    pub const ERROR: char = '\u{E783}';
    pub const SORT_UP: char = '\u{E70E}';
    pub const SORT_DOWN: char = '\u{E70D}';
    pub const SETTINGS: char = '\u{E713}';
    pub const INFO: char = '\u{E946}';
    pub const TOP: char = '\u{E74A}';
    pub const BOTTOM: char = '\u{E74B}';
    pub const FEED: char = '\u{E701}';
    pub const TAG: char = '\u{E8EC}';
    pub const SEARCH: char = '\u{E721}';
    pub const FOLDER: char = '\u{E8B7}';
}

/// How long a notification stays, in [`View::tick`]s.
const TOAST_TICKS: u8 = 9;

/// What an empty list says. The one place the view names a shortcut, and
/// so the one place it says Command where a Mac has it for Control.
#[cfg(target_os = "macos")]
const NO_TORRENTS_HINT: &str = "Drop a .torrent file here, or press \u{2318}V to paste a magnet link";
#[cfg(not(target_os = "macos"))]
const NO_TORRENTS_HINT: &str = "Drop a .torrent file here, or press Ctrl+V to paste a magnet link";

#[derive(Clone, Debug)]
pub struct Theme {
    pub dark: bool,
    pub bg: Rgba,
    /// Toolbar, sidebar and status bar.
    pub panel: Rgba,
    pub hairline: Rgba,
    pub hover: Rgba,
    pub selection: Rgba,
    pub text: Rgba,
    pub text_dim: Rgba,
    pub accent: Rgba,
    pub track: Rgba,
    pub blue: Rgba,
    pub green: Rgba,
    pub amber: Rgba,
    pub red: Rgba,
}

impl Theme {
    pub fn dark() -> Theme {
        Theme {
            dark: true,
            bg: Rgba::hex(0x17181C),
            panel: Rgba::hex(0x1E2026),
            hairline: Rgba(255, 255, 255, 16),
            hover: Rgba(255, 255, 255, 14),
            selection: Rgba::hex(0xF0683A).alpha(44),
            text: Rgba::hex(0xE8E9ED),
            text_dim: Rgba::hex(0x9296A3),
            accent: Rgba::hex(0xF0683A),
            track: Rgba(255, 255, 255, 24),
            blue: Rgba::hex(0x4C9AFF),
            green: Rgba::hex(0x3FB970),
            amber: Rgba::hex(0xE0A53A),
            red: Rgba::hex(0xF4666B),
        }
    }

    pub fn light() -> Theme {
        Theme {
            dark: false,
            bg: Rgba::hex(0xFFFFFF),
            panel: Rgba::hex(0xF4F5F7),
            hairline: Rgba(0, 0, 0, 24),
            hover: Rgba(0, 0, 0, 10),
            selection: Rgba::hex(0xE2551F).alpha(32),
            text: Rgba::hex(0x1B1C20),
            text_dim: Rgba::hex(0x60646F),
            accent: Rgba::hex(0xE2551F),
            track: Rgba(0, 0, 0, 22),
            blue: Rgba::hex(0x1A62D4),
            green: Rgba::hex(0x127A3E),
            amber: Rgba::hex(0x8A5A00),
            red: Rgba::hex(0xC42B33),
        }
    }

    /// Text on an accent fill. White on the orange is too faint to read
    /// comfortably (about 3:1); this ink is 5:1 or better in both themes.
    pub fn on_accent(&self) -> Rgba {
        Rgba::hex(0x1B0E08)
    }

    /// Behind selected text in a field: the accent, thin enough that the
    /// text on it keeps its contrast.
    pub fn selection(&self) -> Rgba {
        self.accent.alpha(if self.dark { 96 } else { 72 })
    }
}

/// Something the user asked for that the native shell must carry out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    AddTorrent,
    AddMagnet,
    Resume,
    Pause,
    Remove,
    OpenFolder,
    /// Change which files of the selected torrent are downloaded.
    SelectFiles,
    QueueTop,
    QueueBottom,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    None,
    Redraw,
    Command(Command),
    /// The user changed a setting; the shell validates, applies and saves it,
    /// then reports back through [`View::set_config`] or [`View::setting_rejected`].
    Set { key: &'static str, value: String },
    /// Show a native folder picker for this path setting.
    Browse { key: &'static str },
    CopyText(String),
    OpenConfigFile,
    /// The update notice in the status bar was clicked; see [`View::set_update`].
    Update,
    /// The open dialog wants a native folder picker; answer through [`View::dialog_mut`].
    DialogBrowse,
    /// The dialog was confirmed or dismissed; collect it with [`View::take_dialog`].
    DialogConfirm,
    DialogCancel,
    /// Show the torrent context menu at this point (logical pixels).
    ContextMenu { x: f32, y: f32 },
    /// The open panel wants a native folder picker; answer with [`View::panel_folder`].
    PanelBrowse,
    /// The open panel wants a native `.torrent` picker; answer with [`View::panel_torrent`].
    PickTorrent,
}

/// A torrent's category and tags, which the engine does not know about.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Labels {
    pub category: String,
    pub tags: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filter {
    All,
    Downloading,
    Seeding,
    Completed,
    Paused,
    Active,
    Error,
}

const FILTERS: [(Filter, &str, char); 7] = [
    (Filter::All, "All", icon::LIST),
    (Filter::Downloading, "Downloading", icon::DOWNLOAD),
    (Filter::Seeding, "Seeding", icon::UPLOAD),
    (Filter::Completed, "Completed", icon::CHECK),
    (Filter::Paused, "Paused", icon::PAUSE),
    (Filter::Active, "Active", icon::BOLT),
    (Filter::Error, "Errored", icon::ERROR),
];

impl Filter {
    fn matches(self, t: &TorrentStatus) -> bool {
        match self {
            Filter::All => true,
            Filter::Downloading => {
                matches!(t.state, TorrentState::Downloading | TorrentState::Metadata | TorrentState::Checking)
            }
            Filter::Seeding => t.state == TorrentState::Seeding,
            Filter::Completed => t.total_size > 0 && t.completed == t.total_size,
            Filter::Paused => t.state == TorrentState::Paused,
            Filter::Active => t.down_rate > 0 || t.up_rate > 0,
            Filter::Error => t.state == TorrentState::Error,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MouseButton {
    Left,
    Right,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    SelectAll,
    Escape,
    Enter,
    Backspace,
    Tab,
    Left,
    Right,
    Delete,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ColId {
    Num,
    Name,
    Size,
    Progress,
    Status,
    Category,
    Tags,
    Peers,
    Down,
    Up,
    Eta,
    Ratio,
    Added,
    Completed,
    Tracker,
    Uploaded,
    Remaining,
    SeedTime,
    DownLimit,
    UpLimit,
    Activity,
    SavePath,
    Hash,
}

struct Col {
    id: ColId,
    /// What it is called in `interface.columns`.
    key: &'static str,
    title: &'static str,
    /// Logical width; 0 means "take the remaining space".
    width: f32,
    align: Align,
}

const COLS: [Col; 23] = [
    Col { id: ColId::Num, key: "num", title: "#", width: 46.0, align: Align::Right },
    Col { id: ColId::Name, key: "name", title: "Name", width: 0.0, align: Align::Left },
    Col { id: ColId::Size, key: "size", title: "Size", width: 80.0, align: Align::Right },
    Col { id: ColId::Progress, key: "progress", title: "Progress", width: 138.0, align: Align::Left },
    Col { id: ColId::Status, key: "status", title: "Status", width: 134.0, align: Align::Left },
    Col { id: ColId::Category, key: "category", title: "Category", width: 100.0, align: Align::Left },
    Col { id: ColId::Tags, key: "tags", title: "Tags", width: 106.0, align: Align::Left },
    Col { id: ColId::Peers, key: "peers", title: "Peers", width: 72.0, align: Align::Right },
    Col { id: ColId::Down, key: "down", title: "Down", width: 90.0, align: Align::Right },
    Col { id: ColId::Up, key: "up", title: "Up", width: 90.0, align: Align::Right },
    Col { id: ColId::Eta, key: "eta", title: "ETA", width: 78.0, align: Align::Right },
    Col { id: ColId::Ratio, key: "ratio", title: "Ratio", width: 58.0, align: Align::Right },
    Col { id: ColId::Added, key: "added", title: "Added on", width: 136.0, align: Align::Left },
    Col { id: ColId::Completed, key: "completed", title: "Completed on", width: 136.0, align: Align::Left },
    Col { id: ColId::Tracker, key: "tracker", title: "Tracker", width: 150.0, align: Align::Left },
    Col { id: ColId::Uploaded, key: "uploaded", title: "Uploaded", width: 86.0, align: Align::Right },
    Col { id: ColId::Remaining, key: "remaining", title: "Remaining", width: 90.0, align: Align::Right },
    Col { id: ColId::SeedTime, key: "seeding", title: "Seeding time", width: 104.0, align: Align::Right },
    Col { id: ColId::DownLimit, key: "down_limit", title: "Down limit", width: 92.0, align: Align::Right },
    Col { id: ColId::UpLimit, key: "up_limit", title: "Up limit", width: 88.0, align: Align::Right },
    Col { id: ColId::Activity, key: "activity", title: "Last activity", width: 110.0, align: Align::Right },
    Col { id: ColId::SavePath, key: "save_path", title: "Save path", width: 200.0, align: Align::Left },
    Col { id: ColId::Hash, key: "hash", title: "Info hash", width: 150.0, align: Align::Left },
];
const COL_NAME: usize = 1;
const MIN_NAME_W: f32 = 220.0;
/// Columns given up, in this order, when the window is too narrow.
const HIDE_ORDER: [ColId; 21] = [
    ColId::Hash,
    ColId::SavePath,
    ColId::UpLimit,
    ColId::DownLimit,
    ColId::Activity,
    ColId::SeedTime,
    ColId::Remaining,
    ColId::Uploaded,
    ColId::Tracker,
    ColId::Completed,
    ColId::Tags,
    ColId::Ratio,
    ColId::Num,
    ColId::Peers,
    ColId::Eta,
    ColId::Category,
    ColId::Added,
    ColId::Size,
    ColId::Up,
    ColId::Status,
    ColId::Down,
];

/// The menu that chooses the columns: one line for each but the name, and
/// one that puts the usual ones back.
const MENU_ROW: f32 = 28.0;
const MENU_W: f32 = 196.0;
const MENU_PAD: f32 = 6.0;
const MENU_ITEMS: usize = COLS.len();
const MENU_RESET: usize = MENU_ITEMS - 1;

/// Which columns a setting of `interface.columns` asks for. The name always shows.
fn shown_columns(list: &str) -> [bool; COLS.len()] {
    let keys: Vec<&str> = list.split(',').map(str::trim).collect();
    std::array::from_fn(|i| i == COL_NAME || keys.contains(&COLS[i].key))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tool {
    AddTorrent,
    AddMagnet,
    Resume,
    Pause,
    Remove,
    Details,
    QueueTop,
    QueueBottom,
    Feeds,
    Labels,
    Settings,
}

struct ToolSpec {
    tool: Tool,
    icon: char,
    label: &'static str,
    /// Width with the label showing.
    width: f32,
    /// Only meaningful with a selection.
    per_torrent: bool,
    /// Extra space before the button (visual grouping).
    gap: f32,
}

/// Left side of the toolbar, in order.
const TOOLS: [ToolSpec; 8] = [
    ToolSpec { tool: Tool::AddTorrent, icon: icon::ADD, label: "Add torrent", width: 124.0, per_torrent: false, gap: 12.0 },
    ToolSpec { tool: Tool::AddMagnet, icon: icon::LINK, label: "Add magnet", width: 122.0, per_torrent: false, gap: 8.0 },
    ToolSpec { tool: Tool::Resume, icon: icon::PLAY, label: "Resume", width: 98.0, per_torrent: true, gap: 24.0 },
    ToolSpec { tool: Tool::Pause, icon: icon::PAUSE, label: "Pause", width: 90.0, per_torrent: true, gap: 8.0 },
    ToolSpec { tool: Tool::Remove, icon: icon::DELETE, label: "Remove", width: 100.0, per_torrent: true, gap: 8.0 },
    ToolSpec { tool: Tool::Details, icon: icon::INFO, label: "Details", width: 96.0, per_torrent: true, gap: 24.0 },
    ToolSpec { tool: Tool::QueueTop, icon: icon::TOP, label: "", width: 34.0, per_torrent: true, gap: 8.0 },
    ToolSpec { tool: Tool::QueueBottom, icon: icon::BOTTOM, label: "", width: 34.0, per_torrent: true, gap: 4.0 },
];
/// Right side of the toolbar, from the left.
const TOOLS_RIGHT: [ToolSpec; 3] = [
    ToolSpec { tool: Tool::Feeds, icon: icon::FEED, label: "RSS", width: 74.0, per_torrent: false, gap: 8.0 },
    ToolSpec { tool: Tool::Labels, icon: icon::TAG, label: "Labels", width: 92.0, per_torrent: false, gap: 8.0 },
    ToolSpec { tool: Tool::Settings, icon: icon::SETTINGS, label: "", width: 34.0, per_torrent: false, gap: 8.0 },
];
const ICON_ONLY_W: f32 = 34.0;

/// One line of the sidebar.
#[derive(Clone, PartialEq, Debug)]
enum Side {
    Heading(&'static str),
    Status(usize),
    /// A category; the empty name stands for torrents without one.
    Category(String),
    Tag(String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    None,
    Tool(Tool),
    Search,
    /// Index into [`View::side_rows`].
    Side(usize),
    Header(usize),
    /// A line of the column menu, or the menu's own surface.
    Menu(Option<usize>),
    AltLimits,
    Update,
    /// Index into the filtered, sorted order.
    Row(usize),
    List,
    /// The details pane under the list.
    Pane(PaneHit),
}

pub struct View {
    pub theme: Theme,
    width: f32,
    height: f32,
    data: Vec<TorrentStatus>,
    /// Indices into `data` after filtering and sorting.
    order: Vec<usize>,
    filter: Filter,
    /// Only torrents in this category ("" for those without one).
    category: Option<String>,
    /// Only torrents with this tag.
    tag: Option<String>,
    /// Only torrents whose name contains this, whatever the case.
    search: TextEdit,
    /// Where the renderer last drew the caret of the field being edited.
    caret: Option<Rect>,
    search_focus: bool,
    labels: HashMap<InfoHash, Labels>,
    categories: Vec<String>,
    tags: Vec<String>,
    side_scroll: f32,
    /// Column and whether descending; `None` keeps the order torrents were added in.
    sort: Option<(usize, bool)>,
    /// The columns asked for; some may still be left out for lack of room.
    shown: [bool; COLS.len()],
    /// Where the menu that chooses them was opened, while it is open.
    col_menu: Option<(f32, f32)>,
    selected: HashSet<InfoHash>,
    /// Where shift-click ranges and arrow keys start from.
    anchor: Option<InfoHash>,
    scroll: f32,
    mouse: Option<(f32, f32)>,
    pressed: Hit,
    dht_nodes: Option<usize>,
    port: u16,
    config: Config,
    /// The settings page, while it is open.
    page: Option<SettingsPage>,
    /// A modal dialog over everything else.
    dialog: Option<AddDialog>,
    /// A panel over the list: details, labels, feeds.
    panel: Option<Panel>,
    /// The details of the one selected torrent, under the list.
    pane: Pane,
    /// What the panels have asked for; see [`View::take_requests`].
    outbox: Vec<Request>,
    /// A short notification: the text, whether it is good news, and how long it stays.
    toast: Option<(String, bool, u8)>,
    ticks: u32,
    /// Shown on the settings page: how to register Ferrite with an MCP client.
    pub agent_command: String,
    pub config_path: String,
    /// The update notice in the status bar: its text, and whether a click does something.
    update: Option<(String, bool)>,
}

impl View {
    pub fn new(theme: Theme) -> View {
        View {
            theme,
            width: 1100.0,
            height: 680.0,
            data: Vec::new(),
            order: Vec::new(),
            filter: Filter::All,
            category: None,
            tag: None,
            search: TextEdit::default(),
            caret: None,
            search_focus: false,
            labels: HashMap::new(),
            categories: Vec::new(),
            tags: Vec::new(),
            side_scroll: 0.0,
            sort: None,
            shown: shown_columns(&Config::default().interface.columns),
            col_menu: None,
            selected: HashSet::new(),
            anchor: None,
            scroll: 0.0,
            mouse: None,
            pressed: Hit::None,
            dht_nodes: None,
            port: 0,
            config: Config::default(),
            page: None,
            dialog: None,
            panel: None,
            pane: Pane::default(),
            outbox: Vec::new(),
            toast: None,
            ticks: 0,
            agent_command: String::new(),
            config_path: String::new(),
            update: None,
        }
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        self.width = width;
        self.height = height;
        self.clamp_scroll();
        let area = self.page_area();
        if let Some(p) = &mut self.page {
            p.clamp_scroll(area);
        }
    }

    /// Feed a fresh snapshot from the engine. Returns false when nothing
    /// changed, so an idle window does not repaint.
    pub fn set_data(&mut self, data: Vec<TorrentStatus>, dht_nodes: Option<usize>, port: u16) -> bool {
        if self.data == data && self.dht_nodes == dht_nodes && self.port == port {
            return false;
        }
        let alive: HashSet<InfoHash> = data.iter().map(|t| t.info_hash).collect();
        self.selected.retain(|h| alive.contains(h));
        self.data = data;
        self.dht_nodes = dht_nodes;
        self.port = port;
        self.rebuild_order();
        true
    }

    /// Each torrent's category and tags, and every category and tag there
    /// is. Returns false when nothing changed.
    pub fn set_labels(&mut self, labels: HashMap<InfoHash, Labels>, categories: Vec<String>, tags: Vec<String>) -> bool {
        if self.labels == labels && self.categories == categories && self.tags == tags {
            return false;
        }
        self.labels = labels;
        self.categories = categories;
        self.tags = tags;
        // A filter on something that no longer exists would hide everything.
        if self.category.as_ref().is_some_and(|c| !c.is_empty() && !self.categories.contains(c)) {
            self.category = None;
        }
        if self.tag.as_ref().is_some_and(|t| !self.tags.contains(t)) {
            self.tag = None;
        }
        self.side_scroll = self.side_scroll.min(self.side_max_scroll());
        self.rebuild_order();
        true
    }

    fn label(&self, hash: &InfoHash) -> Option<&Labels> {
        self.labels.get(hash)
    }

    /// Selected torrents, in display order.
    pub fn selected(&self) -> Vec<InfoHash> {
        self.order
            .iter()
            .map(|&i| self.data[i].info_hash)
            .filter(|h| self.selected.contains(h))
            .collect()
    }

    pub fn status(&self, hash: &InfoHash) -> Option<&TorrentStatus> {
        self.data.iter().find(|t| &t.info_hash == hash)
    }

    // ---- settings ------------------------------------------------------

    /// The configuration to show on the settings page.
    pub fn set_config(&mut self, config: Config) -> bool {
        let mut changed = self.config != config;
        self.shown = shown_columns(&config.interface.columns);
        if let Some(p) = &mut self.page {
            changed |= p.set_config(config.clone());
        }
        if !self.pane.dragging() {
            self.pane.open = config.interface.details_pane;
            self.pane.height = config.interface.details_height as f32;
        }
        self.config = config;
        changed
    }

    /// A value from [`Action::Set`] was refused.
    pub fn setting_rejected(&mut self, key: &str, message: String) {
        if let Some(p) = &mut self.page {
            p.show_error(key, message);
        }
    }

    /// Show a modal dialog; all input goes to it until it is taken away.
    pub fn open_dialog(&mut self, dialog: AddDialog) {
        self.dialog = Some(dialog);
    }

    pub fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub fn dialog_mut(&mut self) -> Option<&mut AddDialog> {
        self.dialog.as_mut()
    }

    /// Close the dialog and hand it over with the user's choices.
    pub fn take_dialog(&mut self) -> Option<AddDialog> {
        self.dialog.take()
    }

    fn dialog_action(action: DialogAction) -> Action {
        match action {
            DialogAction::None => Action::None,
            DialogAction::Redraw => Action::Redraw,
            DialogAction::Cancel => Action::DialogCancel,
            DialogAction::Browse => Action::DialogBrowse,
            DialogAction::Confirm => Action::DialogConfirm,
        }
    }

    pub fn open_settings(&mut self) {
        let mut page = SettingsPage::new(self.config.clone());
        page.agent_command = self.agent_command.clone();
        page.config_path = self.config_path.clone();
        self.page = Some(page);
    }

    pub fn settings_open(&self) -> bool {
        self.page.is_some()
    }

    /// Whether typed characters belong to a text field right now.
    pub fn wants_text(&self) -> bool {
        if let Some(d) = &self.dialog {
            return d.editing();
        }
        if let Some(p) = &self.panel {
            return p.sheet().editing();
        }
        match &self.page {
            Some(p) => p.editing(),
            None => self.search_focus,
        }
    }

    /// Typed or pasted text. Returns true if the view needs repainting.
    pub fn text_input(&mut self, text: &str) -> bool {
        if let Some(d) = &mut self.dialog {
            return d.text_input(text);
        }
        if let Some(p) = &mut self.panel {
            return p.sheet_mut().text_input(text);
        }
        if let Some(p) = &mut self.page {
            return p.text_input(text);
        }
        if !self.search_focus {
            return false;
        }
        let changed = self.search.insert(text, 200);
        self.edit_changed();
        changed
    }

    // ---- the text field being edited --------------------------------------

    /// The text being edited, whichever field it is in.
    fn active_edit(&mut self) -> Option<&mut TextEdit> {
        if let Some(d) = &mut self.dialog {
            return d.edit_mut();
        }
        if let Some(p) = &mut self.panel {
            return p.sheet_mut().edit_mut();
        }
        match &mut self.page {
            Some(p) => p.edit_mut(),
            None => self.search_focus.then_some(&mut self.search),
        }
    }

    /// The text being edited may have changed: let its owner catch up.
    fn edit_changed(&mut self) {
        if let Some(d) = &mut self.dialog {
            d.sync();
        } else if self.panel.is_none() && self.page.is_none() && self.search_focus {
            self.scroll = 0.0;
            self.rebuild_order();
        } else if let Some(p) = self.page.as_mut().filter(|_| self.panel.is_none()) {
            p.sync();
        }
    }

    /// The selected text of the field being edited, for Copy.
    pub fn selected_text(&self) -> Option<String> {
        let edit = if let Some(d) = &self.dialog {
            d.edit()
        } else if let Some(p) = &self.panel {
            p.sheet().edit()
        } else if let Some(p) = &self.page {
            p.edit()
        } else {
            self.search_focus.then_some(&self.search)
        };
        edit.and_then(|e| e.selection()).map(str::to_string)
    }

    /// Take the selected text out of the field being edited, for Cut.
    pub fn cut_text(&mut self) -> Option<String> {
        let cut = self.active_edit()?.cut();
        self.edit_changed();
        cut
    }

    /// What the renderer found while drawing the field being edited (see
    /// `Canvas::edited`). Returns true if the view needs repainting: the
    /// pointer was put somewhere in the text and the caret has moved there.
    pub fn edited(&mut self, edited: Option<Edited>) -> bool {
        self.caret = edited.map(|e| e.caret);
        let Some((at, from)) = edited.and_then(|e| Some((e.hit?, e.anchor_hit))) else { return false };
        self.active_edit().is_some_and(|e| e.hit(at, from))
    }

    /// Where the caret of the field being edited is, in logical pixels,
    /// once it has been drawn: where an input method puts its window.
    pub fn caret(&self) -> Option<Rect> {
        self.caret.filter(|_| self.wants_text())
    }

    // ---- panels ----------------------------------------------------------

    fn open_panel(&mut self, panel: Panel) {
        self.outbox.extend(panel.loads());
        self.panel = Some(panel);
        self.search_focus = false;
    }

    /// Show the details of the first selected torrent. False without a selection.
    pub fn open_details(&mut self) -> bool {
        let Some(hash) = self.selected().into_iter().next() else { return false };
        let name = self.status(&hash).map(|t| t.name.clone()).unwrap_or_default();
        self.open_panel(Panel::details(ferrite_engine::hex(&hash), name));
        true
    }

    pub fn open_labels(&mut self) {
        self.open_panel(Panel::labels());
    }

    pub fn open_feeds(&mut self) {
        self.open_panel(Panel::feeds());
    }

    pub fn panel_open(&self) -> bool {
        self.panel.is_some()
    }

    /// Put the caret in the search field, if the list is showing.
    pub fn focus_search(&mut self) -> bool {
        if self.dialog.is_some() || self.panel.is_some() {
            return false;
        }
        // On the settings page it is the settings that are searched.
        if let Some(p) = &mut self.page {
            return p.focus_search();
        }
        self.search_focus = self.search_rect().w > 0.0;
        self.search_focus
    }

    /// What the panels want from the control API since the last call. The
    /// shell runs each request, in order, and answers with [`View::response`].
    /// Call this after every input event and every [`View::tick`].
    pub fn take_requests(&mut self) -> Vec<Request> {
        self.follow_selection();
        std::mem::take(&mut self.outbox)
    }

    /// The torrent the details pane is about: the only one selected.
    fn pane_torrent(&self) -> Option<&TorrentStatus> {
        if self.selected.len() != 1 || self.page.is_some() {
            return None;
        }
        self.selected.iter().next().and_then(|h| self.status(h))
    }

    /// Point the details pane at what is selected now.
    fn follow_selection(&mut self) {
        let hash = self.pane_torrent().map(|t| ferrite_engine::hex(&t.info_hash)).unwrap_or_default();
        if self.pane.show(&hash) && !hash.is_empty() {
            self.outbox.extend(self.pane.loads());
            // The pane took room from the list: keep the selected row in sight.
            if let Some(i) = self.anchor.and_then(|a| self.position_of(&a)).filter(|&i| self.selected.contains(&self.row_hash(i))) {
                self.scroll_into_view(i);
            }
        }
    }

    /// The answer to a request from [`View::take_requests`].
    pub fn response(&mut self, tag: Tag, result: Result<Value, String>) {
        let reload = |v: &mut View| {
            if let Some(p) = &v.panel {
                v.outbox.extend(p.loads());
            }
        };
        match (tag, result) {
            (Tag::Pane { what, hash }, result) => {
                self.pane.response(what, &hash, result);
            }
            (Tag::Done { toast, close }, Ok(_)) => {
                if let Some(text) = toast {
                    self.toast(text, true);
                }
                if close {
                    self.panel = None;
                } else {
                    reload(self);
                }
                if self.panel.is_none() {
                    self.outbox.extend(self.pane.loads());
                }
            }
            (Tag::Found, Ok(found)) => self.panel = Some(Panel::found(&found)),
            (Tag::Done { .. } | Tag::Found, Err(e)) => {
                self.toast(e, false);
                if let Some(p) = &mut self.panel {
                    p.idle();
                }
                reload(self);
            }
            (tag, Ok(value)) => {
                if let Some(p) = &mut self.panel {
                    p.response(&tag, &value);
                }
            }
            // Not known until the metadata has been fetched.
            (Tag::Files, Err(_)) => {}
            (_, Err(e)) => {
                self.toast(e, false);
                self.panel = None;
            }
        }
    }

    /// The folder picked after [`Action::PanelBrowse`].
    pub fn panel_folder(&mut self, dir: String) {
        if let Some(p) = &mut self.panel {
            p.folder_picked(dir);
        }
    }

    /// The `.torrent` picked after [`Action::PickTorrent`].
    pub fn panel_torrent(&mut self, path: String) {
        if let Some(p) = &mut self.panel {
            p.torrent_picked(path, &mut self.outbox);
        }
    }

    /// Tell the user something in passing; it goes away by itself.
    pub fn toast(&mut self, text: impl Into<String>, ok: bool) {
        self.toast = Some((text.into(), ok, TOAST_TICKS));
    }

    /// Call about twice a second. Returns true if the view needs repainting.
    pub fn tick(&mut self) -> bool {
        self.ticks = self.ticks.wrapping_add(1);
        // An open details panel follows the torrent it is about.
        if self.ticks % 2 == 0 {
            if let Some(p) = self.panel.as_ref().filter(|p| p.torrent().is_some()) {
                self.outbox.extend(p.loads());
            } else if self.panel.is_none() && self.pane_rect().is_some() {
                // So does the pane under the list.
                self.outbox.extend(self.pane.loads());
            }
        }
        match &mut self.toast {
            Some((_, _, left)) if *left > 1 => {
                *left -= 1;
                false
            }
            Some(_) => {
                self.toast = None;
                true
            }
            None => false,
        }
    }

    fn panel_event(&mut self, ev: SheetEvent) -> Action {
        let Some(p) = &mut self.panel else { return Action::None };
        match p.event(ev, &mut self.outbox) {
            PanelEvent::None => Action::None,
            PanelEvent::Redraw => Action::Redraw,
            PanelEvent::Close => {
                self.panel = None;
                Action::Redraw
            }
            PanelEvent::Copy(text) => {
                self.toast("Copied", true);
                Action::CopyText(text)
            }
            PanelEvent::BrowseFolder => Action::PanelBrowse,
            PanelEvent::PickTorrent => Action::PickTorrent,
            PanelEvent::Toast(text) => {
                self.toast(text, false);
                Action::Redraw
            }
        }
    }

    fn page_area(&self) -> Rect {
        let top = TOOLBAR_H;
        Rect::new(SIDEBAR_W, top, (self.width - SIDEBAR_W).max(0.0), (self.height - top - STATUS_H).max(0.0))
    }

    fn page_action(&mut self, action: PageAction) -> Action {
        match action {
            PageAction::None => Action::None,
            PageAction::Redraw => Action::Redraw,
            PageAction::Close => {
                self.page = None;
                Action::Redraw
            }
            PageAction::Set { key, value } => Action::Set { key, value },
            PageAction::Browse { key } => Action::Browse { key },
            PageAction::CopyText(text) => Action::CopyText(text),
            PageAction::OpenConfigFile => Action::OpenConfigFile,
        }
    }


    // ---- layout ----------------------------------------------------------

    fn toolbar(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width, TOOLBAR_H)
    }
    fn sidebar(&self) -> Rect {
        Rect::new(0.0, TOOLBAR_H, SIDEBAR_W, (self.height - TOOLBAR_H - STATUS_H).max(0.0))
    }
    fn header(&self) -> Rect {
        Rect::new(SIDEBAR_W, TOOLBAR_H, (self.width - SIDEBAR_W).max(0.0), HEADER_H)
    }
    /// The torrent rows and the details pane share this.
    fn list_area(&self) -> Rect {
        let top = TOOLBAR_H + HEADER_H;
        Rect::new(SIDEBAR_W, top, (self.width - SIDEBAR_W).max(0.0), (self.height - top - STATUS_H).max(0.0))
    }
    fn list(&self) -> Rect {
        let area = self.list_area();
        let pane = self.pane_rect().map_or(0.0, |p| p.h);
        Rect::new(area.x, area.y, area.w, area.h - pane)
    }
    /// Where the details pane is, when it shows.
    fn pane_rect(&self) -> Option<Rect> {
        self.pane_torrent()?;
        let area = self.list_area();
        let h = self.pane.shown_height(area.h);
        (h > 0.0).then(|| Rect::new(area.x, area.bottom() - h, area.w, h))
    }
    fn status_bar(&self) -> Rect {
        Rect::new(0.0, self.height - STATUS_H, self.width, STATUS_H)
    }

    /// (x, width) of each column. Hidden columns have zero width.
    fn columns(&self) -> [(f32, f32); COLS.len()] {
        let list = self.list();
        let mut widths: [f32; COLS.len()] = std::array::from_fn(|i| if self.shown[i] { COLS[i].width } else { 0.0 });
        let name_w = |widths: &[f32; COLS.len()]| list.w - widths.iter().sum::<f32>() - 10.0;
        for id in HIDE_ORDER {
            if name_w(&widths) >= MIN_NAME_W {
                break;
            }
            if let Some(c) = COLS.iter().position(|c| c.id == id) {
                widths[c] = 0.0;
            }
        }
        let name = name_w(&widths).max(60.0);
        let mut x = list.x;
        std::array::from_fn(|i| {
            let w = if i == COL_NAME { name } else { widths[i] };
            let col = (x, w);
            x += w;
            col
        })
    }

    /// The column menu and its lines, while it is open over the list.
    fn menu_layout(&self) -> Option<(Rect, Vec<Rect>)> {
        let (x, y) = self.col_menu?;
        if self.page.is_some() || self.dialog.is_some() || self.panel.is_some() {
            return None;
        }
        // As many lines under each other as the window has room for.
        let fit = ((self.height - 16.0 - 2.0 * MENU_PAD) / MENU_ROW).floor().max(1.0) as usize;
        let across = MENU_ITEMS.div_ceil(fit.min(MENU_ITEMS));
        let down = MENU_ITEMS.div_ceil(across);
        let (w, h) = (across as f32 * MENU_W + 2.0 * MENU_PAD, down as f32 * MENU_ROW + 2.0 * MENU_PAD);
        let x = x.min(self.width - w - 8.0).max(8.0);
        let y = y.min(self.height - h - 8.0).max(8.0);
        let lines = (0..MENU_ITEMS)
            .map(|k| Rect::new(x + MENU_PAD + (k / down) as f32 * MENU_W, y + MENU_PAD + (k % down) as f32 * MENU_ROW, MENU_W, MENU_ROW))
            .collect();
        Some((Rect::new(x, y, w, h), lines))
    }

    /// The column a line of the menu stands for.
    fn menu_column(k: usize) -> usize {
        if k >= COL_NAME { k + 1 } else { k }
    }

    /// A line of the menu was chosen: show or hide its column.
    fn menu_pick(&mut self, k: usize) -> Action {
        let value = if k == MENU_RESET {
            Config::default().interface.columns
        } else {
            let c = Self::menu_column(k);
            self.shown[c] = !self.shown[c];
            let keys: Vec<&str> = COLS.iter().enumerate().filter(|(i, _)| self.shown[*i]).map(|(_, c)| c.key).collect();
            keys.join(",")
        };
        self.shown = shown_columns(&value);
        self.config.interface.columns = value.clone();
        // Sorting by a column that is gone could not be undone.
        if self.sort.is_some_and(|(c, _)| !self.shown[c]) {
            self.sort = None;
            self.rebuild_order();
        }
        Action::Set { key: "interface.columns", value }
    }

    /// The toolbar buttons: each with its rectangle and whether its label
    /// shows. Labels go first when the window gets narrow.
    fn tools(&self) -> Vec<(&'static ToolSpec, Rect, bool)> {
        let wide = |spec: &ToolSpec, level: u8| match (level, spec.tool) {
            (0, _) => true,
            (1, Tool::AddTorrent | Tool::AddMagnet) => true,
            _ => false,
        };
        let width = |spec: &ToolSpec, level: u8| if wide(spec, level) && !spec.label.is_empty() { spec.width } else { ICON_ONLY_W };
        // Room for the search field between the two groups as well.
        let total = |level: u8| TOOLS.iter().chain(&TOOLS_RIGHT).map(|s| s.gap + width(s, level)).sum::<f32>() + 12.0 + 180.0;
        let level = (0..3u8).find(|&l| total(l) <= self.width).unwrap_or(2);
        let mut out = Vec::with_capacity(TOOLS.len() + TOOLS_RIGHT.len());
        let mut x = 0.0;
        for spec in &TOOLS {
            x += spec.gap;
            let w = width(spec, level);
            out.push((spec, Rect::new(x, 10.0, w, TOOLBAR_H - 20.0), w > ICON_ONLY_W));
            x += w;
        }
        let right: f32 = TOOLS_RIGHT.iter().map(|s| s.gap + width(s, level)).sum();
        let mut x = self.width - 12.0 - right;
        for spec in &TOOLS_RIGHT {
            x += spec.gap;
            let w = width(spec, level);
            out.push((spec, Rect::new(x, 10.0, w, TOOLBAR_H - 20.0), w > ICON_ONLY_W));
            x += w;
        }
        out
    }

    #[cfg(test)]
    fn tool_rect(&self, tool: Tool) -> Rect {
        self.tools().into_iter().find(|(s, _, _)| s.tool == tool).map(|(_, r, _)| r).unwrap_or_default()
    }

    /// The search field sits between the two groups of buttons.
    fn search_rect(&self) -> Rect {
        let tools = self.tools();
        let left = tools[TOOLS.len() - 1].1.right() + 20.0;
        let right = tools[TOOLS.len()].1.x - 12.0;
        let w = (right - left).min(280.0);
        if w < 120.0 { Rect::default() } else { Rect::new(right - w, 10.0, w, TOOLBAR_H - 20.0) }
    }

    /// The lines of the sidebar: status filters, then categories and tags.
    fn side_rows(&self) -> Vec<Side> {
        let mut rows = vec![Side::Heading("STATUS")];
        rows.extend((0..FILTERS.len()).map(Side::Status));
        if !self.categories.is_empty() {
            rows.push(Side::Heading("CATEGORIES"));
            rows.extend(self.categories.iter().cloned().map(Side::Category));
            rows.push(Side::Category(String::new()));
        }
        if !self.tags.is_empty() {
            rows.push(Side::Heading("TAGS"));
            rows.extend(self.tags.iter().cloned().map(Side::Tag));
        }
        rows
    }

    /// Where each sidebar line is, scrolled.
    fn side_rects(&self, rows: &[Side]) -> Vec<Rect> {
        let s = self.sidebar();
        let mut y = s.y - self.side_scroll;
        rows.iter()
            .map(|row| {
                let heading = matches!(row, Side::Heading(_));
                let r = if heading { Rect::new(s.x + 8.0, y + 12.0, s.w - 16.0, 20.0) } else { Rect::new(s.x + 8.0, y, s.w - 16.0, 32.0) };
                y += if heading { 40.0 } else { 34.0 };
                r
            })
            .collect()
    }

    fn side_max_scroll(&self) -> f32 {
        let content: f32 = self.side_rows().iter().map(|r| if matches!(r, Side::Heading(_)) { 40.0 } else { 34.0 }).sum();
        (content + 8.0 - self.sidebar().h).max(0.0)
    }

    fn alt_rect(&self) -> Rect {
        let bar = self.status_bar();
        if bar.w < 700.0 { Rect::default() } else { Rect::new(bar.right() - 236.0 - 16.0 - 158.0, bar.y + 4.0, 158.0, bar.h - 8.0) }
    }

    /// Show, change or remove the update notice. `clickable` is false while
    /// there is nothing for the user to do (an install in progress).
    pub fn set_update(&mut self, notice: Option<(String, bool)>) -> bool {
        let changed = self.update != notice;
        self.update = notice;
        changed
    }

    fn update_rect(&self) -> Rect {
        let (bar, alt) = (self.status_bar(), self.alt_rect());
        match &self.update {
            Some((text, _)) if alt.w > 0.0 => {
                let w = text.chars().count() as f32 * 6.6 + 28.0;
                Rect::new(alt.x - 12.0 - w, bar.y + 4.0, w, bar.h - 8.0)
            }
            _ => Rect::default(),
        }
    }

    fn row_rect(&self, i: usize) -> Rect {
        let l = self.list();
        Rect::new(l.x, l.y + i as f32 * ROW_H - self.scroll, l.w, ROW_H)
    }

    fn max_scroll(&self) -> f32 {
        (self.order.len() as f32 * ROW_H - self.list().h).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
    }

    fn hit(&self, x: f32, y: f32) -> Hit {
        if let Some((menu, lines)) = self.menu_layout().filter(|(menu, _)| menu.contains(x, y)) {
            let _ = menu;
            return Hit::Menu(lines.iter().position(|r| r.contains(x, y)));
        }
        if self.toolbar().contains(x, y) {
            if self.search_rect().contains(x, y) {
                return Hit::Search;
            }
            return self.tools().into_iter().find(|(_, r, _)| r.contains(x, y)).map_or(Hit::None, |(s, _, _)| Hit::Tool(s.tool));
        }
        if self.sidebar().contains(x, y) {
            let rows = self.side_rows();
            let rects = self.side_rects(&rows);
            return (0..rows.len())
                .find(|&i| !matches!(rows[i], Side::Heading(_)) && rects[i].contains(x, y))
                .map_or(Hit::None, Hit::Side);
        }
        if self.status_bar().contains(x, y) {
            if self.update_rect().contains(x, y) && self.update.as_ref().is_some_and(|u| u.1) {
                return Hit::Update;
            }
            return if self.alt_rect().contains(x, y) { Hit::AltLimits } else { Hit::None };
        }
        if self.header().contains(x, y) {
            return self.columns().iter().position(|&(cx, w)| w > 0.0 && x >= cx && x < cx + w).map_or(Hit::None, Hit::Header);
        }
        if let Some(pane) = self.pane_rect().filter(|p| p.contains(x, y)) {
            return Hit::Pane(self.pane.hit(pane, x, y));
        }
        let list = self.list();
        if list.contains(x, y) {
            let i = ((y - list.y + self.scroll) / ROW_H) as usize;
            return if i < self.order.len() { Hit::Row(i) } else { Hit::List };
        }
        Hit::None
    }

    // ---- ordering --------------------------------------------------------

    fn in_category(&self, t: &TorrentStatus, category: &str) -> bool {
        self.label(&t.info_hash).map_or("", |l| l.category.as_str()) == category
    }

    fn has_tag(&self, t: &TorrentStatus, tag: &str) -> bool {
        self.label(&t.info_hash).is_some_and(|l| l.tags.iter().any(|x| x == tag))
    }

    fn ratio(t: &TorrentStatus) -> f64 {
        if t.total_size == 0 { 0.0 } else { t.uploaded as f64 / t.total_size as f64 }
    }

    fn rebuild_order(&mut self) {
        let needle = self.search.text().trim().to_lowercase();
        let mut order: Vec<usize> = (0..self.data.len())
            .filter(|&i| {
                let t = &self.data[i];
                self.filter.matches(t)
                    && self.category.as_ref().is_none_or(|c| self.in_category(t, c))
                    && self.tag.as_ref().is_none_or(|tag| self.has_tag(t, tag))
                    && (needle.is_empty() || t.name.to_lowercase().contains(&needle))
            })
            .collect();
        if let Some((col, desc)) = self.sort {
            let data = &self.data;
            let labels = &self.labels;
            let category = |t: &TorrentStatus| labels.get(&t.info_hash).map(|l| l.category.to_lowercase()).unwrap_or_default();
            let tags = |t: &TorrentStatus| labels.get(&t.info_hash).map(|l| l.tags.join(", ").to_lowercase()).unwrap_or_default();
            order.sort_by(|&ia, &ib| {
                let (a, b) = (&data[ia], &data[ib]);
                let ord = match COLS[col].id {
                    ColId::Num => ia.cmp(&ib),
                    ColId::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    ColId::Size => a.total_size.cmp(&b.total_size),
                    ColId::Progress => a.progress.partial_cmp(&b.progress).unwrap_or(Ordering::Equal),
                    ColId::Status => (a.state as u8).cmp(&(b.state as u8)),
                    ColId::Category => category(a).cmp(&category(b)),
                    ColId::Tags => tags(a).cmp(&tags(b)),
                    ColId::Peers => a.peers.cmp(&b.peers),
                    ColId::Down => a.down_rate.cmp(&b.down_rate),
                    ColId::Up => a.up_rate.cmp(&b.up_rate),
                    ColId::Eta => a.eta.cmp(&b.eta),
                    ColId::Ratio => Self::ratio(a).partial_cmp(&Self::ratio(b)).unwrap_or(Ordering::Equal),
                    ColId::Added => a.added_on.cmp(&b.added_on),
                    ColId::Completed => a.completed_on.cmp(&b.completed_on),
                    ColId::Tracker => tracker_host(&a.tracker).cmp(tracker_host(&b.tracker)),
                    ColId::Uploaded => a.uploaded.cmp(&b.uploaded),
                    ColId::Remaining => (a.total_size - a.completed.min(a.total_size)).cmp(&(b.total_size - b.completed.min(b.total_size))),
                    ColId::SeedTime => a.seed_secs.cmp(&b.seed_secs),
                    ColId::DownLimit => a.down_limit.cmp(&b.down_limit),
                    ColId::UpLimit => a.up_limit.cmp(&b.up_limit),
                    ColId::Activity => a.last_activity.cmp(&b.last_activity),
                    ColId::SavePath => a.save_dir.cmp(&b.save_dir),
                    ColId::Hash => a.info_hash.cmp(&b.info_hash),
                };
                if desc { ord.reverse() } else { ord }
            });
        }
        self.order = order;
        self.clamp_scroll();
    }

    /// The text of one cell. `index` is the torrent's place in the queue.
    fn cell(&self, t: &TorrentStatus, index: usize, id: ColId) -> String {
        match id {
            ColId::Num => (index + 1).to_string(),
            ColId::Name => t.name.clone(),
            ColId::Size if t.total_size == 0 => String::new(),
            ColId::Size => format_size(t.total_size),
            ColId::Progress => format!("{:.1}%", (t.progress * 1000.0).floor() / 10.0),
            ColId::Status => format_state(t),
            ColId::Category => self.label(&t.info_hash).map(|l| l.category.clone()).unwrap_or_default(),
            ColId::Tags => self.label(&t.info_hash).map(|l| l.tags.join(", ")).unwrap_or_default(),
            ColId::Peers if t.peers == 0 => String::new(),
            ColId::Peers => format!("{} ({})", t.peers, t.seeds),
            ColId::Down => format_rate(t.down_rate),
            ColId::Up => format_rate(t.up_rate),
            ColId::Eta => format_eta(t.eta),
            ColId::Ratio if t.uploaded == 0 || t.total_size == 0 => String::new(),
            ColId::Ratio => format!("{:.2}", Self::ratio(t)),
            ColId::Added => format_date(t.added_on),
            ColId::Completed => format_date(t.completed_on),
            ColId::Tracker => tracker_host(&t.tracker).to_string(),
            ColId::Uploaded if t.uploaded == 0 => String::new(),
            ColId::Uploaded => format_size(t.uploaded),
            ColId::Remaining if t.completed >= t.total_size => String::new(),
            ColId::Remaining => format_size(t.total_size - t.completed),
            ColId::SeedTime => format_span(t.seed_secs),
            ColId::DownLimit => format_rate(t.down_limit),
            ColId::UpLimit => format_rate(t.up_limit),
            ColId::Activity => crate::pane::when((t.last_activity > 0).then_some(t.last_activity)),
            ColId::SavePath => t.save_dir.to_string_lossy().into_owned(),
            ColId::Hash => ferrite_engine::hex(&t.info_hash),
        }
    }

    fn row_hash(&self, i: usize) -> InfoHash {
        self.data[self.order[i]].info_hash
    }

    fn position_of(&self, hash: &InfoHash) -> Option<usize> {
        self.order.iter().position(|&i| &self.data[i].info_hash == hash)
    }

    fn select_only(&mut self, i: usize) {
        let h = self.row_hash(i);
        self.selected.clear();
        self.selected.insert(h);
        self.anchor = Some(h);
    }

    fn scroll_into_view(&mut self, i: usize) {
        let top = i as f32 * ROW_H;
        let h = self.list().h;
        if top < self.scroll {
            self.scroll = top;
        } else if top + ROW_H > self.scroll + h {
            self.scroll = top + ROW_H - h;
        }
        self.clamp_scroll();
    }

    // ---- input -----------------------------------------------------------

    /// Returns true if the view needs repainting.
    pub fn mouse_move(&mut self, x: f32, y: f32) -> bool {
        // With the button held in a text field, moving selects.
        let selecting = self.active_edit().is_some_and(|e| e.drag(x));
        if self.page.is_some() || self.dialog.is_some() || self.panel.is_some() {
            self.mouse = Some((x, y));
            return true;
        }
        let before = self.mouse.map(|(x, y)| self.hit(x, y));
        self.mouse = Some((x, y));
        if self.pane.dragging() {
            let area = self.list_area();
            let moved = self.pane.drag_to(y, area.bottom(), area.h);
            self.clamp_scroll();
            return moved;
        }
        selecting || before != Some(self.hit(x, y))
    }

    pub fn mouse_leave(&mut self) -> bool {
        let had = self.mouse.take().is_some();
        self.pressed = Hit::None;
        self.pane.release();
        had
    }

    /// After a press went to whatever is showing: Shift extends the
    /// selection of a text field, a double click selects all of it.
    fn pressed_in_edit(&mut self, mods: Modifiers, double: bool) {
        if let Some(e) = self.active_edit() {
            if double {
                e.select_all();
            } else if mods.shift {
                e.extend_press();
            }
        }
    }

    pub fn mouse_down(&mut self, x: f32, y: f32, button: MouseButton, mods: Modifiers, double: bool) -> Action {
        self.mouse = Some((x, y));
        if self.menu_layout().is_none() {
            self.col_menu = None;
        }
        if let Some(d) = &mut self.dialog {
            if button == MouseButton::Right {
                return Action::None;
            }
            let action = Self::dialog_action(d.mouse_down(self.width, self.height, x, y));
            self.pressed_in_edit(mods, double);
            return action;
        }
        if let Some(p) = &mut self.panel {
            if button == MouseButton::Right {
                return Action::None;
            }
            let ev = p.sheet_mut().mouse_down(self.width, self.height, x, y);
            self.pressed_in_edit(mods, double);
            return self.panel_event(ev);
        }
        let (toolbar, side, area) = (self.toolbar(), self.sidebar(), self.page_area());
        if let Some(p) = &mut self.page {
            if button == MouseButton::Right {
                return Action::None;
            }
            let action = p.mouse_down(toolbar, side, area, x, y);
            self.pressed_in_edit(mods, double);
            return self.page_action(action);
        }
        let hit = self.hit(x, y);
        if self.col_menu.is_some() {
            if matches!(hit, Hit::Menu(_)) {
                self.pressed = if button == MouseButton::Left { hit } else { Hit::None };
                return Action::Redraw;
            }
            // A press anywhere else only puts the menu away, unless it asks
            // for it again somewhere else on the header.
            self.col_menu = None;
            if !(button == MouseButton::Right && self.header().contains(x, y)) {
                self.pressed = Hit::None;
                return Action::Redraw;
            }
        }
        self.search_focus = hit == Hit::Search && button == MouseButton::Left;
        if self.search_focus {
            self.search.press(x, false);
            self.pressed_in_edit(mods, double);
        }
        if button == MouseButton::Right {
            return match hit {
                Hit::Row(i) => {
                    if !self.selected.contains(&self.row_hash(i)) {
                        self.select_only(i);
                    }
                    Action::ContextMenu { x, y }
                }
                _ if self.header().contains(x, y) => {
                    self.col_menu = Some((x, y));
                    Action::Redraw
                }
                _ => Action::None,
            };
        }
        self.pressed = hit;
        match hit {
            Hit::Row(i) => {
                let h = self.row_hash(i);
                if double {
                    self.select_only(i);
                    return Action::Command(Command::OpenFolder);
                }
                let anchor = self.anchor.and_then(|a| self.position_of(&a));
                match (mods.shift, anchor) {
                    (true, Some(a)) => {
                        if !mods.ctrl {
                            self.selected.clear();
                        }
                        for j in a.min(i)..=a.max(i) {
                            let h = self.row_hash(j);
                            self.selected.insert(h);
                        }
                    }
                    _ if mods.ctrl => {
                        if !self.selected.remove(&h) {
                            self.selected.insert(h);
                        }
                        self.anchor = Some(h);
                    }
                    _ => self.select_only(i),
                }
                Action::Redraw
            }
            Hit::List => {
                self.selected.clear();
                Action::Redraw
            }
            Hit::Pane(PaneHit::Grip) => {
                if let Some(pane) = self.pane_rect() {
                    self.pane.grab(pane, y);
                }
                Action::Redraw
            }
            _ => Action::Redraw,
        }
    }

    /// Buttons, filters and headers act on release, like native controls.
    pub fn mouse_up(&mut self, x: f32, y: f32) -> Action {
        if let Some(e) = self.active_edit() {
            e.release();
        }
        if let Some(d) = &mut self.dialog {
            return Self::dialog_action(d.mouse_up(self.width, self.height, x, y));
        }
        if let Some(p) = &mut self.panel {
            let ev = p.sheet_mut().mouse_up(self.width, self.height, x, y);
            return self.panel_event(ev);
        }
        let (toolbar, side, area) = (self.toolbar(), self.sidebar(), self.page_area());
        if let Some(p) = &mut self.page {
            let action = p.mouse_up(toolbar, side, area, x, y);
            return self.page_action(action);
        }
        let pressed = std::mem::replace(&mut self.pressed, Hit::None);
        if self.pane.release() {
            return Action::Set { key: "interface.details_height", value: (self.pane.height as u32).to_string() };
        }
        if pressed != self.hit(x, y) {
            return Action::Redraw;
        }
        match pressed {
            Hit::Tool(tool) if self.tool_enabled(tool) => match tool {
                Tool::AddTorrent => Action::Command(Command::AddTorrent),
                Tool::AddMagnet => Action::Command(Command::AddMagnet),
                Tool::Resume => Action::Command(Command::Resume),
                Tool::Pause => Action::Command(Command::Pause),
                Tool::Remove => Action::Command(Command::Remove),
                Tool::QueueTop => Action::Command(Command::QueueTop),
                Tool::QueueBottom => Action::Command(Command::QueueBottom),
                Tool::Details => {
                    self.open_details();
                    Action::Redraw
                }
                Tool::Feeds => {
                    self.open_feeds();
                    Action::Redraw
                }
                Tool::Labels => {
                    self.open_labels();
                    Action::Redraw
                }
                Tool::Settings => {
                    self.open_settings();
                    Action::Redraw
                }
            },
            Hit::Update => Action::Update,
            Hit::Menu(Some(k)) => self.menu_pick(k),
            Hit::Pane(hit) => match self.pane.click(hit, &mut self.outbox) {
                Clicked::Open(open) => {
                    self.clamp_scroll();
                    Action::Set { key: "interface.details_pane", value: open.to_string() }
                }
                Clicked::Redraw => Action::Redraw,
                Clicked::Nothing => Action::None,
            },
            Hit::AltLimits => {
                Action::Set { key: "speed.use_alt_limits", value: (!self.config.speed.use_alt_limits).to_string() }
            }
            Hit::Side(i) => {
                match self.side_rows().into_iter().nth(i) {
                    Some(Side::Status(f)) => self.filter = FILTERS[f].0,
                    // Clicking the active one again shows everything.
                    Some(Side::Category(c)) => self.category = if self.category.as_ref() == Some(&c) { None } else { Some(c) },
                    Some(Side::Tag(t)) => self.tag = if self.tag.as_ref() == Some(&t) { None } else { Some(t) },
                    _ => {}
                }
                self.scroll = 0.0;
                self.rebuild_order();
                Action::Redraw
            }
            Hit::Header(c) => {
                self.sort = match self.sort {
                    Some((col, false)) if col == c => Some((c, true)),
                    Some((col, true)) if col == c => None,
                    _ => Some((c, false)),
                };
                self.rebuild_order();
                Action::Redraw
            }
            _ => Action::Redraw,
        }
    }

    /// `lines` is positive when scrolling down.
    pub fn wheel(&mut self, lines: f32) -> bool {
        if let Some(d) = &mut self.dialog {
            return d.wheel(self.width, self.height, lines);
        }
        if let Some(p) = &mut self.panel {
            return p.sheet_mut().wheel(self.width, self.height, lines);
        }
        let area = self.page_area();
        if let Some(p) = &mut self.page {
            return p.wheel(area, lines);
        }
        if self.mouse.is_some_and(|(x, y)| self.sidebar().contains(x, y)) {
            let before = self.side_scroll;
            self.side_scroll = (self.side_scroll + lines * 34.0).clamp(0.0, self.side_max_scroll());
            return before != self.side_scroll;
        }
        if let Some(pane) = self.pane_rect().filter(|p| self.mouse.is_some_and(|(x, y)| p.contains(x, y))) {
            return self.pane.wheel(pane, lines);
        }
        let before = self.scroll;
        self.scroll += lines * ROW_H;
        self.clamp_scroll();
        before != self.scroll
    }

    pub fn key(&mut self, key: Key, mods: Modifiers) -> Action {
        // A text field takes the keys that edit it; the rest go on to
        // whatever owns the field. Up and Down stay with the list.
        if !matches!(key, Key::Up | Key::Down) && self.active_edit().is_some_and(|e| e.key(key, mods)) {
            self.edit_changed();
            return Action::Redraw;
        }
        if let Some(d) = &mut self.dialog {
            return Self::dialog_action(d.key(key));
        }
        if let Some(p) = &mut self.panel {
            let ev = p.sheet_mut().key(key);
            return self.panel_event(ev);
        }
        if let Some(p) = &mut self.page {
            let action = p.key(key);
            return self.page_action(action);
        }
        if self.col_menu.is_some() && key == Key::Escape {
            self.col_menu = None;
            return Action::Redraw;
        }
        if self.search_focus {
            match key {
                Key::Escape => {
                    self.search.set("");
                    self.search_focus = false;
                    self.rebuild_order();
                    return Action::Redraw;
                }
                Key::Enter | Key::Tab => {
                    self.search_focus = false;
                    return Action::Redraw;
                }
                _ => {}
            }
        }
        if key == Key::Enter {
            return if self.open_details() { Action::Redraw } else { Action::None };
        }
        let n = self.order.len();
        if n == 0 {
            return Action::None;
        }
        let page = ((self.list().h / ROW_H) as usize).max(1);
        let current = self.anchor.and_then(|a| self.position_of(&a));
        let target = match key {
            Key::SelectAll => {
                self.selected = (0..n).map(|i| self.row_hash(i)).collect();
                return Action::Redraw;
            }
            Key::Escape => {
                self.selected.clear();
                return Action::Redraw;
            }
            Key::Up => current.map_or(n - 1, |c| c.saturating_sub(1)),
            Key::Down => current.map_or(0, |c| (c + 1).min(n - 1)),
            Key::PageUp => current.map_or(0, |c| c.saturating_sub(page)),
            Key::PageDown => current.map_or(n - 1, |c| (c + page).min(n - 1)),
            Key::Home => 0,
            Key::End => n - 1,
            Key::Enter | Key::Backspace | Key::Tab | Key::Left | Key::Right | Key::Delete => return Action::None,
        };
        match (mods.shift, current) {
            (true, Some(c)) => {
                // Extend from the anchor without moving it.
                let anchor = self.anchor;
                self.selected.clear();
                for j in c.min(target)..=c.max(target) {
                    let h = self.row_hash(j);
                    self.selected.insert(h);
                }
                self.anchor = anchor;
            }
            _ => self.select_only(target),
        }
        self.scroll_into_view(target);
        Action::Redraw
    }

    fn tool_enabled(&self, tool: Tool) -> bool {
        let per_torrent = TOOLS.iter().chain(&TOOLS_RIGHT).any(|s| s.tool == tool && s.per_torrent);
        !per_torrent || !self.selected.is_empty()
    }

    // ---- painting --------------------------------------------------------

    fn state_color(&self, t: &TorrentStatus) -> Rgba {
        let th = &self.theme;
        match t.state {
            TorrentState::Downloading => th.blue,
            TorrentState::Seeding => th.green,
            TorrentState::Checking | TorrentState::Metadata | TorrentState::Moving => th.amber,
            TorrentState::Error => th.red,
            TorrentState::Paused if t.total_size > 0 && t.completed == t.total_size => th.green,
            TorrentState::Paused => th.text_dim,
            TorrentState::Queued => th.text_dim,
        }
    }

    pub fn scene(&self) -> Scene {
        let mut s = self.base_scene();
        let mut layer = Scene::new(Rgba::TRANSPARENT);
        if let Some(d) = &self.dialog {
            d.paint(&mut layer, &self.theme, self.width, self.height, self.mouse);
        } else if let Some(p) = &self.panel {
            p.sheet().paint(&mut layer, &self.theme, self.width, self.height, self.mouse);
        } else if self.menu_layout().is_some() {
            self.paint_menu(&mut layer);
            s.overlay = Some(Box::new(layer));
            return s;
        } else {
            return s;
        }
        // The notification stays readable above the dimmed window.
        if self.toast.is_some() {
            let bar = self.status_bar();
            layer.fill(Rect::new(0.0, bar.y, bar.w * 0.62, bar.h), self.theme.panel, 0.0);
            self.paint_toast(&mut layer);
        }
        s.overlay = Some(Box::new(layer));
        s
    }

    fn paint_menu(&self, s: &mut Scene) {
        let Some((menu, lines)) = self.menu_layout() else { return };
        let th = &self.theme;
        s.stroke(menu, th.panel, 10.0, 1.0, th.hairline.alpha(th.hairline.3.saturating_mul(2)));
        let hover = self.mouse.map_or(Hit::None, |(x, y)| self.hit(x, y));
        let placed = self.columns();
        for (k, r) in lines.iter().enumerate() {
            if hover == Hit::Menu(Some(k)) {
                s.fill(r.inset(1.0, 1.0), th.hover, 6.0);
            }
            let label = Rect::new(r.x + 32.0, r.y, r.w - 40.0, r.h);
            if k == MENU_RESET {
                s.text("Reset to the usual ones", label, TEXT, th.text_dim, Font::Regular, Align::Left);
                continue;
            }
            let c = Self::menu_column(k);
            let title = if COLS[c].id == ColId::Num { "Place in the queue" } else { COLS[c].title };
            if self.shown[c] {
                s.text(icon::CHECK, Rect::new(r.x + 8.0, r.y, 18.0, r.h), 11.0, th.accent, Font::Icon, Align::Center);
            }
            s.text(title, label, TEXT, if self.shown[c] { th.text } else { th.text_dim }, Font::Regular, Align::Left);
            // Asked for, but the window is too narrow for it right now.
            if self.shown[c] && placed[c].1 <= 0.0 {
                s.text("no room", label, TEXT_SMALL, th.text_dim, Font::Regular, Align::Right);
            }
        }
    }

    fn paint_toast(&self, s: &mut Scene) {
        let Some((text, ok, _)) = &self.toast else { return };
        let th = &self.theme;
        let bar = self.status_bar();
        let dot = Rect::new(16.0, bar.y + bar.h / 2.0 - 4.0, 8.0, 8.0);
        s.fill(dot, if *ok { th.green } else { th.red }, 4.0);
        s.text(text.clone(), Rect::new(32.0, bar.y, bar.w * 0.62 - 40.0, bar.h), TEXT_SMALL, th.text, Font::Regular, Align::Left);
    }

    fn base_scene(&self) -> Scene {
        let th = &self.theme;
        let mut s = Scene::new(th.bg);
        if let Some(p) = &self.page {
            let mouse = self.mouse.filter(|_| self.dialog.is_none());
            p.paint(&mut s, th, self.toolbar(), self.sidebar(), self.page_area(), mouse);
            self.paint_status_bar(&mut s);
            return s;
        }
        // Nothing underneath a dialog reacts to the pointer.
        let hover = self.mouse.filter(|_| self.dialog.is_none() && self.panel.is_none()).map_or(Hit::None, |(x, y)| self.hit(x, y));
        self.paint_rows(&mut s, hover);
        if let (Some(pane), Some(t)) = (self.pane_rect(), self.pane_torrent()) {
            let over = match hover {
                Hit::Pane(hit) => Some(hit),
                _ => None,
            };
            self.pane.paint(&mut s, th, pane, t, self.label(&t.info_hash), over, self.state_color(t));
        }
        self.paint_header(&mut s, hover);
        self.paint_sidebar(&mut s, hover);
        self.paint_toolbar(&mut s, hover);
        self.paint_status_bar(&mut s);
        s
    }

    fn paint_rows(&self, s: &mut Scene, hover: Hit) {
        let th = &self.theme;
        let list = self.list();
        let cols = self.columns();
        if self.order.is_empty() {
            let (title, hint) = if self.data.is_empty() {
                ("No torrents yet", NO_TORRENTS_HINT)
            } else if !self.search.text().trim().is_empty() {
                ("Nothing found", "No torrent's name contains what you searched for")
            } else {
                ("Nothing here", "No torrents match this filter")
            };
            let mid = list.y + list.h / 2.0;
            s.text(title, Rect::new(list.x, mid - 34.0, list.w, 28.0), 18.0, th.text, Font::Semibold, Align::Center);
            s.text(hint, Rect::new(list.x, mid - 4.0, list.w, 22.0), TEXT, th.text_dim, Font::Regular, Align::Center);
            return;
        }

        let first = (self.scroll / ROW_H) as usize;
        let last = (((self.scroll + list.h) / ROW_H).ceil() as usize).min(self.order.len());
        for i in first..last {
            let t = &self.data[self.order[i]];
            let row = self.row_rect(i);
            let pill = row.inset(6.0, 1.0);
            if self.selected.contains(&t.info_hash) {
                s.fill(pill, th.selection, 7.0);
            } else if hover == Hit::Row(i) {
                s.fill(pill, th.hover, 7.0);
            }

            let color = self.state_color(t);
            for (c, col) in COLS.iter().enumerate() {
                let (x, w) = cols[c];
                if w <= 0.0 {
                    continue;
                }
                let text = self.cell(t, self.order[i], col.id);
                let rect = Rect::new(x + CELL_PAD, row.y, w - 2.0 * CELL_PAD, ROW_H);
                if col.id == ColId::Progress {
                    let bar = Rect::new(rect.x, row.y + ROW_H / 2.0 - 3.0, rect.w - 52.0, 6.0);
                    s.fill(bar, th.track, 3.0);
                    let filled = bar.w * t.progress.clamp(0.0, 1.0);
                    if filled > 0.5 {
                        s.fill(Rect::new(bar.x, bar.y, filled.max(6.0), bar.h), color, 3.0);
                    }
                }
                let tint = match col.id {
                    ColId::Name => th.text,
                    ColId::Status => color,
                    _ => th.text_dim,
                };
                let align = if col.id == ColId::Progress { Align::Right } else { col.align };
                if !text.is_empty() {
                    s.texts.push(Text { text, rect, clip: Some(list), size: TEXT, color: tint, font: Font::Regular, align, caret: None });
                }
            }
        }

        // Overlay scrollbar.
        let max = self.max_scroll();
        if max > 0.0 {
            let content = self.order.len() as f32 * ROW_H;
            let thumb_h = (list.h * list.h / content).max(28.0);
            let y = list.y + (list.h - thumb_h) * (self.scroll / max);
            s.fill(Rect::new(list.right() - 9.0, y + 2.0, 5.0, thumb_h - 4.0), th.text_dim.alpha(110), 2.5);
        }
    }

    fn paint_header(&self, s: &mut Scene, hover: Hit) {
        let th = &self.theme;
        let header = self.header();
        s.fill(header, th.bg, 0.0);
        s.fill(Rect::new(header.x, header.bottom() - 1.0, header.w, 1.0), th.hairline, 0.0);
        for (c, &(x, w)) in self.columns().iter().enumerate() {
            if w <= 0.0 {
                continue;
            }
            let sorted = self.sort.filter(|&(col, _)| col == c);
            let color = if sorted.is_some() || hover == Hit::Header(c) { th.text } else { th.text_dim };
            let mut cell = Rect::new(x + CELL_PAD, header.y, w - 2.0 * CELL_PAD, HEADER_H);
            if let Some((_, desc)) = sorted {
                let glyph = if desc { icon::SORT_DOWN } else { icon::SORT_UP };
                let at = if COLS[c].align == Align::Right { cell.x - 2.0 } else { cell.right() - 12.0 };
                s.text(glyph, Rect::new(at, header.y, 14.0, HEADER_H), 9.0, th.accent, Font::Icon, Align::Center);
                if COLS[c].align != Align::Right {
                    cell.w -= 16.0;
                }
            }
            s.text(COLS[c].title, cell, TEXT_SMALL, color, Font::Semibold, COLS[c].align);
        }
    }

    fn paint_sidebar(&self, s: &mut Scene, hover: Hit) {
        let th = &self.theme;
        let side = self.sidebar();
        s.fill(side, th.panel, 0.0);
        s.fill(Rect::new(side.right() - 1.0, side.y, 1.0, side.h), th.hairline, 0.0);
        let rows = self.side_rows();
        let rects = self.side_rects(&rows);
        for (i, (row, r)) in rows.iter().zip(rects).enumerate() {
            if r.bottom() < side.y || r.y > side.bottom() {
                continue;
            }
            let text = |s: &mut Scene, text: String, rect: Rect, size: f32, color: Rgba, font: Font, align: Align| {
                s.texts.push(Text { text, rect, clip: Some(side), size, color, font, align, caret: None });
            };
            let (label, glyph, active, count) = match row {
                Side::Heading(title) => {
                    text(s, title.to_string(), Rect::new(r.x + 12.0, r.y, r.w - 24.0, r.h), 11.0, th.text_dim, Font::Semibold, Align::Left);
                    continue;
                }
                Side::Status(f) => {
                    let (filter, label, glyph) = FILTERS[*f];
                    (label.to_string(), glyph, self.filter == filter, self.data.iter().filter(|t| filter.matches(t)).count())
                }
                Side::Category(c) => {
                    let label = if c.is_empty() { "Uncategorized".to_string() } else { c.clone() };
                    (label, icon::FOLDER, self.category.as_ref() == Some(c), self.data.iter().filter(|t| self.in_category(t, c)).count())
                }
                Side::Tag(tag) => {
                    (tag.clone(), icon::TAG, self.tag.as_ref() == Some(tag), self.data.iter().filter(|t| self.has_tag(t, tag)).count())
                }
            };
            if active {
                s.fill(r, th.selection, 7.0);
            } else if hover == Hit::Side(i) {
                s.fill(r, th.hover, 7.0);
            }
            let color = if active { th.text } else { th.text_dim };
            let icon_color = if active { th.accent } else { th.text_dim };
            text(s, glyph.to_string(), Rect::new(r.x + 10.0, r.y, 20.0, r.h), 14.0, icon_color, Font::Icon, Align::Center);
            let font = if active { Font::Semibold } else { Font::Regular };
            text(s, label, Rect::new(r.x + 40.0, r.y, r.w - 90.0, r.h), TEXT, color, font, Align::Left);
            text(s, count.to_string(), Rect::new(r.right() - 50.0, r.y, 38.0, r.h), TEXT_SMALL, th.text_dim, Font::Regular, Align::Right);
        }
    }

    fn paint_toolbar(&self, s: &mut Scene, hover: Hit) {
        let th = &self.theme;
        let bar = self.toolbar();
        s.fill(bar, th.panel, 0.0);
        s.fill(Rect::new(0.0, bar.bottom() - 1.0, bar.w, 1.0), th.hairline, 0.0);
        for (b, r, labelled) in self.tools() {
            let enabled = self.tool_enabled(b.tool);
            let primary = b.tool == Tool::AddTorrent;
            let quiet = matches!(b.tool, Tool::Settings | Tool::Feeds | Tool::Labels | Tool::QueueTop | Tool::QueueBottom);
            let hot = enabled && hover == Hit::Tool(b.tool);
            let down = hot && self.pressed == Hit::Tool(b.tool);
            let (fill, fg) = if primary {
                let a = if down { 200 } else if hot { 235 } else { 255 };
                (th.accent.alpha(a), th.on_accent())
            } else if !enabled {
                (Rgba::TRANSPARENT, th.text_dim.alpha(110))
            } else if down {
                (th.hover.alpha(th.hover.3.saturating_mul(3)), th.text)
            } else if hot {
                (th.hover.alpha(th.hover.3.saturating_mul(2)), th.text)
            } else if quiet {
                (Rgba::TRANSPARENT, th.text)
            } else {
                (th.hover, th.text)
            };
            s.fill(r, fill, 8.0);
            if labelled {
                s.text(b.icon, Rect::new(r.x + 10.0, r.y, 20.0, r.h), 14.0, fg, Font::Icon, Align::Center);
                let font = if primary { Font::Semibold } else { Font::Regular };
                s.text(b.label, Rect::new(r.x + 36.0, r.y, r.w - 46.0, r.h), TEXT, fg, font, Align::Left);
            } else {
                s.text(b.icon, r, 14.0, fg, Font::Icon, Align::Center);
            }
        }

        let field = self.search_rect();
        if field.w > 0.0 {
            let border = if self.search_focus {
                th.accent
            } else if hover == Hit::Search {
                th.text_dim
            } else {
                th.hairline.alpha(th.hairline.3.saturating_mul(3))
            };
            s.stroke(field, th.track.alpha(th.track.3 / 2), 8.0, if self.search_focus { 1.5 } else { 1.0 }, border);
            s.text(icon::SEARCH, Rect::new(field.x + 8.0, field.y, 20.0, field.h), 12.0, th.text_dim, Font::Icon, Align::Center);
            let inner = Rect::new(field.x + 34.0, field.y, field.w - 44.0, field.h);
            match (self.search_focus, self.search.is_empty()) {
                (true, _) => s.edit(self.search.text(), inner, None, TEXT, th.text, Align::Left, self.search.caret(th.text, th.selection())),
                (false, true) => s.text("Search", inner, TEXT, th.text_dim, Font::Regular, Align::Left),
                (false, false) => s.text(self.search.text(), inner, TEXT, th.text, Font::Regular, Align::Left),
            }
        }
    }

    fn paint_status_bar(&self, s: &mut Scene) {
        let th = &self.theme;
        let bar = self.status_bar();
        s.fill(bar, th.panel, 0.0);
        s.fill(Rect::new(0.0, bar.y, bar.w, 1.0), th.hairline, 0.0);

        let mut left = format!("{} torrents", self.data.len());
        if !self.selected.is_empty() {
            left.push_str(&format!("  ·  {} selected", self.selected.len()));
        }
        match self.dht_nodes {
            Some(n) => left.push_str(&format!("  ·  DHT {n} nodes")),
            None => left.push_str("  ·  DHT off"),
        }
        left.push_str(&format!("  ·  Port {}", self.port));
        let alt = self.alt_rect();
        let update = self.update_rect();
        let left_w = if update.w > 0.0 {
            update.x - 32.0
        } else if alt.w > 0.0 {
            alt.x - 32.0
        } else {
            bar.w * 0.6
        };
        if self.toast.is_some() {
            self.paint_toast(s);
        } else {
            s.text(left, Rect::new(16.0, bar.y, left_w, bar.h), TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);
        }

        if alt.w > 0.0 {
            let on = self.config.speed.use_alt_limits;
            let hot = self.mouse.is_some_and(|(x, y)| alt.contains(x, y)) && self.dialog.is_none() && self.panel.is_none();
            let (edge, ink) = match (on, hot) {
                (true, _) => (th.amber, th.amber),
                (false, true) => (th.text_dim, th.text),
                (false, false) => (th.hairline.alpha(th.hairline.3.saturating_mul(3)), th.text_dim),
            };
            s.stroke(alt, if hot { th.hover } else { Rgba::TRANSPARENT }, 11.0, 1.0, edge);
            let label = if on { "Alternative limits on" } else { "Alternative limits off" };
            s.text(label, alt, TEXT_SMALL, ink, Font::Regular, Align::Center);
        }

        if let Some((text, clickable)) = self.update.as_ref().filter(|_| update.w > 0.0) {
            let hot = *clickable && self.mouse.is_some_and(|(x, y)| update.contains(x, y)) && self.dialog.is_none() && self.panel.is_none();
            let ink = if *clickable { th.blue } else { th.text_dim };
            s.stroke(update, if hot { th.hover } else { Rgba::TRANSPARENT }, 11.0, 1.0, ink);
            s.text(text.clone(), update, TEXT_SMALL, ink, Font::Regular, Align::Center);
        }

        let down: u64 = self.data.iter().map(|t| t.down_rate).sum();
        let up: u64 = self.data.iter().map(|t| t.up_rate).sum();
        let speed = |v: u64| if v == 0 { format!("{}/s", format_size(0)) } else { format_rate(v) };
        // Two fixed slots at the right edge: icon, then the rate.
        for (slot, glyph, tint, rate) in [(1.0, icon::DOWNLOAD, th.blue, down), (0.0, icon::UPLOAD, th.green, up)] {
            let x = bar.right() - 118.0 - slot * 118.0;
            s.text(glyph, Rect::new(x, bar.y, 16.0, bar.h), 11.0, tint, Font::Icon, Align::Center);
            s.text(speed(rate), Rect::new(x + 22.0, bar.y, 92.0, bar.h), TEXT_SMALL, th.text, Font::Regular, Align::Left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn torrent(n: u8, state: TorrentState, down_rate: u64) -> TorrentStatus {
        TorrentStatus {
            info_hash: [n; 20],
            name: format!("torrent {n}"),
            save_dir: PathBuf::new(),
            state,
            error: None,
            total_size: 1000 * n as u64,
            completed: if state == TorrentState::Seeding { 1000 * n as u64 } else { 0 },
            progress: if state == TorrentState::Seeding { 1.0 } else { 0.25 },
            down_rate,
            up_rate: 0,
            downloaded: 0,
            uploaded: 0,
            peers: 3,
            seeds: 1,
            eta: None,
            down_limit: 0,
            up_limit: 0,
            limit_reached: false,
            added_on: 1_800_000_000 + n as u64 * 86_400,
            completed_on: 0,
            last_activity: 0,
            seed_secs: 0,
            tracker: format!("https://tracker{n}.example:443/announce"),
        }
    }

    fn view() -> View {
        let mut v = View::new(Theme::dark());
        v.resize(1200.0, 400.0);
        v.set_data(
            vec![
                torrent(3, TorrentState::Downloading, 10),
                torrent(1, TorrentState::Seeding, 0),
                torrent(2, TorrentState::Paused, 0),
            ],
            Some(5),
            13003,
        );
        v
    }

    fn click(v: &mut View, x: f32, y: f32, mods: Modifiers) -> Action {
        v.mouse_down(x, y, MouseButton::Left, mods, false);
        v.mouse_up(x, y)
    }

    #[test]
    fn the_update_notice_is_clickable_only_when_there_is_something_to_do() {
        let mut v = view();
        assert_eq!(v.update_rect(), Rect::default());
        assert!(v.set_update(Some(("Update to 0.2.0".into(), true))));
        assert!(!v.set_update(Some(("Update to 0.2.0".into(), true))), "the same notice is no change");
        let r = v.update_rect();
        assert!(r.w > 0.0 && r.right() < v.alt_rect().x, "it sits left of the limits switch");
        let none = Modifiers::default();
        assert_eq!(click(&mut v, r.x + 5.0, r.y + 5.0, none), Action::Update);
        assert!(v.scene().texts.iter().any(|t| t.text == "Update to 0.2.0"));

        v.set_update(Some(("Updating…".into(), false)));
        let r = v.update_rect();
        assert_ne!(click(&mut v, r.x + 5.0, r.y + 5.0, none), Action::Update);
        v.set_update(None);
        assert_eq!(v.update_rect(), Rect::default());
    }

    #[test]
    fn selection_and_commands() {
        let mut v = view();
        let row = |i: usize| (SIDEBAR_W + 50.0, TOOLBAR_H + HEADER_H + ROW_H * i as f32 + 5.0);
        let none = Modifiers::default();
        // Per-torrent buttons do nothing without a selection.
        let pause = v.tool_rect(Tool::Pause);
        assert_eq!(click(&mut v, pause.x + 5.0, pause.y + 5.0, none), Action::Redraw);

        click(&mut v, row(0).0, row(0).1, none);
        assert_eq!(v.selected(), vec![[3; 20]]);
        click(&mut v, row(2).0, row(2).1, Modifiers { shift: true, ctrl: false });
        assert_eq!(v.selected().len(), 3);
        click(&mut v, row(1).0, row(1).1, Modifiers { ctrl: true, shift: false });
        assert_eq!(v.selected(), vec![[3; 20], [2; 20]]);
        assert_eq!(click(&mut v, pause.x + 5.0, pause.y + 5.0, none), Action::Command(Command::Pause));

        // Right-clicking an unselected row selects just that row.
        let a = v.mouse_down(row(1).0, row(1).1, MouseButton::Right, none, false);
        assert!(matches!(a, Action::ContextMenu { .. }));
        assert_eq!(v.selected(), vec![[1; 20]]);

        // A vanished torrent drops out of the selection.
        v.set_data(vec![torrent(2, TorrentState::Paused, 0)], None, 1);
        assert!(v.selected().is_empty());
    }

    #[test]
    fn a_paused_magnet_without_metadata_is_not_completed() {
        let mut t = torrent(1, TorrentState::Paused, 0);
        (t.total_size, t.completed) = (0, 0);
        assert_eq!(crate::format_state(&t), "Paused");
        (t.total_size, t.completed) = (1000, 1000);
        assert_eq!(crate::format_state(&t), "Completed");
    }

    #[test]
    fn the_header_menu_chooses_the_columns() {
        let mut v = view();
        v.resize(1500.0, 700.0);
        let none = Modifiers::default();
        let added = COLS.iter().position(|c| c.id == ColId::Added).unwrap();
        assert_eq!(v.columns()[added].1, 0.0, "not one of the usual columns");

        // A right-click on the header opens the menu; nothing is sorted.
        let h = v.header();
        assert_eq!(v.mouse_down(h.x + 300.0, h.y + 10.0, MouseButton::Right, none, false), Action::Redraw);
        let (_, lines) = v.menu_layout().expect("the menu is open");
        assert!(v.scene().overlay.is_some_and(|o| o.texts.iter().any(|t| t.text == "Added on")));

        // Its line for "Added on" shows the column and saves the choice.
        let line = lines[added - 1];
        let action = click(&mut v, line.x + 40.0, line.y + 10.0, none);
        let Action::Set { key: "interface.columns", value } = action else { panic!("{action:?}") };
        assert_eq!(value, "num,name,size,progress,status,category,tags,peers,down,up,eta,ratio,added");
        assert!(v.columns()[added].1 > 0.0);
        assert!(v.scene().texts.iter().any(|t| t.text == crate::format_date(1_800_000_000 + 86_400)));
        assert_eq!(v.sort, None);

        // The menu stays for more choices; choosing again hides the column.
        let action = click(&mut v, line.x + 40.0, line.y + 10.0, none);
        assert!(matches!(action, Action::Set { value, .. } if !value.contains("added")));
        // The last line puts the usual ones back.
        let size = lines[1];
        click(&mut v, size.x + 40.0, size.y + 10.0, none);
        assert!(!v.shown[2]);
        let reset = lines[MENU_RESET];
        assert_eq!(click(&mut v, reset.x + 40.0, reset.y + 10.0, none), Action::Set { key: "interface.columns", value: Config::default().interface.columns });
        assert!(v.shown[2]);

        // A press elsewhere only closes it: the row under it is not selected.
        let row = v.row_rect(0);
        click(&mut v, row.x + 20.0, row.y + 10.0, none);
        assert!(v.menu_layout().is_none() && v.selected().is_empty());

        // What the settings say is what shows, and Escape closes the menu too.
        let mut config = Config::default();
        config.interface.columns = "name, added ,nonsense".into();
        v.set_config(config);
        assert_eq!(v.shown.iter().filter(|s| **s).count(), 2);
        v.mouse_down(h.x + 300.0, h.y + 10.0, MouseButton::Right, none, false);
        assert_eq!(v.key(Key::Escape, none), Action::Redraw);
        assert!(v.menu_layout().is_none());
    }

    #[test]
    fn filter_sort_and_scene() {
        let mut v = view();
        let none = Modifiers::default();
        // Sort by name: click its header.
        let h = v.header();
        let name_x = v.columns()[COL_NAME].0 + 20.0;
        click(&mut v, name_x, h.y + 5.0, none);
        let names: Vec<_> = v.order.iter().map(|&i| v.data[i].name.clone()).collect();
        assert_eq!(names, ["torrent 1", "torrent 2", "torrent 3"]);
        click(&mut v, name_x, h.y + 5.0, none);
        assert_eq!(v.data[v.order[0]].name, "torrent 3");

        // Filter to seeding: the third status line, below the heading.
        let rows = v.side_rows();
        let f = v.side_rects(&rows)[3];
        click(&mut v, f.x + 5.0, f.y + 5.0, none);
        assert_eq!(v.order.len(), 1);
        let scene = v.scene();
        assert!(scene.texts.iter().any(|t| t.text == "torrent 1"));
        assert!(!scene.texts.iter().any(|t| t.text == "torrent 3"));

        // Keyboard navigation works on the filtered list.
        assert_eq!(v.key(Key::Down, none), Action::Redraw);
        assert_eq!(v.selected(), vec![[1; 20]]);
    }

    #[test]
    fn labels_search_and_toolbar() {
        let mut v = view();
        v.resize(1500.0, 700.0);
        let none = Modifiers::default();
        let labels = HashMap::from([
            ([3; 20], Labels { category: "movies".into(), tags: vec!["hd".into()] }),
            ([1; 20], Labels { category: String::new(), tags: vec!["hd".into(), "old".into()] }),
        ]);
        assert!(v.set_labels(labels.clone(), vec!["movies".into()], vec!["hd".into(), "old".into()]));
        assert!(!v.set_labels(labels, vec!["movies".into()], vec!["hd".into(), "old".into()]));
        let scene = v.scene();
        for word in ["CATEGORIES", "movies", "Uncategorized", "TAGS", "hd, old", "3 (1)"] {
            assert!(scene.texts.iter().any(|t| t.text == word), "{word} is not shown");
        }

        // Clicking a category filters to it; clicking it again shows everything.
        let side = |v: &View, want: Side| {
            let rows = v.side_rows();
            let i = rows.iter().position(|r| *r == want).unwrap();
            v.side_rects(&rows)[i]
        };
        let movies = side(&v, Side::Category("movies".into()));
        click(&mut v, movies.x + 5.0, movies.y + 5.0, none);
        assert_eq!(v.order.len(), 1);
        click(&mut v, movies.x + 5.0, movies.y + 5.0, none);
        let old = side(&v, Side::Tag("old".into()));
        click(&mut v, old.x + 5.0, old.y + 5.0, none);
        assert_eq!(v.data[v.order[0]].info_hash, [1; 20]);
        click(&mut v, old.x + 5.0, old.y + 5.0, none);
        assert_eq!(v.order.len(), 3);

        // Typing in the search field narrows the list; Escape clears it.
        let field = v.search_rect();
        assert!(field.w > 0.0);
        assert!(!v.wants_text());
        click(&mut v, field.x + 40.0, field.y + 5.0, none);
        assert!(v.wants_text());
        assert!(v.text_input("ENT 2"));
        assert_eq!(v.order.len(), 1);
        assert_eq!(v.key(Key::Escape, none), Action::Redraw);
        assert_eq!(v.order.len(), 3);
        assert!(!v.wants_text());

        // The alternative limits switch asks the shell to flip the setting.
        let alt = v.alt_rect();
        assert_eq!(
            click(&mut v, alt.x + 5.0, alt.y + 5.0, none),
            Action::Set { key: "speed.use_alt_limits", value: "true".into() }
        );

        // A narrow window keeps every button, without labels.
        v.resize(760.0, 440.0);
        let tools = v.tools();
        assert_eq!(tools.len(), TOOLS.len() + TOOLS_RIGHT.len());
        assert!(tools.iter().all(|(_, r, _)| r.x >= 0.0 && r.right() <= 760.0));
        assert!(tools.windows(2).all(|w| w[0].1.right() <= w[1].1.x));
    }

    #[test]
    fn panels_ask_and_answer() {
        let mut v = view();
        let none = Modifiers::default();
        // Details needs a selection.
        assert_eq!(v.key(Key::Enter, none), Action::None);
        v.key(Key::Down, none);
        assert_eq!(v.key(Key::Enter, none), Action::Redraw);
        assert!(v.panel_open());
        let asked = v.take_requests();
        assert_eq!(asked.iter().map(|r| r.method).collect::<Vec<_>>(), ["torrents.get", "torrents.files"]);
        assert!(v.take_requests().is_empty());
        v.response(Tag::Torrent, Ok(serde_json::json!({ "hash": asked[0].params["hash"], "name": "torrent 3", "state": "downloading", "size_bytes": 3000 })));
        assert!(v.scene().overlay.is_some_and(|o| o.texts.iter().any(|t| t.text == "Info-hash")));

        // A change that fails is reported and the panel reloads.
        v.response(Tag::Done { toast: None, close: false }, Err("no such folder".into()));
        assert!(v.scene().overlay.is_some_and(|o| o.texts.iter().any(|t| t.text == "no such folder")));
        assert_eq!(v.take_requests()[0].method, "torrents.get");
        // The notification goes away by itself.
        assert!((0..TOAST_TICKS).any(|_| v.tick()));
        assert!(!v.scene().overlay.is_some_and(|o| o.texts.iter().any(|t| t.text == "no such folder")));

        // A change that closes the panel says so in the status bar.
        v.response(Tag::Done { toast: Some("Checking the files again".into()), close: true }, Ok(Value::Null));
        assert!(!v.panel_open());
        assert!(v.scene().texts.iter().any(|t| t.text == "Checking the files again"));

        // Escape closes a panel; a torrent that is gone closes its details.
        v.take_requests();
        v.open_labels();
        assert_eq!(v.take_requests().len(), 2);
        assert_eq!(v.key(Key::Escape, none), Action::Redraw);
        assert!(!v.panel_open());
        v.open_details();
        v.response(Tag::Torrent, Err("no torrent with hash".into()));
        assert!(!v.panel_open());
    }

    #[test]
    fn the_details_pane_follows_the_selection() {
        use crate::pane::Load;
        use serde_json::json;
        let mut v = view();
        v.resize(1200.0, 700.0);
        let full = v.list().h;
        assert!(v.pane_rect().is_none());
        click(&mut v, 400.0, 100.0, Modifiers::default());
        let pane = v.pane_rect().expect("one torrent is selected");
        assert_eq!(v.list().h, full - pane.h);
        // The General tab needs nothing from the control API.
        assert!(v.take_requests().is_empty());
        assert!(v.scene().texts.iter().any(|t| t.text == "Download speed"));

        // The Files tab asks for the files, and keeps asking.
        let files_tab = (pane.x + 8.0 + 78.0 + 84.0 + 66.0 + 30.0, pane.y + 17.0);
        assert_eq!(click(&mut v, files_tab.0, files_tab.1, Modifiers::default()), Action::Redraw);
        let asked = v.take_requests();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].method, "torrents.files");
        v.response(asked[0].tag.clone(), Ok(json!([
            { "index": 0, "path": "a/one.mkv", "size_bytes": 100, "completed_bytes": 50, "download": true },
            { "index": 1, "path": "a/two.nfo", "size_bytes": 10, "completed_bytes": 0, "download": false },
        ])));
        let texts: Vec<String> = v.scene().texts.iter().map(|t| t.text.clone()).collect();
        assert!(texts.contains(&"one.mkv".to_string()) && texts.contains(&"50.0%".to_string()), "{texts:?}");
        v.tick();
        v.tick();
        assert_eq!(v.take_requests().len(), 1);

        // Unticking the first file leaves both out.
        let pane = v.pane_rect().unwrap();
        click(&mut v, pane.x + 24.0, pane.y + 34.0 + 28.0 + 14.0, Modifiers::default());
        let asked = v.take_requests();
        assert_eq!(asked[0].method, "torrents.select_files");
        assert_eq!(asked[0].params["skip"], json!([0, 1]));

        // An answer about another torrent is not shown.
        v.response(Tag::Pane { what: Load::Files, hash: "ff".repeat(20) }, Ok(json!([])));
        assert!(v.scene().texts.iter().any(|t| t.text == "one.mkv"));

        // Dragging the top edge changes the height, and it is remembered.
        v.mouse_down(600.0, pane.y + 1.0, MouseButton::Left, Modifiers::default(), false);
        v.mouse_move(600.0, pane.y - 59.0);
        assert_eq!(v.mouse_up(600.0, pane.y - 59.0), Action::Set { key: "interface.details_height", value: (pane.h + 60.0).to_string() });
        assert_eq!(v.pane_rect().unwrap().h, pane.h + 60.0);

        // Folding leaves the tab strip; a second selected torrent hides it all.
        let pane = v.pane_rect().unwrap();
        assert_eq!(click(&mut v, pane.right() - 24.0, pane.y + 17.0, Modifiers::default()), Action::Set { key: "interface.details_pane", value: "false".into() });
        assert_eq!(v.pane_rect().unwrap().h, crate::pane::HEAD_H);
        click(&mut v, 400.0, 138.0, Modifiers { ctrl: true, ..Modifiers::default() });
        assert!(v.pane_rect().is_none());
        assert_eq!(v.list().h, full);
    }

    #[test]
    fn only_visible_rows_are_painted() {
        let mut v = View::new(Theme::light());
        v.resize(1200.0, 500.0);
        let many: Vec<_> = (0..5000u32)
            .map(|i| {
                let mut t = torrent(1, TorrentState::Downloading, 1);
                t.info_hash[..4].copy_from_slice(&i.to_be_bytes());
                t.name = format!("item {i}");
                t
            })
            .collect();
        v.set_data(many, None, 1);
        assert!(v.wheel(1000.0));
        let scene = v.scene();
        assert!(scene.texts.len() < 300, "{} texts", scene.texts.len());
        assert!(scene.texts.iter().any(|t| t.text == "item 1000"));
        v.wheel(1e9);
        assert!(v.scene().texts.iter().any(|t| t.text == "item 4999"));
    }
}
