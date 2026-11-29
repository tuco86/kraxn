//! kraxn's own image records, in the byte stream as APC sequences that
//! terminals without an adapter ignore:
//!
//! - `ESC _ kraxn;i;<hash>;<base64 WebP> ESC \`: an image, sent before the
//!   first placement of it that a stream, restore or page shows.
//! - `ESC _ kraxn;p;<key>=<value>,... ESC \`: rows `k..k+n` of placement
//!   `id` at the cursor, which stays: `i` image hash, `s`/`v` image size,
//!   `x`/`y`/`w`/`h` the placement's source rectangle, `c`/`r` its cells, `z`
//!   and `l` (1: a kitty layer, 0: cell content). With `line`, at the start
//!   of that screen line and the placement's column `col` instead: a kitty
//!   layer's row restated after text was written or erased over it, for a
//!   viewer that keeps images in its cells. A terminal that keeps layers
//!   apart from text has it already.
//! - `ESC _ kraxn;d;<id> ESC \`: placement `id` left the screens.
//!
//! Hashes are 64 hex digits. [`Parser`] splits a stream into its bytes and
//! records; [`Adapter`](crate::Adapter) turns records into another protocol.

use std::io::Write as _;

use crate::cell::Placement;
use crate::image::{ImageHash, base64_decode, base64_encode};

const START: &[u8] = b"\x1b_kraxn;";
const END: &[u8] = b"\x1b\\";

/// A placement's rows as a record shows them. New fields may come in minor
/// versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Placed {
    pub placement: u64,
    pub image: ImageHash,
    /// Image size in pixels.
    pub width: u32,
    pub height: u32,
    /// The placement's source rectangle `[x, y, w, h]`, in pixels.
    pub source: [u32; 4],
    pub cols: u16,
    pub rows: u16,
    /// The first row shown and how many follow, from the cursor down.
    pub first: u16,
    pub count: u16,
    pub z: i32,
    pub layer: bool,
    /// The screen line and column the rows start at; `None`: the cursor.
    pub at: Option<(u16, u16)>,
}

impl Placed {
    /// The part of the image the shown rows cover, `[x, y, w, h]`.
    pub fn shown_source(&self) -> [u32; 4] {
        let [x, y, w, h] = self.source;
        let edge = |k: u16| y as u64 + k as u64 * h as u64 / self.rows.max(1) as u64;
        let (top, bottom) = (edge(self.first), edge(self.first + self.count));
        [x, top as u32, w, (bottom - top) as u32]
    }
}

/// An image record. New variants may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Record {
    /// An image as lossless WebP.
    Image {
        hash: ImageHash,
        webp: Vec<u8>,
    },
    Place(Placed),
    /// A placement left the screens.
    Delete {
        placement: u64,
    },
}

/// A piece of a stream: bytes for the terminal, or a record.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Bytes(&'a [u8]),
    Record(Record),
}

pub(crate) fn image(hash: &ImageHash, webp: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(START);
    let _ = write!(out, "i;{hash};");
    out.extend_from_slice(base64_encode(webp).as_bytes());
    out.extend_from_slice(END);
}

/// Rows `first..first + count` of `p` at the cursor.
pub(crate) fn place(p: &Placement, first: u16, count: u16, out: &mut Vec<u8>) {
    let [x, y, w, h] = p.source;
    out.extend_from_slice(START);
    let _ = write!(
        out,
        "p;id={},i={},s={},v={},x={x},y={y},w={w},h={h},c={},r={},k={first},n={count},z={},l={}",
        p.id, p.image, p.width, p.height, p.cols, p.rows, p.z, p.layer as u8
    );
    out.extend_from_slice(END);
}

/// Row `row` of `p` at screen line `line`, the placement's column.
pub(crate) fn place_at(p: &Placement, row: u16, line: u16, out: &mut Vec<u8>) {
    place(p, row, 1, out);
    out.truncate(out.len() - END.len());
    let _ = write!(out, ",line={line},col={}", p.col);
    out.extend_from_slice(END);
}

pub(crate) fn delete(placement: u64, out: &mut Vec<u8>) {
    out.extend_from_slice(START);
    let _ = write!(out, "d;{placement}");
    out.extend_from_slice(END);
}

fn hash(hex: &str) -> Option<ImageHash> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0; 32];
    for (k, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * k..2 * k + 2)?, 16).ok()?;
    }
    Some(ImageHash(out))
}

/// The record in the body of an APC after `kraxn;`; `None` when it is none.
fn record(body: &[u8]) -> Option<Record> {
    let (kind, rest) = body.split_first()?;
    let rest = rest.strip_prefix(b";")?;
    match kind {
        b'i' => {
            let at = rest.iter().position(|&b| b == b';')?;
            let hash = hash(std::str::from_utf8(&rest[..at]).ok()?)?;
            let webp = base64_decode(&rest[at + 1..])?;
            Some(Record::Image { hash, webp })
        }
        b'd' => Some(Record::Delete {
            placement: std::str::from_utf8(rest).ok()?.parse().ok()?,
        }),
        b'p' => {
            let mut p = Placed {
                placement: 0,
                image: ImageHash([0; 32]),
                width: 0,
                height: 0,
                source: [0; 4],
                cols: 0,
                rows: 0,
                first: 0,
                count: 0,
                z: 0,
                layer: false,
                at: None,
            };
            let (mut line, mut col) = (None, None);
            for pair in std::str::from_utf8(rest).ok()?.split(',') {
                let (key, value) = pair.split_once('=')?;
                match key {
                    "id" => p.placement = value.parse().ok()?,
                    "i" => p.image = hash(value)?,
                    "s" => p.width = value.parse().ok()?,
                    "v" => p.height = value.parse().ok()?,
                    "x" => p.source[0] = value.parse().ok()?,
                    "y" => p.source[1] = value.parse().ok()?,
                    "w" => p.source[2] = value.parse().ok()?,
                    "h" => p.source[3] = value.parse().ok()?,
                    "c" => p.cols = value.parse().ok()?,
                    "r" => p.rows = value.parse().ok()?,
                    "k" => p.first = value.parse().ok()?,
                    "n" => p.count = value.parse().ok()?,
                    "z" => p.z = value.parse().ok()?,
                    "l" => p.layer = value == "1",
                    "line" => line = Some(value.parse().ok()?),
                    "col" => col = Some(value.parse().ok()?),
                    // Keys of later versions.
                    _ => {}
                }
            }
            p.at = line.zip(col);
            Some(Record::Place(p))
        }
        _ => None,
    }
}

/// Splits a stream, in chunks of any size, into its bytes and records. A
/// record cut by a chunk's end is held until the chunk that completes it.
#[derive(Debug, Default)]
pub struct Parser {
    /// The start of a record, or of what may become one, from earlier chunks.
    held: Vec<u8>,
}

impl Parser {
    pub fn feed(&mut self, bytes: &[u8], sink: &mut dyn FnMut(Piece<'_>)) {
        if self.held.is_empty() {
            self.split(bytes, sink);
            return;
        }
        let mut joined = std::mem::take(&mut self.held);
        joined.extend_from_slice(bytes);
        self.split(&joined, sink);
    }

    fn split(&mut self, bytes: &[u8], sink: &mut dyn FnMut(Piece<'_>)) {
        let mut at = 0;
        while at < bytes.len() {
            let rest = &bytes[at..];
            let Some(start) = find(rest, START) else {
                // Hold a tail that may be the beginning of a record.
                let keep = (1..START.len())
                    .rev()
                    .find(|&n| rest.ends_with(&START[..n]))
                    .unwrap_or(0);
                if rest.len() > keep {
                    sink(Piece::Bytes(&rest[..rest.len() - keep]));
                }
                self.held.extend_from_slice(&rest[rest.len() - keep..]);
                return;
            };
            if start > 0 {
                sink(Piece::Bytes(&rest[..start]));
            }
            let body = &rest[start + START.len()..];
            let Some(end) = find(body, END) else {
                self.held.extend_from_slice(&rest[start..]);
                return;
            };
            if let Some(record) = record(&body[..end]) {
                sink(Piece::Record(record));
            }
            at += start + START.len() + end + END.len();
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes and records of `chunks`, bytes merged.
    fn parse(chunks: &[&[u8]]) -> (Vec<u8>, Vec<Record>) {
        let mut parser = Parser::default();
        let (mut bytes, mut records) = (Vec::new(), Vec::new());
        for chunk in chunks {
            parser.feed(chunk, &mut |piece| match piece {
                Piece::Bytes(b) => bytes.extend_from_slice(b),
                Piece::Record(r) => records.push(r),
            });
        }
        (bytes, records)
    }

    #[test]
    fn records_come_out_whole_from_any_cut() {
        let hash = ImageHash([7; 32]);
        let placement = Placement {
            id: 5,
            image: hash,
            width: 20,
            height: 40,
            source: [0, 0, 20, 40],
            col: 3,
            cols: 2,
            rows: 4,
            z: -1,
            layer: true,
        };
        let mut stream = b"ab\x1b_Gq\x1b\\".to_vec();
        image(&hash, b"RIFF....WEBP", &mut stream);
        stream.extend_from_slice(b"c\x1b_gm");
        place(&placement, 1, 2, &mut stream);
        place_at(&placement, 3, 9, &mut stream);
        delete(5, &mut stream);
        stream.extend_from_slice(b"d");
        let (bytes, records) = parse(&[&stream]);
        assert_eq!(bytes, b"ab\x1b_Gq\x1b\\c\x1b_gmd");
        let Record::Place(p) = &records[1] else {
            panic!("{records:?}");
        };
        assert_eq!(
            (p.first, p.count, p.z, p.layer, p.at),
            (1, 2, -1, true, None)
        );
        let Record::Place(again) = &records[2] else {
            panic!("{records:?}");
        };
        assert_eq!((again.first, again.count, again.at), (3, 1, Some((9, 3))));
        assert_eq!(p.shown_source(), placement.source_rows(1, 3));
        assert_eq!(
            (&records[0], &records[3]),
            (
                &Record::Image {
                    hash,
                    webp: b"RIFF....WEBP".to_vec()
                },
                &Record::Delete { placement: 5 }
            )
        );
        for cut in 0..stream.len() {
            assert_eq!(
                parse(&[&stream[..cut], &stream[cut..]]),
                (bytes.clone(), records.clone()),
                "{cut}"
            );
        }
    }
}
