//! A modal sheet made of rows of simple controls: labels, text fields,
//! buttons and check boxes. The details, labels and RSS panels are built
//! from it, so they look and behave alike on every platform.
//!
//! The sheet owns what is transient (scroll position, the field being
//! edited, what is pressed). Its owner supplies the rows and reacts to
//! [`SheetEvent`]s; it never changes anything itself.

use std::collections::HashMap;

use crate::edit::TextEdit;
use crate::scene::{Align, Font, Rect, Rgba, Scene, Text};
use crate::view::{Key, Modifiers, Theme};

const PAD: f32 = 24.0;
const HEADER_H: f32 = 66.0;
const FOOTER_H: f32 = 66.0;
const ROW_H: f32 = 38.0;
const FIELD_H: f32 = 32.0;
const GAP: f32 = 8.0;
const TEXT: f32 = 13.0;
const TEXT_SMALL: f32 = 12.0;
/// Rough advance of one character, for fitting and wrapping text the scene cannot measure.
const CHAR_W_SMALL: f32 = 6.3;

const CHECK: char = '\u{E73E}';

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Width {
    Fixed(f32),
    /// A share of what the fixed cells leave over.
    Flex(f32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Normal,
    Dim,
    Good,
    Bad,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Plain,
    Primary,
    Danger,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Cell {
    Label { text: String, tone: Tone, align: Align, small: bool },
    /// A one-line text field. Fields whose id starts with `new.` are for
    /// adding things: they empty again once their text has been reported.
    Field { id: String, value: String, placeholder: String },
    Button { id: String, label: String, style: Style, enabled: bool },
    Check { id: String, on: bool },
    /// A small borderless button showing one icon.
    Icon { id: String, glyph: char },
    Empty,
}

impl Cell {
    pub fn label(text: impl Into<String>) -> Cell {
        Cell::Label { text: text.into(), tone: Tone::Normal, align: Align::Left, small: false }
    }
    pub fn dim(text: impl Into<String>) -> Cell {
        Cell::Label { text: text.into(), tone: Tone::Dim, align: Align::Left, small: false }
    }
    /// The small grey text above a field or column.
    pub fn caption(text: impl Into<String>) -> Cell {
        Cell::Label { text: text.into(), tone: Tone::Dim, align: Align::Left, small: true }
    }
    pub fn toned(text: impl Into<String>, tone: Tone, align: Align) -> Cell {
        Cell::Label { text: text.into(), tone, align, small: true }
    }
    pub fn field(id: impl Into<String>, value: impl Into<String>, placeholder: &str) -> Cell {
        Cell::Field { id: id.into(), value: value.into(), placeholder: placeholder.into() }
    }
    pub fn button(id: impl Into<String>, label: &str) -> Cell {
        Cell::Button { id: id.into(), label: label.into(), style: Style::Plain, enabled: true }
    }
    pub fn styled(id: impl Into<String>, label: &str, style: Style, enabled: bool) -> Cell {
        Cell::Button { id: id.into(), label: label.into(), style, enabled }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Item {
    /// A section title.
    Heading(String),
    /// A fact: what it is, then its value. Closer together than rows of controls.
    Fact(String, String),
    /// Explanatory text, wrapped over as many lines as it needs.
    Note(String, Tone),
    Row(Vec<(Width, Cell)>),
    Space(f32),
}

#[derive(Clone, PartialEq, Debug)]
pub enum SheetEvent {
    None,
    Redraw,
    /// A button, check box or icon was activated.
    Click(String),
    /// A field was left (or Enter pressed) with different text in it.
    Commit { id: String, value: String },
    /// Escape, with no field being edited.
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Field,
    Button,
    Check,
    Icon,
}

#[derive(Clone, PartialEq, Debug)]
struct Target {
    id: String,
    kind: Kind,
    enabled: bool,
    value: String,
}

struct Edit {
    id: String,
    text: TextEdit,
    original: String,
}

struct Layout {
    panel: Rect,
    body: Rect,
    /// Top of each item, relative to the top of the content.
    tops: Vec<f32>,
    content_h: f32,
}

pub struct Sheet {
    pub title: String,
    pub subtitle: String,
    pub items: Vec<Item>,
    /// Buttons along the bottom edge, right-aligned.
    pub footer: Vec<Cell>,
    pub width: f32,
    scroll: f32,
    edit: Option<Edit>,
    pressed: Option<String>,
    /// What a field shows after its text was reported, until its owner
    /// has caught up and calls [`Sheet::values_loaded`].
    shown: HashMap<String, String>,
}

/// Break `text` into lines of at most `fit` characters, at spaces.
fn wrap(text: &str, fit: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > fit {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn note_lines(text: &str, width: f32) -> Vec<String> {
    wrap(text, ((width / CHAR_W_SMALL) as usize).max(16))
}

impl Sheet {
    pub fn new(title: impl Into<String>, width: f32) -> Sheet {
        Sheet {
            title: title.into(),
            subtitle: String::new(),
            items: Vec::new(),
            footer: Vec::new(),
            width,
            scroll: 0.0,
            edit: None,
            pressed: None,
            shown: HashMap::new(),
        }
    }

    /// Fresh data has arrived: fields show their rows' values again.
    pub fn values_loaded(&mut self) {
        self.shown.clear();
    }

    /// Whether typed characters belong to a field right now.
    pub fn editing(&self) -> bool {
        self.edit.is_some()
    }

    /// Put text into a field as if it had been typed and confirmed.
    pub fn show_value(&mut self, id: &str, value: String) {
        self.shown.insert(id.to_string(), value);
    }

    // ---- layout ----------------------------------------------------------

    fn item_height(item: &Item, width: f32) -> f32 {
        match item {
            Item::Heading(_) => 34.0,
            Item::Fact(..) => 26.0,
            Item::Note(text, _) => note_lines(text, width).len().max(1) as f32 * 17.0 + 8.0,
            Item::Row(_) => ROW_H,
            Item::Space(h) => *h,
        }
    }

    fn layout(&self, w: f32, h: f32) -> Layout {
        let pw = self.width.min(w - 40.0).max(320.0);
        let inner = pw - 2.0 * PAD;
        let mut tops = Vec::with_capacity(self.items.len());
        let mut y = 0.0;
        for item in &self.items {
            tops.push(y);
            y += Self::item_height(item, inner);
        }
        let content_h = y + 8.0;
        let ph = (HEADER_H + content_h + FOOTER_H).min(h - 40.0).max(220.0);
        let panel = Rect::new(((w - pw) / 2.0).round(), ((h - ph) / 2.0).round(), pw, ph);
        let body = Rect::new(panel.x + PAD, panel.y + HEADER_H, inner, ph - HEADER_H - FOOTER_H);
        Layout { panel, body, tops, content_h }
    }

    fn max_scroll(l: &Layout) -> f32 {
        (l.content_h - l.body.h).max(0.0)
    }

    /// The rectangle of each cell in a row.
    fn cells(row: Rect, cells: &[(Width, Cell)]) -> Vec<Rect> {
        let gaps = GAP * cells.len().saturating_sub(1) as f32;
        let fixed: f32 = cells.iter().map(|(w, _)| if let Width::Fixed(f) = w { *f } else { 0.0 }).sum();
        let flex: f32 = cells.iter().map(|(w, _)| if let Width::Flex(f) = w { *f } else { 0.0 }).sum();
        let spare = (row.w - gaps - fixed).max(0.0);
        let mut x = row.x;
        cells
            .iter()
            .map(|(w, _)| {
                let cw = match w {
                    Width::Fixed(f) => *f,
                    Width::Flex(f) => spare * f / flex.max(0.001),
                };
                let r = Rect::new(x, row.y, cw, row.h);
                x += cw + GAP;
                r
            })
            .collect()
    }

    fn control(cell: Rect) -> Rect {
        Rect::new(cell.x, cell.y + (cell.h - FIELD_H) / 2.0, cell.w, FIELD_H)
    }

    fn footer_rects(&self, panel: Rect) -> Vec<Rect> {
        let mut x = panel.right() - PAD;
        let mut out: Vec<Rect> = self
            .footer
            .iter()
            .rev()
            .map(|c| {
                let label = if let Cell::Button { label, .. } = c { label.as_str() } else { "" };
                let bw = (label.chars().count() as f32 * 7.4 + 34.0).max(92.0);
                x -= bw;
                let r = Rect::new(x, panel.bottom() - 50.0, bw, 34.0);
                x -= 10.0;
                r
            })
            .collect();
        out.reverse();
        out
    }

    fn target(cell: &Cell, shown: &HashMap<String, String>) -> Option<Target> {
        Some(match cell {
            Cell::Field { id, value, .. } => {
                Target { id: id.clone(), kind: Kind::Field, enabled: true, value: shown.get(id).unwrap_or(value).clone() }
            }
            Cell::Button { id, enabled, .. } => Target { id: id.clone(), kind: Kind::Button, enabled: *enabled, value: String::new() },
            Cell::Check { id, .. } => Target { id: id.clone(), kind: Kind::Check, enabled: true, value: String::new() },
            Cell::Icon { id, .. } => Target { id: id.clone(), kind: Kind::Icon, enabled: true, value: String::new() },
            _ => return None,
        })
    }

    fn hit(&self, w: f32, h: f32, x: f32, y: f32) -> Option<Target> {
        let l = self.layout(w, h);
        for (cell, r) in self.footer.iter().zip(self.footer_rects(l.panel)) {
            if r.contains(x, y) {
                return Self::target(cell, &self.shown);
            }
        }
        if !l.body.contains(x, y) {
            return None;
        }
        for (i, item) in self.items.iter().enumerate() {
            let Item::Row(cells) = item else { continue };
            let row = Rect::new(l.body.x, l.body.y + l.tops[i] - self.scroll, l.body.w, ROW_H);
            if y < row.y || y >= row.bottom() {
                continue;
            }
            for ((_, cell), r) in cells.iter().zip(Self::cells(row, cells)) {
                if r.contains(x, y) {
                    return Self::target(cell, &self.shown);
                }
            }
        }
        None
    }

    /// Every field in order, for moving on with Tab.
    fn fields(&self) -> Vec<Target> {
        self.items
            .iter()
            .filter_map(|i| if let Item::Row(cells) = i { Some(cells) } else { None })
            .flatten()
            .filter_map(|(_, c)| Self::target(c, &self.shown))
            .filter(|t| t.kind == Kind::Field)
            .collect()
    }

    // ---- input -----------------------------------------------------------

    /// Finish the edit in progress and report its text if it changed.
    fn commit(&mut self) -> SheetEvent {
        let Some(edit) = self.edit.take() else { return SheetEvent::None };
        let value = edit.text.text().trim().to_string();
        if value == edit.original.trim() {
            return SheetEvent::Redraw;
        }
        if !edit.id.starts_with("new.") {
            self.shown.insert(edit.id.clone(), value.clone());
        }
        SheetEvent::Commit { id: edit.id, value }
    }

    fn start_edit(&mut self, t: Target) {
        self.edit = Some(Edit { id: t.id, text: TextEdit::new(t.value.clone()), original: t.value });
    }

    /// The text being edited, for the keys and the pointer that edit it.
    pub fn edit_mut(&mut self) -> Option<&mut TextEdit> {
        self.edit.as_mut().map(|e| &mut e.text)
    }

    pub fn edit(&self) -> Option<&TextEdit> {
        self.edit.as_ref().map(|e| &e.text)
    }

    pub fn mouse_down(&mut self, w: f32, h: f32, x: f32, y: f32) -> SheetEvent {
        let hit = self.hit(w, h, x, y);
        self.pressed = hit.as_ref().map(|t| t.id.clone());
        if let Some(t) = hit.filter(|t| t.kind == Kind::Field) {
            if let Some(e) = self.edit.as_mut().filter(|e| e.id == t.id) {
                e.text.press(x, false);
                return SheetEvent::Redraw;
            }
            let done = self.commit();
            self.start_edit(t);
            if let Some(e) = &mut self.edit {
                e.text.press(x, false);
            }
            return if done == SheetEvent::None { SheetEvent::Redraw } else { done };
        }
        match self.commit() {
            SheetEvent::None => SheetEvent::Redraw,
            done => done,
        }
    }

    pub fn mouse_up(&mut self, w: f32, h: f32, x: f32, y: f32) -> SheetEvent {
        let pressed = self.pressed.take();
        let Some(t) = self.hit(w, h, x, y) else { return SheetEvent::Redraw };
        if pressed.as_deref() != Some(t.id.as_str()) || !t.enabled || t.kind == Kind::Field {
            return SheetEvent::Redraw;
        }
        SheetEvent::Click(t.id)
    }

    pub fn wheel(&mut self, w: f32, h: f32, lines: f32) -> bool {
        let before = self.scroll;
        self.scroll = (self.scroll + lines * 40.0).clamp(0.0, Self::max_scroll(&self.layout(w, h)));
        before != self.scroll
    }

    pub fn key(&mut self, key: Key) -> SheetEvent {
        match key {
            Key::Escape if self.edit.is_some() => {
                self.edit = None;
                SheetEvent::Redraw
            }
            Key::Escape => SheetEvent::Close,
            Key::Enter if self.edit.is_some() => match self.commit() {
                SheetEvent::None => SheetEvent::Redraw,
                done => done,
            },
            Key::Enter => {
                let primary = self.footer.iter().find_map(|c| match c {
                    Cell::Button { id, style: Style::Primary, enabled: true, .. } => Some(id.clone()),
                    _ => None,
                });
                primary.map_or(SheetEvent::None, SheetEvent::Click)
            }
            Key::Tab => {
                let Some(current) = self.edit.as_ref().map(|e| e.id.clone()) else { return SheetEvent::None };
                let fields = self.fields();
                let next = fields.iter().position(|t| t.id == current).map(|i| fields[(i + 1) % fields.len()].clone());
                let done = self.commit();
                if let Some(next) = next.filter(|n| n.id != current) {
                    self.start_edit(next);
                    // Tabbing into a field selects what is in it.
                    if let Some(e) = &mut self.edit {
                        e.text.select_all();
                    }
                }
                if done == SheetEvent::None { SheetEvent::Redraw } else { done }
            }
            // The view sends editing keys to `edit_mut` itself, with their
            // modifiers; this is for a caller that does not.
            key => match &mut self.edit {
                Some(e) => {
                    if e.text.key(key, Modifiers::default()) { SheetEvent::Redraw } else { SheetEvent::None }
                }
                None => SheetEvent::None,
            },
        }
    }

    /// Typed or pasted text for the field being edited.
    pub fn text_input(&mut self, text: &str) -> bool {
        self.edit.as_mut().is_some_and(|e| e.text.insert(text, 2048))
    }

    // ---- painting --------------------------------------------------------

    fn tone(th: &Theme, tone: Tone) -> Rgba {
        match tone {
            Tone::Normal => th.text,
            Tone::Dim => th.text_dim,
            Tone::Good => th.green,
            Tone::Bad => th.red,
        }
    }

    fn paint_button(s: &mut Scene, th: &Theme, r: Rect, label: &str, style: Style, enabled: bool, hot: bool, clip: Option<Rect>) {
        let soft = th.hover.alpha(th.hover.3.saturating_mul(if hot { 3 } else { 2 }));
        let (fill, ink, font) = match style {
            _ if !enabled => (th.hover, th.text_dim.alpha(130), Font::Regular),
            Style::Plain => (soft, th.text, Font::Regular),
            Style::Primary => (th.accent.alpha(if hot { 235 } else { 255 }), th.on_accent(), Font::Semibold),
            Style::Danger => {
                let ink = if th.dark { Rgba::hex(0x1B0E08) } else { Rgba::hex(0xFFFFFF) };
                (th.red.alpha(if hot { 235 } else { 255 }), ink, Font::Semibold)
            }
        };
        s.fill(r, fill, 8.0);
        s.texts.push(Text { text: label.to_string(), rect: r.inset(8.0, 0.0), clip, size: TEXT, color: ink, font, align: Align::Center, caret: None });
    }

    fn paint_cell(&self, s: &mut Scene, th: &Theme, cell: &Cell, r: Rect, hover: Option<&str>, clip: Rect) {
        let text = |s: &mut Scene, text: String, rect: Rect, size: f32, color: Rgba, font: Font, align: Align| {
            if !text.is_empty() && rect.w > 0.0 {
                s.texts.push(Text { text, rect, clip: Some(clip), size, color, font, align, caret: None });
            }
        };
        match cell {
            Cell::Label { text: t, tone, align, small } => {
                let size = if *small { TEXT_SMALL } else { TEXT };
                text(s, t.clone(), r, size, Self::tone(th, *tone), Font::Regular, *align);
            }
            Cell::Field { id, value, placeholder } => {
                let c = Self::control(r);
                let editing = self.edit.as_ref().filter(|e| &e.id == id);
                let border = if editing.is_some() {
                    th.accent
                } else if hover == Some(id.as_str()) {
                    th.text_dim
                } else {
                    th.hairline.alpha(th.hairline.3.saturating_mul(3))
                };
                s.stroke(c, th.track.alpha(th.track.3 / 2), 7.0, if editing.is_some() { 1.5 } else { 1.0 }, border);
                let inner = c.inset(10.0, 0.0);
                let value = self.shown.get(id).unwrap_or(value);
                match editing {
                    Some(edit) => s.edit(edit.text.text(), inner, Some(clip), TEXT, th.text, Align::Left, edit.text.caret(th.text, th.selection())),
                    None if value.is_empty() => text(s, placeholder.clone(), inner, TEXT, th.text_dim, Font::Regular, Align::Left),
                    None => text(s, value.clone(), inner, TEXT, th.text, Font::Regular, Align::Left),
                }
            }
            Cell::Button { id, label, style, enabled } => {
                Self::paint_button(s, th, Self::control(r), label, *style, *enabled, *enabled && hover == Some(id.as_str()), Some(clip));
            }
            Cell::Check { id, on } => {
                let b = Rect::new(r.x + 2.0, r.y + (r.h - 16.0) / 2.0, 16.0, 16.0);
                if *on {
                    s.fill(b, th.accent, 4.0);
                    text(s, CHECK.to_string(), b, 10.0, th.on_accent(), Font::Icon, Align::Center);
                } else {
                    let edge = if hover == Some(id.as_str()) { th.text } else { th.text_dim };
                    s.stroke(b, Rgba::TRANSPARENT, 4.0, 1.5, edge);
                }
            }
            Cell::Icon { id, glyph } => {
                let b = Rect::new(r.x + (r.w - 28.0) / 2.0, r.y + (r.h - 28.0) / 2.0, 28.0, 28.0);
                let hot = hover == Some(id.as_str());
                if hot {
                    s.fill(b, th.hover.alpha(th.hover.3.saturating_mul(2)), 7.0);
                }
                text(s, glyph.to_string(), b, 12.0, if hot { th.text } else { th.text_dim }, Font::Icon, Align::Center);
            }
            Cell::Empty => {}
        }
    }

    pub fn paint(&self, s: &mut Scene, th: &Theme, w: f32, h: f32, mouse: Option<(f32, f32)>) {
        let hover = mouse.and_then(|(x, y)| self.hit(w, h, x, y)).map(|t| t.id);
        let hover = hover.as_deref();
        let l = self.layout(w, h);
        let p = l.panel;
        s.fill(Rect::new(0.0, 0.0, w, h), Rgba(0, 0, 0, if th.dark { 150 } else { 90 }), 0.0);
        s.stroke(p, th.panel, 12.0, 1.0, th.hairline.alpha(th.hairline.3.saturating_mul(2)));

        for (i, item) in self.items.iter().enumerate() {
            let y = l.body.y + l.tops[i] - self.scroll;
            let height = Self::item_height(item, l.body.w);
            if y + height < l.body.y || y > l.body.bottom() {
                continue;
            }
            match item {
                Item::Heading(title) => {
                    let r = Rect::new(l.body.x, y + 8.0, l.body.w, 22.0);
                    s.texts.push(Text { text: title.to_uppercase(), rect: r, clip: Some(l.body), size: 11.0, color: th.text_dim, font: Font::Semibold, align: Align::Left, caret: None });
                }
                Item::Fact(key, value) => {
                    let mut line = |text: &String, x: f32, w: f32, color: Rgba| {
                        let rect = Rect::new(x, y, w, 26.0);
                        s.texts.push(Text { text: text.clone(), rect, clip: Some(l.body), size: TEXT, color, font: Font::Regular, align: Align::Left, caret: None });
                    };
                    line(key, l.body.x, 130.0, th.text_dim);
                    line(value, l.body.x + 138.0, l.body.w - 138.0, th.text);
                }
                Item::Note(text, tone) => {
                    for (n, line) in note_lines(text, l.body.w).into_iter().enumerate() {
                        let r = Rect::new(l.body.x, y + 2.0 + n as f32 * 17.0, l.body.w, 17.0);
                        s.texts.push(Text { text: line, rect: r, clip: Some(l.body), size: TEXT_SMALL, color: Self::tone(th, *tone), font: Font::Regular, align: Align::Left, caret: None });
                    }
                }
                Item::Row(cells) => {
                    let row = Rect::new(l.body.x, y, l.body.w, ROW_H);
                    for ((_, cell), r) in cells.iter().zip(Self::cells(row, cells)) {
                        self.paint_cell(s, th, cell, r, hover, l.body);
                    }
                }
                Item::Space(_) => {}
            }
        }

        // Rows scrolled partly out of the body are covered by the header and footer.
        s.fill(Rect::new(p.x + 1.0, p.y + 12.0, p.w - 2.0, HEADER_H - 12.0), th.panel, 0.0);
        s.fill(Rect::new(p.x + 1.0, l.body.bottom(), p.w - 2.0, FOOTER_H - 12.0), th.panel, 0.0);
        let max = Self::max_scroll(&l);
        if max > 0.0 {
            if self.scroll > 0.0 {
                s.fill(Rect::new(p.x + 1.0, l.body.y - 1.0, p.w - 2.0, 1.0), th.hairline, 0.0);
            }
            s.fill(Rect::new(p.x + 1.0, l.body.bottom(), p.w - 2.0, 1.0), th.hairline, 0.0);
            let thumb_h = (l.body.h * l.body.h / l.content_h).max(28.0);
            let y = l.body.y + (l.body.h - thumb_h) * (self.scroll.min(max) / max);
            s.fill(Rect::new(p.right() - 9.0, y + 2.0, 5.0, thumb_h - 4.0), th.text_dim.alpha(110), 2.5);
        }

        let title_y = if self.subtitle.is_empty() { p.y + 22.0 } else { p.y + 14.0 };
        s.text(self.title.clone(), Rect::new(p.x + PAD, title_y, p.w - 2.0 * PAD, 26.0), 17.0, th.text, Font::Semibold, Align::Left);
        s.text(self.subtitle.clone(), Rect::new(p.x + PAD, p.y + 39.0, p.w - 2.0 * PAD, 20.0), TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);

        for (cell, r) in self.footer.iter().zip(self.footer_rects(p)) {
            if let Cell::Button { id, label, style, enabled } = cell {
                Self::paint_button(s, th, r, label, *style, *enabled, *enabled && hover == Some(id.as_str()), None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f32 = 1100.0;
    const H: f32 = 700.0;

    fn sheet() -> Sheet {
        let mut s = Sheet::new("Test", 600.0);
        s.items = vec![
            Item::Heading("Things".into()),
            Item::Row(vec![(Width::Flex(1.0), Cell::field("name", "old", "Name")), (Width::Fixed(90.0), Cell::button("go", "Go"))]),
            Item::Row(vec![(Width::Flex(1.0), Cell::field("new.thing", "", "New thing")), (Width::Fixed(30.0), Cell::Check { id: "on".into(), on: false })]),
            Item::Note("A note that explains the fields above in a sentence or two.".into(), Tone::Dim),
        ];
        s.footer = vec![Cell::button("close", "Close"), Cell::styled("apply", "Apply", Style::Primary, true)];
        s
    }

    /// Centre of the cell with this id.
    fn at(s: &Sheet, id: &str) -> (f32, f32) {
        let l = s.layout(W, H);
        for (cell, r) in s.footer.iter().zip(s.footer_rects(l.panel)) {
            if Sheet::target(cell, &s.shown).is_some_and(|t| t.id == id) {
                return (r.x + r.w / 2.0, r.y + r.h / 2.0);
            }
        }
        for (i, item) in s.items.iter().enumerate() {
            let Item::Row(cells) = item else { continue };
            let row = Rect::new(l.body.x, l.body.y + l.tops[i] - s.scroll, l.body.w, ROW_H);
            for ((_, cell), r) in cells.iter().zip(Sheet::cells(row, cells)) {
                if Sheet::target(cell, &s.shown).is_some_and(|t| t.id == id) {
                    return (r.x + r.w / 2.0, r.y + r.h / 2.0);
                }
            }
        }
        panic!("no cell {id}");
    }

    fn click(s: &mut Sheet, id: &str) -> (SheetEvent, SheetEvent) {
        let (x, y) = at(s, id);
        (s.mouse_down(W, H, x, y), s.mouse_up(W, H, x, y))
    }

    #[test]
    fn fields_buttons_and_keys() {
        let mut s = sheet();
        assert_eq!(click(&mut s, "go").1, SheetEvent::Click("go".into()));
        assert_eq!(click(&mut s, "on").1, SheetEvent::Click("on".into()));

        // Editing a field and leaving it reports the new text once.
        click(&mut s, "name");
        assert!(s.editing());
        s.key(Key::Backspace);
        assert!(s.text_input("ak"));
        let (down, up) = click(&mut s, "go");
        assert_eq!(down, SheetEvent::Commit { id: "name".into(), value: "olak".into() });
        assert_eq!(up, SheetEvent::Click("go".into()));
        assert!(!s.editing());
        // Until the owner reloads, the field shows what was entered.
        assert_eq!(s.fields()[0].value, "olak");
        s.values_loaded();
        assert_eq!(s.fields()[0].value, "old");

        // Unchanged text reports nothing; Escape cancels, then closes.
        click(&mut s, "name");
        assert_eq!(s.key(Key::Enter), SheetEvent::Redraw);
        click(&mut s, "name");
        s.text_input("x");
        assert_eq!(s.key(Key::Escape), SheetEvent::Redraw);
        assert_eq!(s.key(Key::Escape), SheetEvent::Close);

        // An adding field empties again; Tab moves to the next field.
        click(&mut s, "name");
        assert_eq!(s.key(Key::Tab), SheetEvent::Redraw);
        s.text_input("fresh");
        assert_eq!(s.key(Key::Enter), SheetEvent::Commit { id: "new.thing".into(), value: "fresh".into() });
        assert_eq!(s.fields()[1].value, "");

        // Enter outside a field presses the primary button.
        assert_eq!(s.key(Key::Enter), SheetEvent::Click("apply".into()));
    }

    #[test]
    fn paints_and_scrolls() {
        let mut s = sheet();
        for i in 0..60 {
            s.items.push(Item::Row(vec![(Width::Flex(1.0), Cell::label(format!("row {i}")))]));
        }
        let mut scene = Scene::new(Rgba::hex(0));
        s.paint(&mut scene, &Theme::dark(), W, H, Some((500.0, 300.0)));
        assert!(scene.texts.iter().any(|t| t.text == "THINGS"));
        assert!(scene.texts.iter().any(|t| t.text == "row 0"));
        assert!(!scene.texts.iter().any(|t| t.text == "row 59"));
        assert!(s.wheel(W, H, 1000.0));
        let mut scene = Scene::new(Rgba::hex(0));
        s.paint(&mut scene, &Theme::light(), W, H, None);
        assert!(scene.texts.iter().any(|t| t.text == "row 59"));
    }
}
