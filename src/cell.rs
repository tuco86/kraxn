//! The public cell model: how a row looks once it has left the engine.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Everything SGR and OSC 8 set on a cell.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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

/// A raw sequence (an image, an OSC 133 mark) anchored at a column of its row.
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

/// One screen line: its runs without trailing default blanks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub kind: LineKind,
    /// The line continues on the next row (it was soft-wrapped).
    pub wrapped: bool,
    pub runs: Vec<Run>,
    pub annotations: Vec<Annotation>,
}

impl Row {
    /// The row's text without attributes.
    pub fn text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}
