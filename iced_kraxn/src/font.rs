//! What a cell measures in the host's font. The widget ships no font: it
//! draws with the family the host names, and with `Font::MONOSPACE` when no
//! face of that family is loaded, since a grid needs glyphs that all advance
//! the same amount.
//!
//! Cell metrics come from the face itself rather than a guessed line-height
//! factor: the advance of a shaped glyph and the face's own ascent, descent
//! and leading. They are cached per font and size, because measuring means
//! shaping and every frame asks for them; loading a font measures again.

use std::sync::{LazyLock, Mutex, PoisonError};

use iced::font::Family;
use iced::{Font, Size};
use iced_graphics::text::{Version, cosmic_text, font_system, to_attributes};

use crate::geometry::CellMetrics;

/// Sizes remembered; a session uses a handful, the bound only stops a font
/// size animation from growing the table.
const MEASURED_MAX: usize = 32;

/// A font measured at one size, with the font system as it was.
struct Measured {
    font: Font,
    size: u32,
    version: Version,
    drawn: Font,
    metrics: CellMetrics,
}

static MEASURED: LazyLock<Mutex<Vec<Measured>>> = LazyLock::new(Mutex::default);

/// The width and height of one cell of `font` at `font_size`, in logical
/// pixels, unrounded: what a host sizes a window for a grid by.
pub fn cell_size(font: Font, font_size: f32) -> Size {
    let (_, metrics) = measure(font, font_size);
    Size::new(metrics.width, metrics.height)
}

/// The font cells of `font` are drawn with, and what one measures at `size`.
pub(crate) fn measure(font: Font, size: f32) -> (Font, CellMetrics) {
    let size = sane_size(size);
    let Ok(version) = font_system().read().map(|fonts| fonts.version()) else {
        return (Font::MONOSPACE, fallback(size));
    };
    let lookup = |measured: &[Measured]| {
        measured
            .iter()
            .find(|m| m.font == font && m.size == size.to_bits() && m.version == version)
            .map(|m| (m.drawn, m.metrics))
    };
    if let Some(hit) = lookup(&MEASURED.lock().unwrap_or_else(PoisonError::into_inner)) {
        return hit;
    }
    let Ok(mut fonts) = font_system().write() else {
        return (Font::MONOSPACE, fallback(size));
    };
    let fonts = fonts.raw();
    let drawn = if loaded(fonts, font) {
        font
    } else {
        Font::MONOSPACE
    };
    let metrics = shape(fonts, drawn, size).unwrap_or_else(|| fallback(size));
    let mut measured = MEASURED.lock().unwrap_or_else(PoisonError::into_inner);
    if measured.len() >= MEASURED_MAX {
        measured.clear();
    }
    measured.push(Measured {
        font,
        size: size.to_bits(),
        version,
        drawn,
        metrics,
    });
    (drawn, metrics)
}

/// Whether a face of `font`'s family is loaded; generic families always
/// resolve to one.
fn loaded(fonts: &cosmic_text::FontSystem, font: Font) -> bool {
    match font.family {
        Family::Name(name) => fonts.db().faces().any(|face| {
            face.families
                .iter()
                .any(|(family, _)| family.eq_ignore_ascii_case(name))
        }),
        _ => true,
    }
}

/// Font sizes arrive from user settings and window scaling; clamp before they
/// reach the shaper, where a zero or a NaN is a panic or a division by zero.
fn sane_size(font_size: f32) -> f32 {
    if font_size.is_finite() {
        font_size.clamp(4.0, 256.0)
    } else {
        14.0
    }
}

/// Measures an `M` of `font` at `font_size`; `None` when no face shaped it.
fn shape(fonts: &mut cosmic_text::FontSystem, font: Font, font_size: f32) -> Option<CellMetrics> {
    let attrs = to_attributes(font);
    // A nominal line height; the real one is computed from the face below.
    let mut buffer =
        cosmic_text::Buffer::new(fonts, cosmic_text::Metrics::new(font_size, font_size * 1.5));
    buffer.set_wrap(fonts, cosmic_text::Wrap::None);
    buffer.set_size(fonts, None, None);
    buffer.set_text(fonts, "M", &attrs, cosmic_text::Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);

    let (advance, font_id, weight) = buffer
        .layout_runs()
        .flat_map(|run| run.glyphs.iter())
        .next()
        .map(|glyph| (glyph.w, glyph.font_id, glyph.font_weight))?;
    let face = fonts.get_font(font_id, weight)?;

    let face_metrics = face.metrics();
    let upem = f32::from(face_metrics.units_per_em.max(1));
    let scale = font_size / upem;

    let ascent = face_metrics.ascent * scale;
    let descent = face_metrics.descent.abs() * scale;
    let leading = face_metrics.leading.max(0.0) * scale;
    let height = (ascent + descent + leading).max(1.0);

    let underline_thickness = face_metrics
        .underline
        .map_or(font_size / 14.0, |line| line.thickness * scale)
        .max(1.0);
    // Decoration offsets are measured up from the baseline; a renderer wants
    // them down from the top of the cell.
    let underline_offset = face_metrics
        .underline
        .map_or(ascent + descent * 0.4, |line| ascent - line.offset * scale)
        .clamp(0.0, height - underline_thickness);
    let strikethrough_offset = face_metrics
        .strikeout
        .map_or(ascent * 0.6, |line| ascent - line.offset * scale)
        .clamp(0.0, height - underline_thickness);

    let width = if advance.is_finite() && advance > 0.0 {
        advance
    } else {
        font_size * 0.6
    };

    Some(CellMetrics {
        width,
        height,
        ascent,
        underline_offset,
        underline_thickness,
        strikethrough_offset,
    })
}

/// Used when the font system is unavailable (a poisoned lock) or no face
/// shaped: proportions close enough to keep a pane usable rather than empty.
fn fallback(font_size: f32) -> CellMetrics {
    let height = (font_size * 1.3).max(1.0);
    let thickness = (font_size / 14.0).max(1.0);
    CellMetrics {
        width: font_size * 0.6,
        height,
        ascent: height * 0.8,
        underline_offset: height * 0.9,
        underline_thickness: thickness,
        strikethrough_offset: height * 0.5,
    }
}
