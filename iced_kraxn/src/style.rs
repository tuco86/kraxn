//! What the host's theme decides about a terminal surface.
//!
//! The program owns its colours: what it set through OSC 4, 10, 11 and 12
//! is drawn as it asked. A [`Style`] fills the rest -- the palette a program
//! that changed nothing is drawn with -- and adds the one colour no terminal
//! protocol names: the selection, which is the viewer's.

use iced::Color;

use crate::render::Palette;

/// The appearance of one terminal surface.
#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    /// The colours cells are drawn in; `None` takes those of the terminal's
    /// `TerminalInfo`, which its recorder answers colour queries with.
    pub palette: Option<Palette>,
    /// Filled behind the selected cells, under the glyphs.
    pub selection: Color,
}

/// A function returning the style of a terminal for some theme.
pub type StyleFn<'a, Theme> = Box<dyn Fn(&Theme) -> Style + 'a>;

/// The theme catalog of a terminal.
pub trait Catalog {
    /// The style class this theme addresses a terminal with.
    type Class<'a>;

    /// The default class.
    fn default<'a>() -> Self::Class<'a>;

    /// The style of a terminal in this class.
    fn style(&self, class: &Self::Class<'_>) -> Style;
}

impl Catalog for iced::Theme {
    type Class<'a> = StyleFn<'a, Self>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(default)
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

/// The default style: the terminal's own colours, and the theme's weak
/// accent for the selection.
pub fn default(theme: &iced::Theme) -> Style {
    Style {
        palette: None,
        selection: theme.extended_palette().primary.weak.color,
    }
}
