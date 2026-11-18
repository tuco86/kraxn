//! gmerkt

mod cell;
mod encode;
mod grid;
mod term;
#[cfg(test)]
mod testgen;

pub use cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, Intensity, LineKind, Row, Run, Underline,
};
pub use encode::Target;
pub use term::{Dimensions, ExclusiveKind, Piece};
