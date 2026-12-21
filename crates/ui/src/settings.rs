//! The Settings page. It is generated from `ferrite_config::FIELDS`, so a
//! new setting shows up here (and in the config file and the agent API) by
//! adding one entry there.
//!
//! Like the main view this is pure state: it never touches the config
//! itself. Edits come out as [`PageAction::Set`]; the shell applies them and
//! hands back the resulting configuration with [`SettingsPage::set_config`].

use ferrite_config::{Config, FIELDS, Field, Kind, SECTIONS};

use crate::edit::TextEdit;
use crate::scene::{Align, Font, Rect, Rgba, Scene, Text};
use crate::view::{Key, Modifiers, Theme};

const ROW_H: f32 = 66.0;
const NAV_ROW_H: f32 = 34.0;
const CONTENT_MAX_W: f32 = 780.0;
const PAD: f32 = 28.0;
const TITLE_H: f32 = 64.0;
const FIELD_H: f32 = 32.0;
const TEXT: f32 = 13.0;
const TEXT_SMALL: f32 = 12.0;
/// Rough advance of one character at 13 px, for fitting text being edited.

mod icon {
    pub const BACK: char = '\u{E72B}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const COPY: char = '\u{E8C8}';
    pub const SEARCH: char = '\u{E721}';
    pub const SECTIONS: [char; 10] = ['\u{E896}', '\u{E774}', '\u{E8AB}', '\u{EC4A}', '\u{E72D}', '\u{E790}', '\u{E99A}', '\u{E71B}', '\u{E8F1}', '\u{EB41}'];
}

#[derive(Clone, PartialEq, Debug)]
pub enum PageAction {
    None,
    Redraw,
    /// Leave the settings page.
    Close,
    /// The user changed a setting; the value is unvalidated text.
    Set { key: &'static str, value: String },
    /// Show a native folder picker for this path setting.
    Browse { key: &'static str },
    CopyText(String),
    OpenConfigFile,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    None,
    Back,
    Search,
    Section(usize),
    /// Index into `FIELDS`: the toggle, or the text box.
    Control(usize),
    /// One segment of a choice.
    Option(usize, usize),
    Browse(usize),
    CopyAgentCommand,
    OpenConfig,
}

struct Edit {
    field: usize,
    text: TextEdit,
}

pub struct SettingsPage {
    config: Config,
    section: usize,
    scroll: f32,
    edit: Option<Edit>,
    /// Shows the settings that mention this, from every section.
    search: TextEdit,
    search_focus: bool,
    /// What the list was last scrolled for.
    searched: String,
    /// A rejected value: the field and why.
    error: Option<(usize, String)>,
    pressed: Hit,
    /// Shown in the Agents section: how to register Ferrite with an MCP client.
    pub agent_command: String,
    pub config_path: String,
}

/// How a choice reads on its button.
fn title_case(s: &str) -> String {
    match s {
        "tcp" => return "TCP".into(),
        "utp" => return "µTP".into(),
        "socks5" => return "SOCKS5".into(),
        "http" => return "HTTP".into(),
        _ => {}
    }
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Break `text` into at most two lines for a column `width` wide. The scene
/// cannot measure text, so the estimate is on the cautious side; a second
/// line that is still too long is ellipsized when drawn.
fn two_lines(text: &str, width: f32) -> (&str, Option<&str>) {
    let fit = (width / 6.6).max(12.0) as usize;
    if text.chars().count() <= fit {
        return (text, None);
    }
    let cut = text.char_indices().take(fit + 1).filter(|(_, c)| *c == ' ').map(|(i, _)| i).last();
    match cut {
        Some(cut) => (&text[..cut], Some(&text[cut + 1..])),
        None => (text, None),
    }
}

impl SettingsPage {
    pub fn new(config: Config) -> SettingsPage {
        SettingsPage {
            config,
            section: 0,
            scroll: 0.0,
            edit: None,
            search: TextEdit::default(),
            search_focus: false,
            searched: String::new(),
            error: None,
            pressed: Hit::None,
            agent_command: String::new(),
            config_path: String::new(),
        }
    }

    /// The configuration changed (by us, by an agent, or by a file edit).
    pub fn set_config(&mut self, config: Config) -> bool {
        let changed = self.config != config;
        self.config = config;
        changed
    }

    pub fn show_error(&mut self, key: &str, message: String) {
        if let Some(i) = FIELDS.iter().position(|f| f.key == key) {
            self.error = Some((i, message));
        }
    }

    /// Whether typed characters should be routed here.
    pub fn editing(&self) -> bool {
        self.edit.is_some() || self.search_focus
    }

    /// What is searched for, in lower case; empty when nothing is.
    fn query(&self) -> String {
        self.search.text().trim().to_lowercase()
    }

    fn section_title(f: &Field) -> &'static str {
        SECTIONS.iter().find(|(id, _)| *id == f.section()).map_or("", |s| s.1)
    }

    /// The settings that show: those of the section, or with a search
    /// those from any section that mention every word of it.
    fn fields(&self) -> impl Iterator<Item = (usize, &'static Field)> + '_ {
        let id = SECTIONS[self.section].0;
        let query = self.query();
        FIELDS.iter().enumerate().filter(move |(_, f)| {
            if query.is_empty() {
                return f.section() == id;
            }
            let hay = format!("{} {} {} {}", f.label, f.help, f.key, Self::section_title(f)).to_lowercase();
            query.split_whitespace().all(|word| hay.contains(word))
        })
    }

    fn is_agents(&self) -> bool {
        SECTIONS[self.section].0 == "agents" && self.query().is_empty()
    }

    /// Put the caret in the search field.
    pub fn focus_search(&mut self) -> bool {
        self.edit = None;
        self.search_focus = true;
        self.search.select_all();
        true
    }

    /// The search may have changed: start its results from the top.
    pub fn sync(&mut self) {
        let query = self.query();
        if query != self.searched {
            self.searched = query;
            self.scroll = 0.0;
        }
    }

    // ---- layout ----------------------------------------------------------

    fn content(&self, area: Rect) -> Rect {
        Rect::new(area.x + PAD, area.y, (area.w - 2.0 * PAD).min(CONTENT_MAX_W).max(200.0), area.h)
    }

    /// What is written under a row's label: its help, or what is wrong
    /// with the value just entered.
    fn row_help(&self, i: usize, f: &Field) -> (String, bool) {
        match self.error.as_ref().filter(|(e, _)| *e == i) {
            Some((_, message)) => (message.clone(), true),
            None => (f.help.to_string(), false),
        }
    }

    /// Width of the label and help column of a row.
    fn text_width(&self, content: Rect, f: &Field) -> f32 {
        self.control_rect(Rect::new(content.x, 0.0, content.w, ROW_H), f).x - content.x - 20.0
    }

    /// A row is taller when its help needs a second line.
    fn row_height(&self, content: Rect, i: usize, f: &Field) -> f32 {
        let (help, _) = self.row_help(i, f);
        if two_lines(&help, self.text_width(content, f)).1.is_some() { ROW_H + 16.0 } else { ROW_H }
    }

    fn rows_height(&self, content: Rect) -> f32 {
        self.fields().map(|(i, f)| self.row_height(content, i, f)).sum()
    }

    fn content_height(&self, area: Rect) -> f32 {
        TITLE_H + self.rows_height(self.content(area)) + if self.is_agents() { 150.0 } else { 0.0 } + 70.0
    }

    fn max_scroll(&self, area: Rect) -> f32 {
        (self.content_height(area) - area.h).max(0.0)
    }

    fn nav_rect(&self, nav: Rect, i: usize) -> Rect {
        Rect::new(nav.x + 8.0, nav.y + 40.0 + i as f32 * NAV_ROW_H, nav.w - 16.0, NAV_ROW_H - 2.0)
    }

    fn row_rect(&self, area: Rect, row: usize) -> Rect {
        let c = self.content(area);
        let mut heights = self.fields().map(|(i, f)| self.row_height(c, i, f));
        let above: f32 = heights.by_ref().take(row).sum();
        Rect::new(c.x, c.y + TITLE_H + above - self.scroll, c.w, heights.next().unwrap_or(ROW_H))
    }

    /// The interactive part of a row.
    fn control_rect(&self, row: Rect, f: &Field) -> Rect {
        let mid = row.y + (row.h - FIELD_H) / 2.0;
        match f.kind {
            Kind::Bool => Rect::new(row.right() - 44.0, row.y + (row.h - 24.0) / 2.0, 44.0, 24.0),
            Kind::Int { unit, .. } => {
                let unit_w = if unit.is_empty() { 0.0 } else { 52.0 };
                Rect::new(row.right() - unit_w - 110.0, mid, 110.0, FIELD_H)
            }
            Kind::Float { .. } | Kind::Time => Rect::new(row.right() - 110.0, mid, 110.0, FIELD_H),
            Kind::Path => {
                let w = (row.w * 0.5).clamp(160.0, 340.0);
                Rect::new(row.right() - 96.0 - w, mid, w, FIELD_H)
            }
            Kind::Text => {
                let w = (row.w * 0.56).clamp(160.0, 436.0);
                Rect::new(row.right() - w, mid, w, FIELD_H)
            }
            Kind::Choice(options) => {
                let w = options.len() as f32 * 84.0;
                Rect::new(row.right() - w, mid, w, FIELD_H)
            }
        }
    }

    fn browse_rect(&self, row: Rect) -> Rect {
        Rect::new(row.right() - 88.0, row.y + (row.h - FIELD_H) / 2.0, 88.0, FIELD_H)
    }

    fn footer_y(&self, area: Rect) -> f32 {
        area.y + TITLE_H + self.rows_height(self.content(area)) - self.scroll
    }

    fn agent_copy_rect(&self, area: Rect) -> Rect {
        let c = self.content(area);
        Rect::new(c.right() - 88.0, self.footer_y(area) + 62.0, 88.0, FIELD_H)
    }

    fn open_config_rect(&self, area: Rect) -> Rect {
        let c = self.content(area);
        let y = self.footer_y(area) + if self.is_agents() { 150.0 } else { 0.0 } + 20.0;
        Rect::new(c.right() - 88.0, y, 88.0, FIELD_H)
    }

    fn back_rect(&self, toolbar: Rect) -> Rect {
        Rect::new(12.0, toolbar.y + 10.0, 92.0, toolbar.h - 20.0)
    }

    fn search_rect(&self, toolbar: Rect) -> Rect {
        let w = (toolbar.w - 250.0).min(280.0);
        if w < 120.0 { Rect::default() } else { Rect::new(toolbar.right() - 12.0 - w, toolbar.y + 10.0, w, toolbar.h - 20.0) }
    }

    fn hit(&self, toolbar: Rect, nav: Rect, area: Rect, x: f32, y: f32) -> Hit {
        if toolbar.contains(x, y) {
            if self.search_rect(toolbar).contains(x, y) {
                return Hit::Search;
            }
            return if self.back_rect(toolbar).contains(x, y) { Hit::Back } else { Hit::None };
        }
        if nav.contains(x, y) {
            return (0..SECTIONS.len()).find(|&i| self.nav_rect(nav, i).contains(x, y)).map_or(Hit::None, Hit::Section);
        }
        if !area.contains(x, y) {
            return Hit::None;
        }
        for (row, (i, f)) in self.fields().enumerate() {
            let r = self.row_rect(area, row);
            let control = self.control_rect(r, f);
            if let Kind::Path = f.kind {
                if self.browse_rect(r).contains(x, y) {
                    return Hit::Browse(i);
                }
            }
            if control.contains(x, y) {
                return match f.kind {
                    Kind::Choice(options) => {
                        let n = ((x - control.x) / (control.w / options.len() as f32)) as usize;
                        Hit::Option(i, n.min(options.len() - 1))
                    }
                    _ => Hit::Control(i),
                };
            }
            // The whole row toggles a switch, like a native settings list.
            if f.kind == Kind::Bool && r.contains(x, y) {
                return Hit::Control(i);
            }
        }
        if self.is_agents() && self.agent_copy_rect(area).contains(x, y) {
            return Hit::CopyAgentCommand;
        }
        if self.open_config_rect(area).contains(x, y) {
            return Hit::OpenConfig;
        }
        Hit::None
    }

    // ---- input -----------------------------------------------------------

    /// Finish the edit in progress, if any, and report the new value.
    fn commit(&mut self) -> PageAction {
        let Some(edit) = self.edit.take() else { return PageAction::None };
        let f = &FIELDS[edit.field];
        let mut text = edit.text.text().trim().to_string();
        if text.is_empty() && matches!(f.kind, Kind::Int { .. } | Kind::Float { .. }) {
            text = "0".into();
        }
        if self.config.get(f.key).as_deref() == Some(text.as_str()) {
            return PageAction::Redraw;
        }
        PageAction::Set { key: f.key, value: text }
    }

    pub fn mouse_down(&mut self, toolbar: Rect, nav: Rect, area: Rect, x: f32, y: f32) -> PageAction {
        let hit = self.hit(toolbar, nav, area, x, y);
        self.pressed = hit;
        self.error = None;
        self.search_focus = hit == Hit::Search;
        if self.search_focus {
            self.search.press(x, false);
        }
        // Clicking a text box starts editing it; clicking anywhere else
        // finishes the edit in progress.
        if let Hit::Control(i) = hit {
            if FIELDS[i].kind != Kind::Bool {
                if let Some(e) = self.edit.as_mut().filter(|e| e.field == i) {
                    e.text.press(x, false);
                    return PageAction::Redraw;
                }
                let done = self.commit();
                let mut text = self.config.get(FIELDS[i].key).unwrap_or_default();
                // "0" means unlimited; typing a limit should not start with it.
                if text == "0" && matches!(FIELDS[i].kind, Kind::Int { zero: Some(_), .. }) {
                    text.clear();
                }
                let mut text = TextEdit::new(text);
                text.press(x, false);
                self.edit = Some(Edit { field: i, text });
                return if done == PageAction::None { PageAction::Redraw } else { done };
            }
        }
        match self.commit() {
            PageAction::None => PageAction::Redraw,
            done => done,
        }
    }

    pub fn mouse_up(&mut self, toolbar: Rect, nav: Rect, area: Rect, x: f32, y: f32) -> PageAction {
        let pressed = std::mem::replace(&mut self.pressed, Hit::None);
        if pressed != self.hit(toolbar, nav, area, x, y) {
            return PageAction::Redraw;
        }
        match pressed {
            Hit::Back => PageAction::Close,
            Hit::Section(i) => {
                // Leaving the search for a section.
                self.search.set("");
                self.searched.clear();
                self.section = i;
                self.scroll = 0.0;
                PageAction::Redraw
            }
            Hit::Control(i) if FIELDS[i].kind == Kind::Bool => {
                let on = self.config.get(FIELDS[i].key).as_deref() == Some("true");
                PageAction::Set { key: FIELDS[i].key, value: (!on).to_string() }
            }
            Hit::Option(i, n) => match FIELDS[i].kind {
                Kind::Choice(options) => PageAction::Set { key: FIELDS[i].key, value: options[n].to_string() },
                _ => PageAction::None,
            },
            Hit::Browse(i) => PageAction::Browse { key: FIELDS[i].key },
            Hit::CopyAgentCommand => PageAction::CopyText(self.agent_command.clone()),
            Hit::OpenConfig => PageAction::OpenConfigFile,
            _ => PageAction::Redraw,
        }
    }

    pub fn wheel(&mut self, area: Rect, lines: f32) -> bool {
        let before = self.scroll;
        self.scroll = (self.scroll + lines * 40.0).clamp(0.0, self.max_scroll(area));
        before != self.scroll
    }

    pub fn clamp_scroll(&mut self, area: Rect) {
        self.scroll = self.scroll.clamp(0.0, self.max_scroll(area));
    }

    pub fn key(&mut self, key: Key) -> PageAction {
        match (key, &mut self.edit) {
            (Key::Escape, Some(_)) => {
                self.edit = None;
                PageAction::Redraw
            }
            // Escape first leaves a search, then the page.
            (Key::Escape, None) if self.search_focus || !self.search.text().is_empty() => {
                self.search.set("");
                self.search_focus = false;
                self.sync();
                PageAction::Redraw
            }
            (Key::Escape, None) => PageAction::Close,
            (Key::Enter | Key::Tab, None) if self.search_focus => {
                self.search_focus = false;
                PageAction::Redraw
            }
            (Key::Enter, Some(_)) => match self.commit() {
                PageAction::None => PageAction::Redraw,
                done => done,
            },
            // The view sends editing keys to `edit_mut` itself, with their
            // modifiers; this is for a caller that does not.
            (key, Some(edit)) => {
                if edit.text.key(key, Modifiers::default()) { PageAction::Redraw } else { PageAction::None }
            }
            _ => PageAction::None,
        }
    }

    /// The text being edited, for the keys and the pointer that edit it.
    pub fn edit_mut(&mut self) -> Option<&mut TextEdit> {
        match &mut self.edit {
            Some(e) => Some(&mut e.text),
            None => self.search_focus.then_some(&mut self.search),
        }
    }

    pub fn edit(&self) -> Option<&TextEdit> {
        match &self.edit {
            Some(e) => Some(&e.text),
            None => self.search_focus.then_some(&self.search),
        }
    }

    /// Typed or pasted text for the field being edited.
    pub fn text_input(&mut self, text: &str) -> bool {
        let Some(edit) = &mut self.edit else {
            if !self.search_focus {
                return false;
            }
            let changed = self.search.insert(text, 100);
            self.sync();
            return changed;
        };
        let kind = FIELDS[edit.field].kind;
        // Only what the kind of value can hold, and one separator at most.
        let mut separated = match kind {
            Kind::Float { .. } => edit.text.text().contains(['.', ',']),
            Kind::Time => edit.text.text().contains(':'),
            _ => false,
        };
        let typed: String = text
            .chars()
            .filter(|&c| match kind {
                Kind::Int { .. } => c.is_ascii_digit(),
                Kind::Float { .. } | Kind::Time => {
                    let separator = if matches!(kind, Kind::Time) { c == ':' } else { c == '.' || c == ',' };
                    c.is_ascii_digit() || (separator && !std::mem::replace(&mut separated, true))
                }
                _ => true,
            })
            .collect();
        let limit = if matches!(kind, Kind::Path | Kind::Text) { 1024 } else { 9 };
        edit.text.insert(&typed, limit)
    }

    // ---- painting --------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn paint(&self, s: &mut Scene, th: &Theme, toolbar: Rect, nav: Rect, area: Rect, mouse: Option<(f32, f32)>) {
        let hover = mouse.map_or(Hit::None, |(x, y)| self.hit(toolbar, nav, area, x, y));
        self.paint_content(s, th, area, hover);

        // Navigation.
        s.fill(nav, th.panel, 0.0);
        s.fill(Rect::new(nav.right() - 1.0, nav.y, 1.0, nav.h), th.hairline, 0.0);
        s.text("SETTINGS", Rect::new(nav.x + 20.0, nav.y + 12.0, nav.w - 40.0, 20.0), 11.0, th.text_dim, Font::Semibold, Align::Left);
        for (i, (_, title)) in SECTIONS.iter().enumerate() {
            let r = self.nav_rect(nav, i);
            let active = self.section == i && self.query().is_empty();
            if active {
                s.fill(r, th.selection, 7.0);
            } else if hover == Hit::Section(i) {
                s.fill(r, th.hover, 7.0);
            }
            let (color, tint, font) =
                if active { (th.text, th.accent, Font::Semibold) } else { (th.text_dim, th.text_dim, Font::Regular) };
            s.text(icon::SECTIONS[i], Rect::new(r.x + 10.0, r.y, 20.0, r.h), 14.0, tint, Font::Icon, Align::Center);
            s.text(*title, Rect::new(r.x + 40.0, r.y, r.w - 48.0, r.h), TEXT, color, font, Align::Left);
        }

        // Toolbar.
        s.fill(toolbar, th.panel, 0.0);
        s.fill(Rect::new(0.0, toolbar.bottom() - 1.0, toolbar.w, 1.0), th.hairline, 0.0);
        let back = self.back_rect(toolbar);
        let a = if hover == Hit::Back { 2 } else { 1 };
        s.fill(back, th.hover.alpha(th.hover.3.saturating_mul(a)), 8.0);
        s.text(icon::BACK, Rect::new(back.x + 10.0, back.y, 20.0, back.h), 13.0, th.text, Font::Icon, Align::Center);
        s.text("Back", Rect::new(back.x + 36.0, back.y, back.w - 44.0, back.h), TEXT, th.text, Font::Regular, Align::Left);
        let field = self.search_rect(toolbar);
        s.text("Settings", Rect::new(back.right() + 18.0, toolbar.y, (field.x - back.right() - 30.0).clamp(0.0, 300.0), toolbar.h), 15.0, th.text, Font::Semibold, Align::Left);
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
            let inner = Rect::new(field.x + 32.0, field.y, field.w - 42.0, field.h);
            match (self.search_focus, self.search.text().is_empty()) {
                (true, _) => s.edit(self.search.text(), inner, None, TEXT, th.text, Align::Left, self.search.caret(th.text, th.selection())),
                (false, true) => s.text("Search settings", inner, TEXT, th.text_dim, Font::Regular, Align::Left),
                (false, false) => s.text(self.search.text(), inner, TEXT, th.text, Font::Regular, Align::Left),
            }
        }
    }

    fn button(&self, s: &mut Scene, th: &Theme, r: Rect, glyph: char, label: &str, hot: bool, clip: Rect) {
        let a = if hot { 2 } else { 1 };
        s.fill(r, th.hover.alpha(th.hover.3.saturating_mul(a)), 7.0);
        let mut text = |text: String, rect: Rect, size: f32, font: Font, align: Align| {
            s.texts.push(Text { text, rect, clip: Some(clip), size, color: th.text, font, align, caret: None });
        };
        text(glyph.to_string(), Rect::new(r.x + 8.0, r.y, 18.0, r.h), 12.0, Font::Icon, Align::Center);
        text(label.to_string(), Rect::new(r.x + 30.0, r.y, r.w - 36.0, r.h), TEXT_SMALL, Font::Regular, Align::Left);
    }

    fn paint_content(&self, s: &mut Scene, th: &Theme, area: Rect, hover: Hit) {
        let c = self.content(area);
        let clipped = |s: &mut Scene, text: String, rect: Rect, size: f32, color: Rgba, font: Font, align: Align| {
            if !text.is_empty() && rect.w > 0.0 {
                s.texts.push(Text { text, rect, clip: Some(area), size, color, font, align, caret: None });
            }
        };
        let query = self.query();
        let found = self.fields().next().is_some();
        let title = match (query.is_empty(), found) {
            (true, _) => SECTIONS[self.section].1.to_string(),
            (false, true) => format!("Settings that mention \u{201C}{}\u{201D}", self.search.text().trim()),
            (false, false) => "Nothing found".to_string(),
        };
        if !found {
            clipped(s, "No setting's name or description contains what you searched for.".into(), Rect::new(c.x, c.y + TITLE_H - self.scroll, c.w, 20.0), TEXT, th.text_dim, Font::Regular, Align::Left);
        }
        clipped(
            s,
            title,
            Rect::new(c.x, c.y + 16.0 - self.scroll, c.w, 36.0),
            20.0,
            th.text,
            Font::Semibold,
            Align::Left,
        );

        for (row, (i, f)) in self.fields().enumerate() {
            let r = self.row_rect(area, row);
            if r.bottom() < area.y || r.y > area.bottom() {
                continue;
            }
            if row > 0 {
                s.fill(Rect::new(r.x, r.y, r.w, 1.0), th.hairline, 0.0);
            }
            let control = self.control_rect(r, f);
            let text_w = control.x - r.x - 20.0;

            let label_w = (f.label.len() as f32 * 7.4 + 8.0).min(text_w);
            clipped(s, f.label.to_string(), Rect::new(r.x, r.y + 13.0, label_w, 20.0), TEXT, th.text, Font::Regular, Align::Left);
            let mut after = r.x + label_w + 4.0;
            if f.restart {
                let badge = Rect::new(after, r.y + 14.0, 66.0, 18.0);
                if badge.right() < control.x - 8.0 {
                    s.fill(badge, th.amber.alpha(36), 9.0);
                    clipped(s, "Restart".into(), badge, 11.0, th.amber, Font::Semibold, Align::Center);
                    after = badge.right() + 8.0;
                }
            }
            // A search finds settings from anywhere: say where each one lives.
            if !query.is_empty() {
                let place = Rect::new(after + 4.0, r.y + 13.0, (control.x - after - 16.0).max(0.0), 20.0);
                clipped(s, Self::section_title(f).to_string(), place, TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);
            }
            let (help, wrong) = self.row_help(i, f);
            let help_color = if wrong { th.red } else { th.text_dim };
            let (first, second) = two_lines(&help, text_w);
            clipped(s, first.to_string(), Rect::new(r.x, r.y + 34.0, text_w, 18.0), TEXT_SMALL, help_color, Font::Regular, Align::Left);
            if let Some(second) = second {
                clipped(s, second.to_string(), Rect::new(r.x, r.y + 50.0, text_w, 18.0), TEXT_SMALL, help_color, Font::Regular, Align::Left);
            }

            let value = self.config.get(f.key).unwrap_or_default();
            let editing = self.edit.as_ref().filter(|e| e.field == i);
            match f.kind {
                Kind::Bool => {
                    let on = value == "true";
                    let hot = hover == Hit::Control(i);
                    let track = if on { th.accent.alpha(if hot { 235 } else { 255 }) } else { th.track.alpha(th.track.3.saturating_mul(if hot { 3 } else { 2 })) };
                    s.fill(control, track, 12.0);
                    let knob_x = if on { control.right() - 21.0 } else { control.x + 3.0 };
                    s.fill(Rect::new(knob_x, control.y + 3.0, 18.0, 18.0), Rgba::hex(0xFFFFFF), 9.0);
                }
                Kind::Choice(options) => {
                    s.fill(control, th.track, 8.0);
                    let w = control.w / options.len() as f32;
                    for (n, option) in options.iter().enumerate() {
                        let seg = Rect::new(control.x + n as f32 * w, control.y, w, control.h).inset(2.0, 2.0);
                        let active = *option == value;
                        if active {
                            s.fill(seg, th.accent, 6.0);
                        } else if hover == Hit::Option(i, n) {
                            s.fill(seg, th.hover, 6.0);
                        }
                        let (color, font) = if active { (th.on_accent(), Font::Semibold) } else { (th.text, Font::Regular) };
                        clipped(s, title_case(option), seg, TEXT_SMALL, color, font, Align::Center);
                    }
                }
                Kind::Int { .. } | Kind::Float { .. } | Kind::Path | Kind::Text | Kind::Time => {
                    let border = if editing.is_some() {
                        th.accent
                    } else if hover == Hit::Control(i) {
                        th.text_dim
                    } else {
                        th.hairline.alpha(th.hairline.3.saturating_mul(3))
                    };
                    s.stroke(control, th.track.alpha(th.track.3 / 2), 7.0, if editing.is_some() { 1.5 } else { 1.0 }, border);
                    let inner = control.inset(10.0, 0.0);
                    let numeric = !matches!(f.kind, Kind::Path | Kind::Text);
                    let align = if numeric { Align::Right } else { Align::Left };
                    match (editing, f.kind) {
                        (Some(edit), _) => s.edit(edit.text.text(), inner, Some(area), TEXT, th.text, align, edit.text.caret(th.text, th.selection())),
                        (None, Kind::Int { zero: Some(zero), .. }) if value == "0" => clipped(s, zero.to_string(), inner, TEXT, th.text_dim, Font::Regular, align),
                        _ => clipped(s, value.clone(), inner, TEXT, th.text, Font::Regular, align),
                    }
                    if let Kind::Int { unit, .. } = f.kind {
                        clipped(s, unit.to_string(), Rect::new(control.right() + 8.0, control.y, 44.0, control.h), TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);
                    }
                    if f.kind == Kind::Path {
                        self.button(s, th, self.browse_rect(r), icon::FOLDER, "Browse", hover == Hit::Browse(i), area);
                    }
                }
            }
        }

        let mut y = self.footer_y(area);
        s.fill(Rect::new(c.x, y, c.w, 1.0), th.hairline, 0.0);
        if self.is_agents() {
            clipped(s, "Connect an AI agent".into(), Rect::new(c.x, y + 14.0, c.w, 20.0), TEXT, th.text, Font::Semibold, Align::Left);
            clipped(
                s,
                "Ferrite speaks the Model Context Protocol. Register it with your agent, for example Claude Code:".into(),
                Rect::new(c.x, y + 36.0, c.w, 18.0),
                TEXT_SMALL,
                th.text_dim,
                Font::Regular,
                Align::Left,
            );
            let copy = self.agent_copy_rect(area);
            let code = Rect::new(c.x, copy.y, c.w - 96.0, FIELD_H);
            s.fill(code, th.track.alpha(th.track.3 / 2), 7.0);
            clipped(s, self.agent_command.clone(), code.inset(10.0, 0.0), TEXT_SMALL, th.text, Font::Regular, Align::Left);
            self.button(s, th, copy, icon::COPY, "Copy", hover == Hit::CopyAgentCommand, area);
            clipped(
                s,
                "Agents can list, add, pause, resume and remove torrents and change these settings.".into(),
                Rect::new(c.x, y + 104.0, c.w, 18.0),
                TEXT_SMALL,
                th.text_dim,
                Font::Regular,
                Align::Left,
            );
            y += 150.0;
            s.fill(Rect::new(c.x, y, c.w, 1.0), th.hairline, 0.0);
        }
        let open = self.open_config_rect(area);
        clipped(s, "Configuration file".into(), Rect::new(c.x, y + 14.0, c.w - 100.0, 20.0), TEXT, th.text, Font::Regular, Align::Left);
        clipped(s, self.config_path.clone(), Rect::new(c.x, y + 34.0, c.w - 100.0, 18.0), TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);
        self.button(s, th, open, icon::FOLDER, "Open", hover == Hit::OpenConfig, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOOLBAR: Rect = Rect { x: 0.0, y: 0.0, w: 1100.0, h: 52.0 };
    const NAV: Rect = Rect { x: 0.0, y: 52.0, w: 200.0, h: 600.0 };
    const AREA: Rect = Rect { x: 200.0, y: 52.0, w: 900.0, h: 600.0 };

    fn click(p: &mut SettingsPage, at: impl Fn(&SettingsPage) -> Rect) -> PageAction {
        let r = at(p);
        let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        let down = p.mouse_down(TOOLBAR, NAV, AREA, x, y);
        match p.mouse_up(TOOLBAR, NAV, AREA, x, y) {
            PageAction::Redraw | PageAction::None => down,
            up => up,
        }
    }

    fn control(p: &SettingsPage, key: &str) -> Rect {
        let (row, (_, f)) = p.fields().enumerate().find(|(_, (_, f))| f.key == key).unwrap();
        p.control_rect(p.row_rect(AREA, row), f)
    }

    #[test]
    fn a_search_finds_settings_in_every_section() {
        let mut p = SettingsPage::new(Config::default());
        assert!(!p.editing());
        assert_eq!(click(&mut p, |p| p.search_rect(TOOLBAR)), PageAction::Redraw);
        assert!(p.editing());
        assert!(p.text_input("Limit"));
        let sections: std::collections::HashSet<&str> = p.fields().map(|(_, f)| f.section()).collect();
        assert!(sections.len() > 1, "{sections:?}");
        assert!(p.fields().all(|(_, f)| format!("{} {} {}", f.label, f.help, f.key).to_lowercase().contains("limit")));

        // Every word has to be there, and what is found can be changed in place.
        p.text_input(" alternative");
        assert!(p.fields().any(|(_, f)| f.key == "speed.use_alt_limits"));
        assert!(p.fields().all(|(_, f)| f.section() == "speed"));
        assert_eq!(
            click(&mut p, |p| control(p, "speed.use_alt_limits")),
            PageAction::Set { key: "speed.use_alt_limits", value: "true".into() }
        );
        assert!(!p.editing());

        // Nothing found is said, not shown as an empty page.
        p.focus_search();
        p.text_input("zzzz");
        assert_eq!(p.fields().count(), 0);
        let mut s = Scene::new(Rgba::TRANSPARENT);
        p.paint(&mut s, &Theme::dark(), TOOLBAR, NAV, AREA, None);
        assert!(s.texts.iter().any(|t| t.text == "Nothing found"));

        // Escape leaves the search before it leaves the page; so does picking a section.
        assert_eq!(p.key(Key::Escape), PageAction::Redraw);
        assert!(!p.editing());
        assert!(p.fields().all(|(_, f)| f.section() == "downloads"));
        assert_eq!(p.key(Key::Escape), PageAction::Close);
        p.focus_search();
        p.text_input("port");
        click(&mut p, |p| p.nav_rect(NAV, 3));
        assert!(p.fields().all(|(_, f)| f.section() == "speed"));
    }

    #[test]
    fn toggles_choices_and_text() {
        let mut p = SettingsPage::new(Config::default());
        assert_eq!(
            click(&mut p, |p| control(p, "downloads.start_paused")),
            PageAction::Set { key: "downloads.start_paused", value: "true".into() }
        );

        // Speed section: type a limit and commit with Enter.
        assert_eq!(click(&mut p, |p| p.nav_rect(NAV, 3)), PageAction::Redraw);
        assert_eq!(click(&mut p, |p| control(p, "speed.download_limit")), PageAction::Redraw);
        assert!(p.editing());
        assert_eq!(p.key(Key::Backspace), PageAction::Redraw); // clears the "0"
        assert!(p.text_input("20x48"));
        assert_eq!(p.key(Key::Enter), PageAction::Set { key: "speed.download_limit", value: "2048".into() });
        assert!(!p.editing());

        // Clicking another field commits the one being edited.
        click(&mut p, |p| control(p, "speed.upload_limit"));
        p.text_input("5");
        assert_eq!(
            p.mouse_down(TOOLBAR, NAV, AREA, 900.0, 600.0),
            PageAction::Set { key: "speed.upload_limit", value: "5".into() }
        );

        // Escape cancels an edit, then leaves the page.
        click(&mut p, |p| control(p, "speed.upload_limit"));
        assert_eq!(p.key(Key::Escape), PageAction::Redraw);
        assert_eq!(p.key(Key::Escape), PageAction::Close);

        click(&mut p, |p| p.nav_rect(NAV, 5));
        let theme = control(&p, "interface.theme");
        let light = Rect::new(theme.x + theme.w * 5.0 / 6.0 - 2.0, theme.y, 4.0, theme.h);
        assert_eq!(click(&mut p, |_| light), PageAction::Set { key: "interface.theme", value: "light".into() });
        assert_eq!(click(&mut p, |p| p.back_rect(TOOLBAR)), PageAction::Close);
    }

    #[test]
    fn every_section_paints() {
        let mut p = SettingsPage::new(Config::default());
        p.agent_command = "claude mcp add ferrite -- ferrite-cli mcp".into();
        for i in 0..SECTIONS.len() {
            p.section = i;
            let mut s = Scene::new(Rgba::hex(0));
            p.paint(&mut s, &Theme::dark(), TOOLBAR, NAV, AREA, Some((500.0, 300.0)));
            assert!(s.texts.iter().any(|t| t.text == SECTIONS[i].1));
            assert!(p.fields().count() > 0);
        }
    }
}
