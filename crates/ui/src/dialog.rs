//! The "Add torrent" dialog: where to save, which files to download and
//! whether to start right away. The same dialog, without the save path,
//! edits the file selection of a torrent that is already in the list.
//!
//! It is drawn as an overlay inside the GPU view, so every platform gets
//! the same dialog; only the folder picker behind "Browse" is native.

use crate::format_size;
use crate::scene::{Align, Font, Rect, Rgba, Scene, Text};
use crate::view::{Key, Theme};

const PANEL_W: f32 = 720.0;
const PANEL_H: f32 = 580.0;
const PAD: f32 = 24.0;
const ROW_H: f32 = 30.0;
const FIELD_H: f32 = 32.0;
const TEXT: f32 = 13.0;
const TEXT_SMALL: f32 = 12.0;

mod icon {
    pub const FOLDER: char = '\u{E8B7}';
    pub const CHECK: char = '\u{E73E}';
}

#[derive(Clone, Debug, PartialEq)]
pub struct DialogFile {
    pub path: String,
    pub length: u64,
    pub wanted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogKind {
    /// A new torrent: save path, files, start state.
    Add,
    /// An existing torrent: files only.
    SelectFiles,
}

#[derive(Clone, PartialEq, Debug)]
pub enum DialogAction {
    None,
    Redraw,
    Cancel,
    /// Show a native folder picker; answer with [`AddDialog::set_save_dir`].
    Browse,
    Confirm,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    None,
    Browse,
    All,
    NoneOfThem,
    File(usize),
    Start,
    Cancel,
    Confirm,
    /// Inside the panel, on nothing in particular.
    Panel,
}

pub struct AddDialog {
    pub kind: DialogKind,
    pub name: String,
    pub save_dir: String,
    pub files: Vec<DialogFile>,
    /// Start downloading once added.
    pub start: bool,
    /// First visible file row.
    scroll: usize,
    pressed: Hit,
}

impl AddDialog {
    pub fn new(kind: DialogKind, name: String, save_dir: String, files: Vec<DialogFile>, start: bool) -> AddDialog {
        AddDialog { kind, name, save_dir, files, start, scroll: 0, pressed: Hit::None }
    }

    pub fn set_save_dir(&mut self, dir: String) {
        self.save_dir = dir;
    }

    /// Per file: true if it is excluded from the download.
    pub fn skip(&self) -> Vec<bool> {
        self.files.iter().map(|f| !f.wanted).collect()
    }

    fn selected(&self) -> (usize, u64) {
        let wanted = self.files.iter().filter(|f| f.wanted);
        (wanted.clone().count(), wanted.map(|f| f.length).sum())
    }

    /// Nothing selected is not a download.
    fn can_confirm(&self) -> bool {
        self.files.is_empty() || self.files.iter().any(|f| f.wanted)
    }

    // ---- layout ----------------------------------------------------------

    fn panel(&self, w: f32, h: f32) -> Rect {
        let pw = PANEL_W.min(w - 40.0).max(320.0);
        let ph = PANEL_H.min(h - 40.0).max(300.0);
        Rect::new(((w - pw) / 2.0).round(), ((h - ph) / 2.0).round(), pw, ph)
    }

    fn save_field(&self, p: Rect) -> Rect {
        Rect::new(p.x + PAD, p.y + 96.0, p.w - 2.0 * PAD - 96.0, FIELD_H)
    }

    fn browse(&self, p: Rect) -> Rect {
        Rect::new(p.right() - PAD - 88.0, p.y + 96.0, 88.0, FIELD_H)
    }

    /// Top of the files section.
    fn files_top(&self, p: Rect) -> f32 {
        p.y + if self.kind == DialogKind::Add { 146.0 } else { 70.0 }
    }

    fn list(&self, p: Rect) -> Rect {
        let top = self.files_top(p) + 34.0;
        Rect::new(p.x + PAD, top, p.w - 2.0 * PAD, (p.bottom() - 72.0 - top).max(ROW_H))
    }

    fn visible_rows(&self, p: Rect) -> usize {
        ((self.list(p).h / ROW_H) as usize).max(1)
    }

    fn max_scroll(&self, p: Rect) -> usize {
        self.files.len().saturating_sub(self.visible_rows(p))
    }

    fn all_button(&self, p: Rect) -> Rect {
        Rect::new(p.right() - PAD - 126.0, self.files_top(p), 58.0, 26.0)
    }

    fn none_button(&self, p: Rect) -> Rect {
        Rect::new(p.right() - PAD - 62.0, self.files_top(p), 62.0, 26.0)
    }

    fn start_toggle(&self, p: Rect) -> Rect {
        Rect::new(p.x + PAD, p.bottom() - 50.0, 44.0, 24.0)
    }

    fn confirm_button(&self, p: Rect) -> Rect {
        Rect::new(p.right() - PAD - 110.0, p.bottom() - 54.0, 110.0, 34.0)
    }

    fn cancel_button(&self, p: Rect) -> Rect {
        Rect::new(p.right() - PAD - 110.0 - 10.0 - 96.0, p.bottom() - 54.0, 96.0, 34.0)
    }

    fn hit(&self, w: f32, h: f32, x: f32, y: f32) -> Hit {
        let p = self.panel(w, h);
        if !p.contains(x, y) {
            return Hit::None;
        }
        if self.kind == DialogKind::Add {
            if self.browse(p).contains(x, y) {
                return Hit::Browse;
            }
            // The label next to the switch toggles it too.
            let toggle = self.start_toggle(p);
            if Rect::new(toggle.x, toggle.y, 190.0, toggle.h).contains(x, y) {
                return Hit::Start;
            }
        }
        if self.cancel_button(p).contains(x, y) {
            return Hit::Cancel;
        }
        if self.confirm_button(p).contains(x, y) {
            return Hit::Confirm;
        }
        if !self.files.is_empty() {
            if self.all_button(p).contains(x, y) {
                return Hit::All;
            }
            if self.none_button(p).contains(x, y) {
                return Hit::NoneOfThem;
            }
            let list = self.list(p);
            if list.contains(x, y) {
                let row = ((y - list.y) / ROW_H) as usize;
                let i = self.scroll + row;
                if row < self.visible_rows(p) && i < self.files.len() {
                    return Hit::File(i);
                }
            }
        }
        Hit::Panel
    }

    // ---- input -----------------------------------------------------------

    pub fn mouse_down(&mut self, w: f32, h: f32, x: f32, y: f32) -> DialogAction {
        self.pressed = self.hit(w, h, x, y);
        DialogAction::Redraw
    }

    pub fn mouse_up(&mut self, w: f32, h: f32, x: f32, y: f32) -> DialogAction {
        let pressed = std::mem::replace(&mut self.pressed, Hit::None);
        if pressed != self.hit(w, h, x, y) {
            return DialogAction::Redraw;
        }
        match pressed {
            Hit::Browse => DialogAction::Browse,
            Hit::All | Hit::NoneOfThem => {
                for f in &mut self.files {
                    f.wanted = pressed == Hit::All;
                }
                DialogAction::Redraw
            }
            Hit::File(i) => {
                self.files[i].wanted = !self.files[i].wanted;
                DialogAction::Redraw
            }
            Hit::Start => {
                self.start = !self.start;
                DialogAction::Redraw
            }
            Hit::Cancel => DialogAction::Cancel,
            Hit::Confirm if self.can_confirm() => DialogAction::Confirm,
            _ => DialogAction::Redraw,
        }
    }

    pub fn wheel(&mut self, w: f32, h: f32, lines: f32) -> bool {
        let before = self.scroll;
        let max = self.max_scroll(self.panel(w, h)) as f32;
        self.scroll = (self.scroll as f32 + lines).clamp(0.0, max) as usize;
        before != self.scroll
    }

    pub fn key(&mut self, key: Key) -> DialogAction {
        match key {
            Key::Escape => DialogAction::Cancel,
            Key::Enter if self.can_confirm() => DialogAction::Confirm,
            Key::SelectAll => {
                for f in &mut self.files {
                    f.wanted = true;
                }
                DialogAction::Redraw
            }
            _ => DialogAction::None,
        }
    }

    // ---- painting --------------------------------------------------------

    pub fn paint(&self, s: &mut Scene, th: &Theme, w: f32, h: f32, mouse: Option<(f32, f32)>) {
        let hover = mouse.map_or(Hit::None, |(x, y)| self.hit(w, h, x, y));
        let p = self.panel(w, h);
        s.fill(Rect::new(0.0, 0.0, w, h), Rgba(0, 0, 0, if th.dark { 150 } else { 90 }), 0.0);
        s.stroke(p, th.panel, 12.0, 1.0, th.hairline.alpha(th.hairline.3.saturating_mul(2)));

        let soft = |hot: bool| th.hover.alpha(th.hover.3.saturating_mul(if hot { 3 } else { 2 }));
        let title = if self.kind == DialogKind::Add { "Add torrent" } else { "Select files" };
        s.text(title, Rect::new(p.x + PAD, p.y + 18.0, p.w - 2.0 * PAD, 26.0), 18.0, th.text, Font::Semibold, Align::Left);
        s.text(self.name.clone(), Rect::new(p.x + PAD, p.y + 44.0, p.w - 2.0 * PAD, 20.0), TEXT, th.text_dim, Font::Regular, Align::Left);

        if self.kind == DialogKind::Add {
            s.text("SAVE TO", Rect::new(p.x + PAD, p.y + 74.0, 200.0, 18.0), 11.0, th.text_dim, Font::Semibold, Align::Left);
            let field = self.save_field(p);
            s.stroke(field, th.track.alpha(th.track.3 / 2), 7.0, 1.0, th.hairline.alpha(th.hairline.3.saturating_mul(3)));
            s.text(self.save_dir.clone(), field.inset(10.0, 0.0), TEXT, th.text, Font::Regular, Align::Left);
            let browse = self.browse(p);
            s.fill(browse, soft(hover == Hit::Browse), 7.0);
            s.text(icon::FOLDER, Rect::new(browse.x + 8.0, browse.y, 18.0, browse.h), 12.0, th.text, Font::Icon, Align::Center);
            s.text("Browse", Rect::new(browse.x + 30.0, browse.y, browse.w - 36.0, browse.h), TEXT_SMALL, th.text, Font::Regular, Align::Left);
        }

        let top = self.files_top(p);
        s.text("FILES", Rect::new(p.x + PAD, top, 60.0, 26.0), 11.0, th.text_dim, Font::Semibold, Align::Left);
        if self.files.is_empty() {
            let list = self.list(p);
            s.text(
                "The file list is available once the torrent's metadata has been fetched.",
                Rect::new(list.x, list.y + 8.0, list.w, 22.0),
                TEXT,
                th.text_dim,
                Font::Regular,
                Align::Left,
            );
            s.text(
                "Right-click the torrent and choose Select files to pick files then.",
                Rect::new(list.x, list.y + 30.0, list.w, 22.0),
                TEXT,
                th.text_dim,
                Font::Regular,
                Align::Left,
            );
        } else {
            let (count, bytes) = self.selected();
            let summary = format!("{count} of {} selected  ·  {}", self.files.len(), format_size(bytes));
            s.text(summary, Rect::new(p.x + PAD + 56.0, top, p.w - 2.0 * PAD - 200.0, 26.0), TEXT_SMALL, th.text_dim, Font::Regular, Align::Left);
            for (r, label, hit) in [(self.all_button(p), "All", Hit::All), (self.none_button(p), "None", Hit::NoneOfThem)] {
                s.fill(r, soft(hover == hit), 6.0);
                s.text(label, r, TEXT_SMALL, th.text, Font::Regular, Align::Center);
            }

            let list = self.list(p);
            s.stroke(list, th.bg, 8.0, 1.0, th.hairline);
            let rows = self.visible_rows(p);
            for (row, i) in (self.scroll..self.files.len().min(self.scroll + rows)).enumerate() {
                let f = &self.files[i];
                let r = Rect::new(list.x, list.y + row as f32 * ROW_H, list.w, ROW_H);
                if hover == Hit::File(i) {
                    s.fill(r.inset(3.0, 1.0), th.hover, 6.0);
                }
                let boxr = Rect::new(r.x + 12.0, r.y + 7.0, 16.0, 16.0);
                if f.wanted {
                    s.fill(boxr, th.accent, 4.0);
                    s.text(icon::CHECK, boxr, 10.0, Rgba::hex(0xFFFFFF), Font::Icon, Align::Center);
                } else {
                    s.stroke(boxr, Rgba::TRANSPARENT, 4.0, 1.5, th.text_dim);
                }
                let color = if f.wanted { th.text } else { th.text_dim };
                let name = Rect::new(r.x + 40.0, r.y, r.w - 40.0 - 110.0, r.h);
                s.texts.push(Text { text: f.path.clone(), rect: name, clip: Some(list), size: TEXT, color, font: Font::Regular, align: Align::Left });
                s.text(format_size(f.length), Rect::new(r.right() - 104.0, r.y, 90.0, r.h), TEXT_SMALL, th.text_dim, Font::Regular, Align::Right);
            }
            let max = self.max_scroll(p);
            if max > 0 {
                let thumb_h = (list.h * rows as f32 / self.files.len() as f32).max(24.0);
                let y = list.y + (list.h - thumb_h) * (self.scroll as f32 / max as f32);
                s.fill(Rect::new(list.right() - 8.0, y + 2.0, 4.0, thumb_h - 4.0), th.text_dim.alpha(110), 2.0);
            }
        }

        if self.kind == DialogKind::Add {
            let toggle = self.start_toggle(p);
            let track = if self.start { th.accent } else { th.track.alpha(th.track.3.saturating_mul(2)) };
            s.fill(toggle, track, 12.0);
            let knob_x = if self.start { toggle.right() - 21.0 } else { toggle.x + 3.0 };
            s.fill(Rect::new(knob_x, toggle.y + 3.0, 18.0, 18.0), Rgba::hex(0xFFFFFF), 9.0);
            s.text("Start download", Rect::new(toggle.right() + 12.0, toggle.y, 140.0, toggle.h), TEXT, th.text, Font::Regular, Align::Left);
        }

        let cancel = self.cancel_button(p);
        s.fill(cancel, soft(hover == Hit::Cancel), 8.0);
        s.text("Cancel", cancel, TEXT, th.text, Font::Regular, Align::Center);
        let confirm = self.confirm_button(p);
        let enabled = self.can_confirm();
        let a = if !enabled { 90 } else if hover == Hit::Confirm { 235 } else { 255 };
        s.fill(confirm, th.accent.alpha(a), 8.0);
        let label = if self.kind == DialogKind::Add { "Add torrent" } else { "Apply" };
        s.text(label, confirm, TEXT, Rgba::hex(0xFFFFFF), Font::Semibold, Align::Center);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f32 = 1100.0;
    const H: f32 = 680.0;

    fn dialog(n: usize) -> AddDialog {
        let files = (0..n).map(|i| DialogFile { path: format!("pack/file-{i}.bin"), length: 1000, wanted: true }).collect();
        AddDialog::new(DialogKind::Add, "pack".into(), "D:\\dl".into(), files, true)
    }

    fn click(d: &mut AddDialog, at: impl Fn(&AddDialog, Rect) -> Rect) -> DialogAction {
        let r = at(d, d.panel(W, H));
        let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        d.mouse_down(W, H, x, y);
        d.mouse_up(W, H, x, y)
    }

    #[test]
    fn select_files_and_confirm() {
        let mut d = dialog(40);
        // Toggle the second visible file.
        let second = |d: &AddDialog, p: Rect| {
            let l = d.list(p);
            Rect::new(l.x, l.y + ROW_H, l.w, ROW_H)
        };
        assert_eq!(click(&mut d, second), DialogAction::Redraw);
        assert_eq!(d.skip().iter().filter(|s| **s).count(), 1);
        assert!(d.skip()[1]);

        // Scrolling moves which file a row stands for.
        assert!(d.wheel(W, H, 3.0));
        click(&mut d, second);
        assert!(d.skip()[4]);
        assert!(!d.wheel(W, H, -100.0) || d.scroll == 0);

        // With nothing selected the dialog cannot be confirmed.
        click(&mut d, |d, p| d.none_button(p));
        assert_eq!(click(&mut d, |d, p| d.confirm_button(p)), DialogAction::Redraw);
        assert_eq!(d.key(Key::Enter), DialogAction::None);
        click(&mut d, |d, p| d.all_button(p));
        assert_eq!(d.selected(), (40, 40_000));

        assert_eq!(click(&mut d, |d, p| d.start_toggle(p)), DialogAction::Redraw);
        assert!(!d.start);
        assert_eq!(click(&mut d, |d, p| d.browse(p)), DialogAction::Browse);
        assert_eq!(click(&mut d, |d, p| d.confirm_button(p)), DialogAction::Confirm);
        assert_eq!(click(&mut d, |d, p| d.cancel_button(p)), DialogAction::Cancel);
        assert_eq!(d.key(Key::Escape), DialogAction::Cancel);
    }

    #[test]
    fn paints_both_kinds() {
        for (kind, files) in [(DialogKind::Add, 3), (DialogKind::SelectFiles, 3), (DialogKind::Add, 0)] {
            let mut d = dialog(files);
            d.kind = kind;
            let mut s = Scene::new(Rgba::hex(0));
            d.paint(&mut s, &Theme::dark(), W, H, Some((500.0, 300.0)));
            assert_eq!(s.texts.iter().any(|t| t.text == "SAVE TO"), kind == DialogKind::Add);
            assert_eq!(s.texts.iter().any(|t| t.text == "pack/file-0.bin"), files > 0);
        }
    }
}
