//! The grid: how many cells fit into a rectangle, and where a point lands.
//!
//! Everything here is logical pixels, the unit iced hands a widget. A cell is
//! drawn a whole number of device pixels wide and high -- a cell that is 8.4 px
//! wide logically would otherwise put its columns at fractional positions --
//! so the grid is counted with [`CellMetrics::snapped`] at the same scale the
//! pipeline draws with; counted with the unrounded cell, the last columns of
//! a wide pane would be drawn past its edge.
//!
//! Column and row counts are always floored and never zero: a pane one pixel
//! high still has a 1x1 grid, because a [`Dimensions`] of zero is not a size a
//! PTY accepts.

use iced::{Point, Size};
use kraxn::Dimensions;

/// The largest cell side, in device pixels, a pane reports.
const MAX_CELL_PIXELS: f32 = 1024.0;

/// What one cell of a font measures at one font size.
///
/// `width` is the advance of a monospace glyph, `height` the distance from one
/// baseline to the next. The decoration offsets are measured down from the
/// cell's top edge, so a renderer never has to know where the baseline is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CellMetrics {
    pub width: f32,
    pub height: f32,
    /// Baseline, measured down from the top of the cell.
    pub ascent: f32,
    pub underline_offset: f32,
    pub underline_thickness: f32,
    pub strikethrough_offset: f32,
}

impl CellMetrics {
    /// The cell as the pipeline draws it at `scale` device pixels per logical
    /// pixel: width and height rounded to whole device pixels, expressed in
    /// logical pixels again. The pipeline rounds the same way, so a grid
    /// counted with this cell ends where the drawn one does.
    pub fn snapped(self, scale: f32) -> Self {
        if !scale.is_finite() || scale <= 0.0 {
            return self;
        }
        let snap = |length: f32| (length * scale).round().max(1.0) / scale;
        CellMetrics {
            width: snap(self.width),
            height: snap(self.height),
            ..self
        }
    }

    /// The cell in whole device pixels at `scale`, rounded the way the
    /// pipeline draws it: what the recorder places images by.
    pub fn device_pixels(self, scale: f32) -> (u16, u16) {
        let side = |length: f32| (length * scale).round().clamp(1.0, MAX_CELL_PIXELS) as u16;
        (side(self.width), side(self.height))
    }
}

/// How many whole cells fit into `bounds`.
///
/// Floored, clamped into what a session accepts, and never zero -- a
/// partially visible last row is not a row the program may write to.
pub(crate) fn grid_size(bounds: Size, cell: CellMetrics) -> Dimensions {
    Dimensions {
        cols: count(bounds.width, cell.width, Dimensions::MAX.cols),
        rows: count(bounds.height, cell.height, Dimensions::MAX.rows),
    }
}

fn count(available: f32, per_cell: f32, max: u16) -> u16 {
    if !available.is_finite() || !per_cell.is_finite() || per_cell <= 0.0 || available <= 0.0 {
        return 1;
    }
    let fit = (available / per_cell).floor();
    if !fit.is_finite() || fit < 1.0 {
        return 1;
    }
    (fit as u32).min(u32::from(max)) as u16
}

/// The cell a point lands on, clamped to the grid.
///
/// `local` is relative to the grid's top-left corner. Clamping rather than
/// rejecting is deliberate: a drag that leaves the pane keeps selecting at the
/// edge it left through, which is what every terminal does.
pub(crate) fn cell_at(local: Point, cell: CellMetrics, grid: Dimensions) -> (u16, u16) {
    let col = axis(local.x, cell.width, grid.cols);
    let row = axis(local.y, cell.height, grid.rows);
    (col, row)
}

fn axis(offset: f32, per_cell: f32, count: u16) -> u16 {
    if !offset.is_finite() || per_cell <= 0.0 || offset <= 0.0 {
        return 0;
    }
    let index = (offset / per_cell).floor();
    if !index.is_finite() || index < 0.0 {
        return 0;
    }
    (index as u32).min(u32::from(count.saturating_sub(1))) as u16
}
