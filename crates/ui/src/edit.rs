//! The text of a field being edited: a caret, a selection, and the keys
//! that move them. Every text field of the view is one of these, so they
//! all behave alike.
//!
//! The view does not measure text, so it cannot tell which character is
//! under the pointer or where the caret ends up on screen. It hands the
//! renderer the point ([`Caret::point`]), and the renderer answers with the
//! character ([`TextEdit::hit`]).

use crate::scene::{Caret, Rgba};
use crate::view::{Key, Modifiers};

/// A Mac moves forward by word to the end of the word, the others to the
/// start of the next one.
const MAC_WORDS: bool = cfg!(target_os = "macos");

#[derive(Clone, Debug, Default)]
pub struct TextEdit {
    text: String,
    /// Byte offsets into `text`, always on a character boundary. The
    /// selection is what lies between them; none when they are equal.
    caret: usize,
    anchor: usize,
    /// Where the pointer was put down or dragged to, until the renderer has
    /// said which character that is.
    point: Option<f32>,
    /// Where the pointer was put down, when the selection begins there
    /// (no Shift), until the renderer has answered. A drag can come before
    /// the answer, so the press is kept apart from where the pointer is now.
    from: Option<f32>,
    dragging: bool,
}

impl TextEdit {
    /// Start editing `text` with the caret at its end.
    pub fn new(text: impl Into<String>) -> TextEdit {
        let text = text.into();
        let end = text.len();
        TextEdit { text, caret: end, anchor: end, point: None, from: None, dragging: false }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Replace the text; the caret goes to its end.
    pub fn set(&mut self, text: impl Into<String>) {
        *self = TextEdit::new(text);
    }

    fn range(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    /// The selected text, if any is.
    pub fn selection(&self) -> Option<&str> {
        let (a, b) = self.range();
        (a != b).then(|| &self.text[a..b])
    }

    /// Take the selected text out and return it.
    pub fn cut(&mut self) -> Option<String> {
        let cut = self.selection()?.to_string();
        self.remove_selection();
        Some(cut)
    }

    fn remove_selection(&mut self) -> bool {
        let (a, b) = self.range();
        self.text.replace_range(a..b, "");
        (self.caret, self.anchor) = (a, a);
        a != b
    }

    /// Type `text` at the caret, in place of the selection. No more than
    /// `max` characters are kept in all. Returns whether anything changed.
    pub fn insert(&mut self, text: &str, max: usize) -> bool {
        let room = max.saturating_sub(self.text.chars().count() - self.selection().map_or(0, |s| s.chars().count()));
        let typed: String = text.chars().filter(|c| !c.is_control()).take(room).collect();
        if typed.is_empty() {
            return false;
        }
        self.remove_selection();
        self.text.insert_str(self.caret, &typed);
        self.caret += typed.len();
        self.anchor = self.caret;
        true
    }

    fn before(&self, at: usize) -> usize {
        self.text[..at].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn after(&self, at: usize) -> usize {
        self.text[at..].chars().next().map_or(at, |c| at + c.len_utf8())
    }

    /// The start of the word before `at`: back over spaces, then over the word.
    fn word_before(&self, at: usize) -> usize {
        let mut seen_word = false;
        let mut to = at;
        for (i, c) in self.text[..at].char_indices().rev() {
            if c.is_alphanumeric() {
                seen_word = true;
            } else if seen_word {
                break;
            }
            to = i;
        }
        to
    }

    /// Where a word forward from `at` ends. On Windows and Linux that is
    /// the start of the next word (over the word, then over what follows
    /// it); on a Mac (`to_end`) the end of the word (over what comes before
    /// it, then over the word).
    fn word_after(&self, at: usize, to_end: bool) -> usize {
        let mut seen = false;
        for (i, c) in self.text[at..].char_indices() {
            if c.is_alphanumeric() == to_end {
                seen = true;
            } else if seen {
                return at + i;
            }
        }
        self.text.len()
    }

    fn go(&mut self, to: usize, select: bool) {
        self.caret = to;
        if !select {
            self.anchor = to;
        }
    }

    pub fn select_all(&mut self) {
        (self.anchor, self.caret) = (0, self.text.len());
        (self.point, self.from, self.dragging) = (None, None, false);
    }

    /// The press just made extends the selection (Shift was held).
    pub fn extend_press(&mut self) {
        self.from = None;
    }

    /// Act on an editing key. `false` means the key is not one: Enter,
    /// Escape, Tab and the rest are for whoever owns the field.
    pub fn key(&mut self, key: Key, mods: Modifiers) -> bool {
        let (a, b) = self.range();
        let selected = a != b;
        match key {
            // Without Shift, an arrow first collapses the selection to that side.
            Key::Left if selected && !mods.shift => self.go(a, false),
            Key::Right if selected && !mods.shift => self.go(b, false),
            Key::Left => self.go(if mods.ctrl { self.word_before(self.caret) } else { self.before(self.caret) }, mods.shift),
            Key::Right => self.go(if mods.ctrl { self.word_after(self.caret, MAC_WORDS) } else { self.after(self.caret) }, mods.shift),
            Key::Home => self.go(0, mods.shift),
            Key::End => self.go(self.text.len(), mods.shift),
            Key::SelectAll => self.select_all(),
            Key::Backspace | Key::Delete if selected => {
                self.remove_selection();
            }
            Key::Backspace => {
                self.anchor = if mods.ctrl { self.word_before(self.caret) } else { self.before(self.caret) };
                self.remove_selection();
            }
            Key::Delete => {
                self.anchor = if mods.ctrl { self.word_after(self.caret, MAC_WORDS) } else { self.after(self.caret) };
                self.remove_selection();
            }
            _ => return false,
        }
        true
    }

    /// The pointer went down at `x` (logical pixels, in the window). With
    /// `extend` (Shift) the selection reaches from where the caret was.
    pub fn press(&mut self, x: f32, extend: bool) {
        self.point = Some(x);
        self.from = (!extend).then_some(x);
        self.dragging = true;
    }

    /// The pointer moved with the button held: `true` if that selects.
    pub fn drag(&mut self, x: f32) -> bool {
        if self.dragging {
            self.point = Some(x);
        }
        self.dragging
    }

    pub fn release(&mut self) {
        self.dragging = false;
    }

    fn boundary(&self, at: usize) -> usize {
        let mut at = at.min(self.text.len());
        while !self.text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    /// The renderer's answer to [`Caret::point`] and
    /// [`Caret::anchor_point`]: the byte offsets of the character
    /// boundaries nearest them. Returns whether the caret or the selection
    /// changed.
    pub fn hit(&mut self, at: usize, from: Option<usize>) -> bool {
        if self.point.take().is_none() {
            return false;
        }
        let before = (self.caret, self.anchor);
        self.caret = self.boundary(at);
        if self.from.take().is_some() {
            self.anchor = self.boundary(from.unwrap_or(at));
        }
        before != (self.caret, self.anchor)
    }

    /// What the renderer needs to draw the caret and the selection.
    pub fn caret(&self, color: Rgba, selection: Rgba) -> Caret {
        Caret { at: self.caret, anchor: self.anchor, color, selection, point: self.point, anchor_point: self.from }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers { ctrl: false, shift: false };
    const SHIFT: Modifiers = Modifiers { ctrl: false, shift: true };
    const CTRL: Modifiers = Modifiers { ctrl: true, shift: false };

    #[test]
    fn caret_moves_and_text_goes_where_it_is() {
        let mut e = TextEdit::new("abc");
        assert!(e.key(Key::Left, NONE));
        assert!(e.insert("x", 100));
        assert_eq!(e.text(), "abxc");
        e.key(Key::Home, NONE);
        e.key(Key::Delete, NONE);
        assert_eq!(e.text(), "bxc");
        e.key(Key::End, NONE);
        e.key(Key::Backspace, NONE);
        assert_eq!(e.text(), "bx");
        // Nothing before the start, nothing after the end.
        e.key(Key::Home, NONE);
        e.key(Key::Backspace, NONE);
        e.key(Key::End, NONE);
        e.key(Key::Delete, NONE);
        assert_eq!(e.text(), "bx");
        assert!(!e.key(Key::Enter, NONE), "not an editing key");
    }

    #[test]
    fn selection_is_replaced_cut_and_collapsed() {
        let mut e = TextEdit::new("linux iso");
        e.key(Key::Left, SHIFT);
        e.key(Key::Left, SHIFT);
        e.key(Key::Left, SHIFT);
        assert_eq!(e.selection(), Some("iso"));
        e.insert("img", 100);
        assert_eq!((e.text(), e.selection()), ("linux img", None));

        e.key(Key::SelectAll, NONE);
        assert_eq!(e.selection(), Some("linux img"));
        // An arrow without Shift goes to that end of the selection.
        e.key(Key::Left, NONE);
        e.insert(">", 100);
        assert_eq!(e.text(), ">linux img");

        e.key(Key::End, SHIFT);
        assert_eq!(e.cut().as_deref(), Some("linux img"));
        assert_eq!(e.cut(), None);
        assert_eq!(e.text(), ">");

        // The limit counts what is left after the selection is replaced.
        let mut e = TextEdit::new("abcd");
        e.key(Key::SelectAll, NONE);
        assert!(e.insert("123456", 4));
        assert_eq!(e.text(), "1234");
        assert!(!e.insert("5", 4));
    }

    #[test]
    fn words_and_characters_of_several_bytes() {
        let mut e = TextEdit::new("blå bær, rød");
        e.key(Key::Left, CTRL);
        e.insert("_", 100);
        assert_eq!(e.text(), "blå bær, _rød");
        e.key(Key::Left, CTRL);
        e.key(Key::Backspace, CTRL);
        assert_eq!(e.text(), "bær, _rød");
        e.key(Key::Right, NONE);
        e.key(Key::Right, NONE);
        e.key(Key::Backspace, NONE);
        assert_eq!(e.text(), "br, _rød", "å and æ are two bytes each");
        // Forward by word is the platform's own: both ways are tested below.
        e.key(Key::Home, NONE);
        e.key(Key::Right, CTRL);
        assert_eq!(e.caret, if MAC_WORDS { 2 } else { 5 });
        e.key(Key::Home, NONE);
        e.key(Key::Delete, CTRL);
        assert_eq!(e.text(), if MAC_WORDS { ", _rød" } else { "rød" });
    }

    #[test]
    fn forward_by_word_both_ways() {
        let e = TextEdit::new("hello big, world");
        // Windows and Linux: to the start of the next word.
        assert_eq!(e.word_after(0, false), 6);
        assert_eq!(e.word_after(5, false), 6);
        assert_eq!(e.word_after(6, false), 11);
        assert_eq!(e.word_after(11, false), 16);
        // A Mac: to the end of the word.
        assert_eq!(e.word_after(0, true), 5);
        assert_eq!(e.word_after(5, true), 9);
        assert_eq!(e.word_after(9, true), 16);
        assert_eq!(e.word_after(16, true), 16);
    }

    #[test]
    fn the_pointer_places_the_caret_once_the_renderer_answers() {
        let mut e = TextEdit::new("blåbær");
        let caret = |e: &TextEdit| e.caret(Rgba::TRANSPARENT, Rgba::TRANSPARENT);
        assert!(!e.hit(2, None), "no point was asked about");
        e.press(40.0, false);
        assert_eq!((caret(&e).point, caret(&e).anchor_point), (Some(40.0), Some(40.0)));
        // An offset inside å is moved back to its start.
        assert!(e.hit(3, Some(3)));
        assert!(e.drag(90.0));
        assert_eq!((caret(&e).point, caret(&e).anchor_point), (Some(90.0), None));
        assert!(e.hit(7, None));
        assert_eq!(e.selection(), Some("åbæ"));
        e.release();
        assert!(!e.drag(10.0));
        e.press(10.0, true);
        e.hit(0, None);
        assert_eq!(e.selection(), Some("bl"), "Shift extends from where the selection began");
    }

    #[test]
    fn a_drag_before_the_press_is_answered_still_selects_from_the_press() {
        let mut e = TextEdit::new("hello big world");
        e.key(Key::Home, NONE);
        e.key(Key::Right, NONE);
        // Both arrive before a frame is drawn.
        e.press(30.0, false);
        assert!(e.drag(120.0));
        let c = e.caret(Rgba::TRANSPARENT, Rgba::TRANSPARENT);
        assert_eq!((c.point, c.anchor_point), (Some(120.0), Some(30.0)));
        assert!(e.hit(14, Some(3)));
        assert_eq!(e.selection(), Some("lo big worl"));
        // With Shift the selection keeps its beginning.
        e.press(30.0, false);
        e.extend_press();
        e.drag(60.0);
        e.hit(6, None);
        assert_eq!(e.selection(), Some("lo "));
    }
}
