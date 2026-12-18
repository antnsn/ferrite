//! The main window's content: toolbar, status filters, torrent table and
//! status bar. Pure state + layout: it consumes input events and torrent
//! snapshots and emits a [`Scene`], so every platform shares it and it can
//! be tested without a window.

use std::cmp::Ordering;
use std::collections::HashSet;

use ferrite_config::Config;
use ferrite_engine::{InfoHash, TorrentState, TorrentStatus};

use crate::dialog::{AddDialog, DialogAction};
use crate::scene::{Align, Font, Rect, Rgba, Scene, Text};
use crate::settings::{PageAction, SettingsPage};
use crate::{format_rate, format_size, row_cells};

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
}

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
    /// The open dialog wants a native folder picker; answer through [`View::dialog_mut`].
    DialogBrowse,
    /// The dialog was confirmed or dismissed; collect it with [`View::take_dialog`].
    DialogConfirm,
    DialogCancel,
    /// Show the torrent context menu at this point (logical pixels).
    ContextMenu { x: f32, y: f32 },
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
}

struct Col {
    title: &'static str,
    /// Logical width; 0 means "take the remaining space".
    width: f32,
    align: Align,
}

const COLS: [Col; 9] = [
    Col { title: "Name", width: 0.0, align: Align::Left },
    Col { title: "Size", width: 82.0, align: Align::Right },
    Col { title: "Progress", width: 156.0, align: Align::Left },
    Col { title: "Status", width: 140.0, align: Align::Left },
    Col { title: "Seeds", width: 58.0, align: Align::Right },
    Col { title: "Peers", width: 58.0, align: Align::Right },
    Col { title: "Down", width: 98.0, align: Align::Right },
    Col { title: "Up", width: 98.0, align: Align::Right },
    Col { title: "ETA", width: 76.0, align: Align::Right },
];
const COL_PROGRESS: usize = 2;
const COL_STATUS: usize = 3;
const MIN_NAME_W: f32 = 220.0;
/// Columns given up, in this order, when the window is too narrow.
const HIDE_ORDER: [usize; 7] = [5, 4, 8, 1, 7, 3, 6];

struct Button {
    icon: char,
    label: &'static str,
    command: Command,
    width: f32,
    /// Only meaningful with a selection.
    per_torrent: bool,
    /// Extra space before the button (visual grouping).
    gap: f32,
}

const BUTTONS: [Button; 5] = [
    Button { icon: icon::ADD, label: "Add torrent", command: Command::AddTorrent, width: 124.0, per_torrent: false, gap: 12.0 },
    Button { icon: icon::LINK, label: "Add magnet", command: Command::AddMagnet, width: 122.0, per_torrent: false, gap: 8.0 },
    Button { icon: icon::PLAY, label: "Resume", command: Command::Resume, width: 98.0, per_torrent: true, gap: 24.0 },
    Button { icon: icon::PAUSE, label: "Pause", command: Command::Pause, width: 90.0, per_torrent: true, gap: 8.0 },
    Button { icon: icon::DELETE, label: "Remove", command: Command::Remove, width: 100.0, per_torrent: true, gap: 8.0 },
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    None,
    Button(usize),
    Filter(usize),
    Header(usize),
    Settings,
    /// Index into the filtered, sorted order.
    Row(usize),
    List,
}

pub struct View {
    pub theme: Theme,
    width: f32,
    height: f32,
    data: Vec<TorrentStatus>,
    /// Indices into `data` after filtering and sorting.
    order: Vec<usize>,
    filter: Filter,
    /// Column and whether descending; `None` keeps the order torrents were added in.
    sort: Option<(usize, bool)>,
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
    /// Shown on the settings page: how to register Ferrite with an MCP client.
    pub agent_command: String,
    pub config_path: String,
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
            sort: None,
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
            agent_command: String::new(),
            config_path: String::new(),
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
        if let Some(p) = &mut self.page {
            changed |= p.set_config(config.clone());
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
        self.page.as_ref().is_some_and(SettingsPage::editing)
    }

    /// Typed or pasted text. Returns true if the view needs repainting.
    pub fn text_input(&mut self, text: &str) -> bool {
        self.page.as_mut().is_some_and(|p| p.text_input(text))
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

    fn settings_rect(&self) -> Rect {
        Rect::new(self.width - 46.0, 10.0, 34.0, TOOLBAR_H - 20.0)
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
    fn list(&self) -> Rect {
        let top = TOOLBAR_H + HEADER_H;
        Rect::new(SIDEBAR_W, top, (self.width - SIDEBAR_W).max(0.0), (self.height - top - STATUS_H).max(0.0))
    }
    fn status_bar(&self) -> Rect {
        Rect::new(0.0, self.height - STATUS_H, self.width, STATUS_H)
    }

    /// (x, width) of each column. Hidden columns have zero width.
    fn columns(&self) -> [(f32, f32); COLS.len()] {
        let list = self.list();
        let mut widths: [f32; COLS.len()] = std::array::from_fn(|i| COLS[i].width);
        let name_w = |widths: &[f32; COLS.len()]| list.w - widths.iter().sum::<f32>() - 10.0;
        for &c in &HIDE_ORDER {
            if name_w(&widths) >= MIN_NAME_W {
                break;
            }
            widths[c] = 0.0;
        }
        let name = name_w(&widths).max(60.0);
        let mut x = list.x;
        std::array::from_fn(|i| {
            let w = if i == 0 { name } else { widths[i] };
            let col = (x, w);
            x += w;
            col
        })
    }

    fn button_rects(&self) -> [Rect; BUTTONS.len()] {
        let mut x = 0.0;
        std::array::from_fn(|i| {
            x += BUTTONS[i].gap;
            let r = Rect::new(x, 10.0, BUTTONS[i].width, TOOLBAR_H - 20.0);
            x += BUTTONS[i].width;
            r
        })
    }

    fn filter_rect(&self, i: usize) -> Rect {
        let s = self.sidebar();
        Rect::new(s.x + 8.0, s.y + 40.0 + i as f32 * 34.0, s.w - 16.0, 32.0)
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
        if self.toolbar().contains(x, y) {
            if self.settings_rect().contains(x, y) {
                return Hit::Settings;
            }
            return self.button_rects().iter().position(|r| r.contains(x, y)).map_or(Hit::None, Hit::Button);
        }
        if self.sidebar().contains(x, y) {
            return (0..FILTERS.len()).find(|&i| self.filter_rect(i).contains(x, y)).map_or(Hit::None, Hit::Filter);
        }
        if self.header().contains(x, y) {
            return self.columns().iter().position(|&(cx, w)| w > 0.0 && x >= cx && x < cx + w).map_or(Hit::None, Hit::Header);
        }
        let list = self.list();
        if list.contains(x, y) {
            let i = ((y - list.y + self.scroll) / ROW_H) as usize;
            return if i < self.order.len() { Hit::Row(i) } else { Hit::List };
        }
        Hit::None
    }

    // ---- ordering --------------------------------------------------------

    fn rebuild_order(&mut self) {
        let mut order: Vec<usize> =
            (0..self.data.len()).filter(|&i| self.filter.matches(&self.data[i])).collect();
        if let Some((col, desc)) = self.sort {
            let data = &self.data;
            order.sort_by(|&a, &b| {
                let (a, b) = (&data[a], &data[b]);
                let ord = match col {
                    0 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    1 => a.total_size.cmp(&b.total_size),
                    2 => a.progress.partial_cmp(&b.progress).unwrap_or(Ordering::Equal),
                    3 => (a.state as u8).cmp(&(b.state as u8)),
                    4 => a.seeds.cmp(&b.seeds),
                    5 => (a.peers - a.seeds).cmp(&(b.peers - b.seeds)),
                    6 => a.down_rate.cmp(&b.down_rate),
                    7 => a.up_rate.cmp(&b.up_rate),
                    _ => a.eta.cmp(&b.eta),
                };
                if desc { ord.reverse() } else { ord }
            });
        }
        self.order = order;
        self.clamp_scroll();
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
        if self.page.is_some() || self.dialog.is_some() {
            self.mouse = Some((x, y));
            return true;
        }
        let before = self.mouse.map(|(x, y)| self.hit(x, y));
        self.mouse = Some((x, y));
        before != Some(self.hit(x, y))
    }

    pub fn mouse_leave(&mut self) -> bool {
        let had = self.mouse.take().is_some();
        self.pressed = Hit::None;
        had
    }

    pub fn mouse_down(&mut self, x: f32, y: f32, button: MouseButton, mods: Modifiers, double: bool) -> Action {
        self.mouse = Some((x, y));
        if let Some(d) = &mut self.dialog {
            if button == MouseButton::Right {
                return Action::None;
            }
            return Self::dialog_action(d.mouse_down(self.width, self.height, x, y));
        }
        let (toolbar, side, area) = (self.toolbar(), self.sidebar(), self.page_area());
        if let Some(p) = &mut self.page {
            if button == MouseButton::Right {
                return Action::None;
            }
            let action = p.mouse_down(toolbar, side, area, x, y);
            return self.page_action(action);
        }
        let hit = self.hit(x, y);
        if button == MouseButton::Right {
            return match hit {
                Hit::Row(i) => {
                    if !self.selected.contains(&self.row_hash(i)) {
                        self.select_only(i);
                    }
                    Action::ContextMenu { x, y }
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
            Hit::Button(_) | Hit::Settings => Action::Redraw,
            _ => Action::None,
        }
    }

    /// Buttons, filters and headers act on release, like native controls.
    pub fn mouse_up(&mut self, x: f32, y: f32) -> Action {
        if let Some(d) = &mut self.dialog {
            return Self::dialog_action(d.mouse_up(self.width, self.height, x, y));
        }
        let (toolbar, side, area) = (self.toolbar(), self.sidebar(), self.page_area());
        if let Some(p) = &mut self.page {
            let action = p.mouse_up(toolbar, side, area, x, y);
            return self.page_action(action);
        }
        let pressed = std::mem::replace(&mut self.pressed, Hit::None);
        if pressed != self.hit(x, y) {
            return Action::Redraw;
        }
        match pressed {
            Hit::Button(i) if self.button_enabled(i) => Action::Command(BUTTONS[i].command),
            Hit::Settings => {
                self.open_settings();
                Action::Redraw
            }
            Hit::Filter(i) => {
                self.filter = FILTERS[i].0;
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
        let area = self.page_area();
        if let Some(p) = &mut self.page {
            return p.wheel(area, lines);
        }
        let before = self.scroll;
        self.scroll += lines * ROW_H;
        self.clamp_scroll();
        before != self.scroll
    }

    pub fn key(&mut self, key: Key, mods: Modifiers) -> Action {
        if let Some(d) = &mut self.dialog {
            return Self::dialog_action(d.key(key));
        }
        if let Some(p) = &mut self.page {
            let action = p.key(key);
            return self.page_action(action);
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
            Key::Enter | Key::Backspace => return Action::None,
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

    fn button_enabled(&self, i: usize) -> bool {
        !BUTTONS[i].per_torrent || !self.selected.is_empty()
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
        if let Some(d) = &self.dialog {
            let mut layer = Scene::new(Rgba::TRANSPARENT);
            d.paint(&mut layer, &self.theme, self.width, self.height, self.mouse);
            s.overlay = Some(Box::new(layer));
        }
        s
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
        let hover = self.mouse.filter(|_| self.dialog.is_none()).map_or(Hit::None, |(x, y)| self.hit(x, y));
        self.paint_rows(&mut s, hover);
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
                ("No torrents yet", "Drop a .torrent file here, or press Ctrl+V to paste a magnet link")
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
            let cells = row_cells(t);
            for (c, text) in cells.into_iter().enumerate() {
                let (x, w) = cols[c];
                if w <= 0.0 {
                    continue;
                }
                let cell = Rect::new(x + CELL_PAD, row.y, w - 2.0 * CELL_PAD, ROW_H);
                if c == COL_PROGRESS {
                    let bar = Rect::new(cell.x, row.y + ROW_H / 2.0 - 3.0, cell.w - 52.0, 6.0);
                    s.fill(bar, th.track, 3.0);
                    let filled = bar.w * t.progress.clamp(0.0, 1.0);
                    if filled > 0.5 {
                        s.fill(Rect::new(bar.x, bar.y, filled.max(6.0), bar.h), color, 3.0);
                    }
                }
                let (rect, tint, font) = match c {
                    0 => (cell, th.text, Font::Regular),
                    COL_PROGRESS => (cell, th.text_dim, Font::Regular),
                    COL_STATUS => (cell, color, Font::Regular),
                    _ => (cell, th.text_dim, Font::Regular),
                };
                let align = if c == COL_PROGRESS { Align::Right } else { COLS[c].align };
                if !text.is_empty() {
                    s.texts.push(Text { text, rect, clip: Some(list), size: TEXT, color: tint, font, align });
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
        s.text(
            "STATUS",
            Rect::new(side.x + 20.0, side.y + 12.0, side.w - 40.0, 20.0),
            11.0,
            th.text_dim,
            Font::Semibold,
            Align::Left,
        );
        for (i, &(filter, label, glyph)) in FILTERS.iter().enumerate() {
            let r = self.filter_rect(i);
            let active = self.filter == filter;
            if active {
                s.fill(r, th.selection, 7.0);
            } else if hover == Hit::Filter(i) {
                s.fill(r, th.hover, 7.0);
            }
            let color = if active { th.text } else { th.text_dim };
            let icon_color = if active { th.accent } else { th.text_dim };
            s.text(glyph, Rect::new(r.x + 10.0, r.y, 20.0, r.h), 14.0, icon_color, Font::Icon, Align::Center);
            let font = if active { Font::Semibold } else { Font::Regular };
            s.text(label, Rect::new(r.x + 40.0, r.y, r.w - 90.0, r.h), TEXT, color, font, Align::Left);
            let count = self.data.iter().filter(|t| filter.matches(t)).count();
            s.text(count.to_string(), Rect::new(r.right() - 50.0, r.y, 38.0, r.h), TEXT_SMALL, th.text_dim, Font::Regular, Align::Right);
        }
    }

    fn paint_toolbar(&self, s: &mut Scene, hover: Hit) {
        let th = &self.theme;
        let bar = self.toolbar();
        s.fill(bar, th.panel, 0.0);
        s.fill(Rect::new(0.0, bar.bottom() - 1.0, bar.w, 1.0), th.hairline, 0.0);
        for (i, r) in self.button_rects().into_iter().enumerate() {
            let b = &BUTTONS[i];
            let enabled = self.button_enabled(i);
            let primary = i == 0;
            let hot = enabled && hover == Hit::Button(i);
            let down = hot && self.pressed == Hit::Button(i);
            let (fill, fg) = if primary {
                let a = if down { 200 } else if hot { 235 } else { 255 };
                (th.accent.alpha(a), th.on_accent())
            } else if !enabled {
                (Rgba::TRANSPARENT, th.text_dim.alpha(110))
            } else if down {
                (th.hover.alpha(th.hover.3.saturating_mul(3)), th.text)
            } else if hot {
                (th.hover.alpha(th.hover.3.saturating_mul(2)), th.text)
            } else {
                (th.hover, th.text)
            };
            s.fill(r, fill, 8.0);
            s.text(b.icon, Rect::new(r.x + 10.0, r.y, 20.0, r.h), 14.0, fg, Font::Icon, Align::Center);
            let font = if primary { Font::Semibold } else { Font::Regular };
            s.text(b.label, Rect::new(r.x + 36.0, r.y, r.w - 46.0, r.h), TEXT, fg, font, Align::Left);
        }
        let gear = self.settings_rect();
        if hover == Hit::Settings {
            let a = if self.pressed == Hit::Settings { 3 } else { 2 };
            s.fill(gear, th.hover.alpha(th.hover.3.saturating_mul(a)), 8.0);
        }
        s.text(icon::SETTINGS, gear, 15.0, th.text, Font::Icon, Align::Center);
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
        s.text(left, Rect::new(16.0, bar.y, bar.w * 0.6, bar.h), TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);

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
    fn selection_and_commands() {
        let mut v = view();
        let row = |i: usize| (SIDEBAR_W + 50.0, TOOLBAR_H + HEADER_H + ROW_H * i as f32 + 5.0);
        let none = Modifiers::default();
        // Per-torrent buttons do nothing without a selection.
        let pause = v.button_rects()[3];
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
    fn filter_sort_and_scene() {
        let mut v = view();
        let none = Modifiers::default();
        // Sort by name: click the first header.
        let h = v.header();
        click(&mut v, h.x + 20.0, h.y + 5.0, none);
        let names: Vec<_> = v.order.iter().map(|&i| v.data[i].name.clone()).collect();
        assert_eq!(names, ["torrent 1", "torrent 2", "torrent 3"]);
        click(&mut v, h.x + 20.0, h.y + 5.0, none);
        assert_eq!(v.data[v.order[0]].name, "torrent 3");

        // Filter to seeding.
        let f = v.filter_rect(2);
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
