//! The public cell model: how a row looks once it has left the engine.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::image::ImageHash;

/// Everything SGR and OSC 8 set on a cell. New fields may come in minor
/// versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Attrs {
    pub intensity: Intensity,
    pub underline: Underline,
    pub blink: Blink,
    pub italic: bool,
    pub reverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Color,
    pub hyperlink: Option<Arc<Hyperlink>>,
}

impl Attrs {
    /// What `Attrs::default()` gives, for comparisons on hot paths.
    pub(crate) const DEFAULT: Attrs = Attrs {
        intensity: Intensity::Normal,
        underline: Underline::None,
        blink: Blink::None,
        italic: false,
        reverse: false,
        invisible: false,
        strikethrough: false,
        overline: false,
        fg: Color::Default,
        bg: Color::Default,
        underline_color: Color::Default,
        hyperlink: None,
    };
}

impl Default for Attrs {
    fn default() -> Attrs {
        Attrs::DEFAULT
    }
}

/// An OSC 8 hyperlink: both fields as received, re-sent verbatim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hyperlink {
    pub params: String,
    pub uri: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Intensity {
    #[default]
    Normal,
    Bold,
    Half,
}

/// The underline style of SGR 4 and 4:n. New variants may come in minor
/// versions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Blink {
    #[default]
    None,
    Slow,
    Rapid,
}

/// DECDWL/DECDHL line attribute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineKind {
    #[default]
    Single,
    DoubleWidth,
    DoubleHeightTop,
    DoubleHeightBottom,
}

/// A raw sequence (an OSC 133 mark) anchored at a column of its row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub col: u16,
    pub bytes: Vec<u8>,
}

/// Adjacent cells with equal attributes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub text: String,
    pub attrs: Attrs,
}

/// One screen line: its runs without trailing default blanks. New fields may
/// come in minor versions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Row {
    pub kind: LineKind,
    /// The line continues on the next row (it was soft-wrapped).
    pub wrapped: bool,
    pub runs: Vec<Run>,
    pub annotations: Vec<Annotation>,
    /// The image rows shown on this row.
    pub images: Vec<ImageMark>,
}

impl Row {
    /// The row's text without attributes.
    pub fn text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}

/// One image shown in a block of cells, stored once; rows carry [`ImageMark`]s.
/// New fields may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Placement {
    /// Sequential per log.
    pub id: u64,
    pub image: ImageHash,
    /// Image size in pixels.
    pub width: u32,
    pub height: u32,
    /// `[x, y, w, h]`: the shown part of the image, in pixels.
    pub source: [u32; 4],
    pub col: u16,
    pub cols: u16,
    pub rows: u16,
    pub z: i32,
    /// True for kitty images, which text does not affect; false for iTerm2
    /// and sixel images, which are cell content.
    pub layer: bool,
}

impl Placement {
    /// The source rectangle shown by rows `k0..k1` of the placement.
    pub fn source_rows(&self, k0: u16, k1: u16) -> [u32; 4] {
        let [x, y, w, h] = self.source;
        let edge = |k: u16| y as u64 + k as u64 * h as u64 / self.rows.max(1) as u64;
        let (top, bottom) = (edge(k0), edge(k1));
        [x, top as u32, w, (bottom - top) as u32]
    }
}

/// Row `row` of placement `placement` is shown on this line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ImageMark {
    pub placement: u64,
    pub row: u16,
}
