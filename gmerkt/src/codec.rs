//! Varints and the stored encoding of rows.
//!
//! A row is a flags byte (bits 0-1 the line kind, 2 wrapped, 3 plain, 4 has
//! annotations, 5 has images), then its runs: a plain row (no runs, or one
//! run with default attributes) as its text, any other row as a run count
//! and per run its attributes and text. Annotations and images follow when
//! their flag is set, each as a count and the items.
//!
//! Attributes are a mask of the set fields, then the colours that are not
//! `Color::Default` (`0, index` or `1, r, g, b`) and the hyperlink. Default
//! attributes are the single byte `0`.

use std::sync::Arc;

use crate::cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, ImageMark, Intensity, LineKind, Row, Run, Underline,
};

/// Appends `v` as LEB128: 7 bits per byte, low group first, high bit set
/// on every byte but the last.
pub(crate) fn put_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Reads one varint at `*at` and moves `*at` past it. `None`, with `*at`
/// unchanged, when `bytes` ends inside the value or it overflows `u64`.
pub(crate) fn get_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for k in 0..10 {
        let b = *bytes.get(*at + k)?;
        let group = (b & 0x7f) as u64;
        if k == 9 && group > 1 {
            return None;
        }
        v |= group << (7 * k);
        if b & 0x80 == 0 {
            *at += k + 1;
            return Some(v);
        }
    }
    None
}

pub(crate) fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

pub(crate) fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

fn get_u8(bytes: &[u8], at: &mut usize) -> Option<u8> {
    let b = *bytes.get(*at)?;
    *at += 1;
    Some(b)
}

fn get_bytes<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let mut k = *at;
    let len = usize::try_from(get_varint(bytes, &mut k)?).ok()?;
    let end = k.checked_add(len).filter(|&e| e <= bytes.len())?;
    *at = end;
    Some(&bytes[k..end])
}

fn get_str<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a str> {
    let mut k = *at;
    let s = std::str::from_utf8(get_bytes(bytes, &mut k)?).ok()?;
    *at = k;
    Some(s)
}

fn put_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    put_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// A varint that must be at least 1 and fit `usize`.
fn get_count(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let n = get_varint(bytes, at)?;
    if n == 0 {
        return None;
    }
    usize::try_from(n).ok()
}

fn get_u16(bytes: &[u8], at: &mut usize) -> Option<u16> {
    u16::try_from(get_varint(bytes, at)?).ok()
}

fn put_color(c: Color, out: &mut Vec<u8>) {
    match c {
        Color::Default => {}
        Color::Indexed(i) => out.extend_from_slice(&[0, i]),
        Color::Rgb(r, g, b) => out.extend_from_slice(&[1, r, g, b]),
    }
}

fn get_color(bytes: &[u8], at: &mut usize) -> Option<Color> {
    match get_u8(bytes, at)? {
        0 => Some(Color::Indexed(get_u8(bytes, at)?)),
        1 => Some(Color::Rgb(
            get_u8(bytes, at)?,
            get_u8(bytes, at)?,
            get_u8(bytes, at)?,
        )),
        _ => None,
    }
}

pub(crate) fn put_attrs(a: &Attrs, out: &mut Vec<u8>) {
    let intensity = match a.intensity {
        Intensity::Normal => 0,
        Intensity::Bold => 1,
        Intensity::Half => 2,
    };
    let underline = match a.underline {
        Underline::None => 0,
        Underline::Single => 1,
        Underline::Double => 2,
        Underline::Curly => 3,
        Underline::Dotted => 4,
        Underline::Dashed => 5,
    };
    let blink = match a.blink {
        Blink::None => 0,
        Blink::Slow => 1,
        Blink::Rapid => 2,
    };
    let mask: u64 = intensity
        | underline << 2
        | blink << 5
        | (a.italic as u64) << 7
        | (a.reverse as u64) << 8
        | (a.invisible as u64) << 9
        | (a.strikethrough as u64) << 10
        | (a.overline as u64) << 11
        | ((a.fg != Color::Default) as u64) << 12
        | ((a.bg != Color::Default) as u64) << 13
        | ((a.underline_color != Color::Default) as u64) << 14
        | (a.hyperlink.is_some() as u64) << 15;
    put_varint(mask, out);
    put_color(a.fg, out);
    put_color(a.bg, out);
    put_color(a.underline_color, out);
    if let Some(link) = &a.hyperlink {
        put_bytes(link.params.as_bytes(), out);
        put_bytes(link.uri.as_bytes(), out);
    }
}

pub(crate) fn get_attrs(bytes: &[u8], at: &mut usize) -> Option<Attrs> {
    let mut k = *at;
    let mask = get_varint(bytes, &mut k)?;
    if mask >> 16 != 0 {
        return None;
    }
    let bit = |n: u32| mask >> n & 1 == 1;
    let mut attrs = Attrs {
        intensity: match mask & 3 {
            0 => Intensity::Normal,
            1 => Intensity::Bold,
            2 => Intensity::Half,
            _ => return None,
        },
        underline: match mask >> 2 & 7 {
            0 => Underline::None,
            1 => Underline::Single,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            5 => Underline::Dashed,
            _ => return None,
        },
        blink: match mask >> 5 & 3 {
            0 => Blink::None,
            1 => Blink::Slow,
            2 => Blink::Rapid,
            _ => return None,
        },
        italic: bit(7),
        reverse: bit(8),
        invisible: bit(9),
        strikethrough: bit(10),
        overline: bit(11),
        ..Attrs::default()
    };
    if bit(12) {
        attrs.fg = get_color(bytes, &mut k)?;
    }
    if bit(13) {
        attrs.bg = get_color(bytes, &mut k)?;
    }
    if bit(14) {
        attrs.underline_color = get_color(bytes, &mut k)?;
    }
    if bit(15) {
        let params = get_str(bytes, &mut k)?.to_owned();
        let uri = get_str(bytes, &mut k)?.to_owned();
        attrs.hyperlink = Some(Arc::new(Hyperlink { params, uri }));
    }
    *at = k;
    Some(attrs)
}

const PLAIN: u8 = 1 << 3;
const ANNOTATIONS: u8 = 1 << 4;
const IMAGES: u8 = 1 << 5;

/// Appends a row: its kind, `wrapped`, its runs as text and attributes, its
/// annotations and image marks.
pub(crate) fn put_row<'a>(
    kind: LineKind,
    wrapped: bool,
    runs: impl ExactSizeIterator<Item = (&'a str, &'a Attrs)> + Clone,
    annotations: &[Annotation],
    images: &[ImageMark],
    out: &mut Vec<u8>,
) {
    let kind_bits = match kind {
        LineKind::Single => 0,
        LineKind::DoubleWidth => 1,
        LineKind::DoubleHeightTop => 2,
        LineKind::DoubleHeightBottom => 3,
    };
    let plain = match runs.len() {
        0 => true,
        1 => *runs.clone().next().expect("one run").1 == Attrs::default(),
        _ => false,
    };
    let flags = kind_bits
        | (wrapped as u8) << 2
        | if plain { PLAIN } else { 0 }
        | if annotations.is_empty() {
            0
        } else {
            ANNOTATIONS
        }
        | if images.is_empty() { 0 } else { IMAGES };
    out.push(flags);
    if plain {
        put_bytes(runs.clone().next().map_or("", |r| r.0).as_bytes(), out);
    } else {
        put_varint(runs.len() as u64, out);
        for (text, attrs) in runs {
            put_attrs(attrs, out);
            put_bytes(text.as_bytes(), out);
        }
    }
    if !annotations.is_empty() {
        put_varint(annotations.len() as u64, out);
        for a in annotations {
            put_varint(a.col as u64, out);
            put_bytes(&a.bytes, out);
        }
    }
    if !images.is_empty() {
        put_varint(images.len() as u64, out);
        for m in images {
            put_varint(m.placement, out);
            put_varint(m.row as u64, out);
        }
    }
}

/// Reads a row `put_row` wrote at `*at` and moves `*at` past it. `None`,
/// with `*at` unchanged, when the bytes are no such row.
pub(crate) fn get_row(bytes: &[u8], at: &mut usize) -> Option<Row> {
    let mut k = *at;
    let flags = get_u8(bytes, &mut k)?;
    if flags >> 6 != 0 {
        return None;
    }
    let kind = match flags & 3 {
        0 => LineKind::Single,
        1 => LineKind::DoubleWidth,
        2 => LineKind::DoubleHeightTop,
        _ => LineKind::DoubleHeightBottom,
    };
    let mut row = Row {
        kind,
        wrapped: flags & 4 != 0,
        ..Row::default()
    };
    if flags & PLAIN != 0 {
        let text = get_str(bytes, &mut k)?;
        if !text.is_empty() {
            row.runs.push(Run {
                text: text.to_owned(),
                attrs: Attrs::default(),
            });
        }
    } else {
        let n = get_count(bytes, &mut k)?;
        // Every run takes at least two bytes; a corrupt count must not
        // allocate more than the bytes can hold.
        row.runs.reserve(n.min(bytes.len() / 2));
        for _ in 0..n {
            let attrs = get_attrs(bytes, &mut k)?;
            let text = get_str(bytes, &mut k)?.to_owned();
            row.runs.push(Run { text, attrs });
        }
    }
    if flags & ANNOTATIONS != 0 {
        let n = get_count(bytes, &mut k)?;
        row.annotations.reserve(n.min(bytes.len() / 2));
        for _ in 0..n {
            let col = get_u16(bytes, &mut k)?;
            let bytes = get_bytes(bytes, &mut k)?.to_vec();
            row.annotations.push(Annotation { col, bytes });
        }
    }
    if flags & IMAGES != 0 {
        let n = get_count(bytes, &mut k)?;
        row.images.reserve(n.min(bytes.len() / 2));
        for _ in 0..n {
            let placement = get_varint(bytes, &mut k)?;
            let row_in = get_u16(bytes, &mut k)?;
            row.images.push(ImageMark {
                placement,
                row: row_in,
            });
        }
    }
    *at = k;
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::Line;
    use crate::image::NoImageSource;
    use crate::term::{Dimensions, Effect, Output, Term};
    use crate::testgen::{Rng, Vocab, stream};

    #[test]
    fn varints_round_trip() {
        for v in [0, 1, 127, 128, u64::MAX] {
            let mut out = Vec::new();
            put_varint(v, &mut out);
            let mut at = 0;
            assert_eq!(get_varint(&out, &mut at), Some(v));
            assert_eq!(at, out.len());
        }
        for v in [i64::MIN, -1, 0, 1, i64::MAX] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
        let mut out = Vec::new();
        put_varint(300, &mut out);
        let mut at = 0;
        assert_eq!(get_varint(&out[..1], &mut at), None);
        assert_eq!(at, 0);
        assert_eq!(get_varint(&[0xff; 10], &mut at), None);
        assert_eq!(at, 0);
    }

    #[test]
    fn a_plain_row_is_its_text() {
        let mut out = Vec::new();
        let attrs = Attrs::default();
        put_row(
            LineKind::Single,
            false,
            [("45117", &attrs)].into_iter(),
            &[],
            &[],
            &mut out,
        );
        assert_eq!(out, b"\x08\x0545117");
    }

    #[test]
    fn rows_round_trip() {
        let d = Dimensions { cols: 40, rows: 12 };
        let input = stream(&mut Rng::new(7), 20_000, d, Vocab { kitty_ids: true });
        let mut out = Vec::new();
        let mut check = |line: &Line| {
            let row = line.to_row();
            out.clear();
            put_row(
                row.kind,
                row.wrapped,
                row.runs.iter().map(|r| (r.text.as_str(), &r.attrs)),
                &row.annotations,
                &row.images,
                &mut out,
            );
            let mut at = 0;
            assert_eq!(get_row(&out, &mut at).as_ref(), Some(&row));
            assert_eq!(at, out.len());
        };
        let mut term = Term::new(d);
        term.feed(
            &input,
            &mut NoImageSource,
            &mut Output::default(),
            &mut |e| {
                if let Effect::Frozen { line, .. } = e {
                    check(line);
                }
            },
        );
        let state = term.state();
        for line in state.primary.lines.iter().chain(&state.alternate.lines) {
            check(line);
        }
    }
}
