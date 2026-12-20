//! The display list a [`crate::view::View`] produces and a renderer draws.
//! Coordinates are logical pixels; the renderer applies the DPI scale.
//! Quads are drawn in order, then all text on top.

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba(0, 0, 0, 0);

    pub const fn hex(rgb: u32) -> Rgba {
        Rgba((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255)
    }

    pub const fn alpha(self, a: u8) -> Rgba {
        Rgba(self.0, self.1, self.2, a)
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    /// Shrink by `dx` on the left and right, `dy` on the top and bottom.
    pub fn inset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, (self.w - 2.0 * dx).max(0.0), (self.h - 2.0 * dy).max(0.0))
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        Rect::new(x, y, (self.right().min(o.right()) - x).max(0.0), (self.bottom().min(o.bottom()) - y).max(0.0))
    }
}

/// A filled, optionally rounded and bordered rectangle.
#[derive(Clone, Copy, Debug)]
pub struct Quad {
    pub rect: Rect,
    pub color: Rgba,
    pub radius: f32,
    pub border: f32,
    pub border_color: Rgba,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Font {
    Regular,
    Semibold,
    /// The platform's symbol font; `text` holds a single icon code point.
    Icon,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// The caret and the selection of a text being edited. `at` and `anchor`
/// are byte offsets into the text; the selection lies between them.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Caret {
    pub at: usize,
    pub anchor: usize,
    pub color: Rgba,
    pub selection: Rgba,
    /// A point the pointer was put at or dragged to: its x in logical
    /// pixels. The renderer answers with the character there, see [`Edited`].
    pub point: Option<f32>,
    /// Where the pointer went down, while that is not answered yet: the
    /// selection begins there.
    pub anchor_point: Option<f32>,
}

/// What the renderer found out about the text being edited while drawing
/// it: the view cannot measure text itself.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Edited {
    /// Where the caret was drawn, in logical pixels: for the platform's
    /// text input to put its own windows at.
    pub caret: Rect,
    /// The byte offset of the character boundary nearest [`Caret::point`].
    pub hit: Option<usize>,
    /// The same for [`Caret::anchor_point`].
    pub anchor_hit: Option<usize>,
}

/// One line of text, vertically centered in `rect`, ellipsized to its
/// width and clipped to `rect` (and `clip`, if set).
///
/// With a `caret` it is a text being edited: it is not ellipsized but
/// scrolled sideways to keep the caret in view, and the renderer draws the
/// caret and the selection.
#[derive(Clone, Debug)]
pub struct Text {
    pub text: String,
    pub rect: Rect,
    pub clip: Option<Rect>,
    pub size: f32,
    pub color: Rgba,
    pub font: Font,
    pub align: Align,
    pub caret: Option<Caret>,
}

#[derive(Clone, Debug)]
pub struct Scene {
    pub background: Rgba,
    pub quads: Vec<Quad>,
    pub texts: Vec<Text>,
    /// A layer drawn above this one, text included: dialogs and popups.
    /// Its background is ignored.
    pub overlay: Option<Box<Scene>>,
}

impl Scene {
    pub fn new(background: Rgba) -> Scene {
        Scene { background, quads: Vec::new(), texts: Vec::new(), overlay: None }
    }

    pub fn fill(&mut self, rect: Rect, color: Rgba, radius: f32) {
        self.quads.push(Quad { rect, color, radius, border: 0.0, border_color: Rgba::TRANSPARENT });
    }

    pub fn stroke(&mut self, rect: Rect, color: Rgba, radius: f32, border: f32, border_color: Rgba) {
        self.quads.push(Quad { rect, color, radius, border, border_color });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text(&mut self, text: impl Into<String>, rect: Rect, size: f32, color: Rgba, font: Font, align: Align) {
        let text = text.into();
        if !text.is_empty() && rect.w > 0.0 {
            self.texts.push(Text { text, rect, clip: None, size, color, font, align, caret: None });
        }
    }

    /// A text being edited. Unlike [`Scene::text`] it is there when empty:
    /// the caret still shows.
    pub fn edit(&mut self, text: impl Into<String>, rect: Rect, clip: Option<Rect>, size: f32, color: Rgba, align: Align, caret: Caret) {
        if rect.w > 0.0 {
            self.texts.push(Text { text: text.into(), rect, clip, size, color, font: Font::Regular, align, caret: Some(caret) });
        }
    }
}
