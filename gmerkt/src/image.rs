//! Decoded images, the engine's image state, and the codecs between them.
//!
//! Images are stored as lossless WebP under a hash of their pixels, so a
//! picture is stored once however it arrived. Base64 and deflate appear only
//! on the wire.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io;

use base64::Engine as _;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose::STANDARD};
use image::{ExtendedColorType, ImageFormat};
use serde::{Deserialize, Serialize};

use crate::cell::Placement;

/// Where a kitty transfer names its data. New variants may come in minor
/// versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Medium {
    /// `t=f`: a regular file.
    File,
    /// `t=t`: a temporary file the terminal deletes after reading.
    TempFile,
    /// `t=s`: a POSIX shared memory object the terminal unlinks after reading.
    SharedMemory,
}

/// Reads the data of kitty file and shared-memory transfers for the host.
/// Every result is logged, so replays never call it again.
pub trait ImageSource {
    /// The bytes of `name` from `offset`, `size` bytes or to the end. The host
    /// enforces kitty's rules: regular files only, no sensitive paths,
    /// deleting temporary files only in temporary directories with
    /// "tty-graphics-protocol" in the path, unlinking shared memory.
    fn read(
        &mut self,
        medium: Medium,
        name: &str,
        offset: u64,
        size: Option<u64>,
    ) -> io::Result<Vec<u8>>;
}

/// A source that reads nothing: file and shared-memory transfers fail.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoImageSource;

impl ImageSource for NoImageSource {
    fn read(&mut self, _: Medium, _: &str, _: u64, _: Option<u64>) -> io::Result<Vec<u8>> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Answers reads from the results a log holds, in order.
#[derive(Default)]
pub(crate) struct Replay(pub VecDeque<Option<Vec<u8>>>);

impl ImageSource for Replay {
    fn read(&mut self, _: Medium, _: &str, _: u64, _: Option<u64>) -> io::Result<Vec<u8>> {
        match self.0.pop_front() {
            Some(Some(bytes)) => Ok(bytes),
            Some(None) => Err(io::Error::other("the read failed when it was recorded")),
            None => Err(io::Error::other("the log holds no result for this read")),
        }
    }
}

/// BLAKE3 of an image's size and RGBA pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ImageHash(pub [u8; 32]);

impl fmt::Display for ImageHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// The longest side of an image: lossless WebP encodes no more.
pub(crate) const MAX_SIDE: u32 = 16384;

/// The most pixels of an image, 8192x8192 or 256 MiB of RGBA. A larger
/// image takes the path of one that does not decode.
pub(crate) const MAX_PIXELS: u64 = 64 << 20;

/// The RGBA bytes of the largest image.
pub(crate) const MAX_RGBA: usize = (MAX_PIXELS * 4) as usize;

/// Program image ids the engine keeps. Past it the smallest id that no
/// placement on a screen shows is forgotten, as if the program deleted it.
pub(crate) const KITTY_IDS: usize = 4096;

/// Whether an image of `width x height` pixels is within the limits.
fn fits(width: u32, height: u32) -> bool {
    (1..=MAX_SIDE).contains(&width)
        && (1..=MAX_SIDE).contains(&height)
        && width as u64 * height as u64 <= MAX_PIXELS
}

/// The one way to make `Pixels`: `None` unless the size is within the
/// limits and `rgba` holds exactly its pixels.
fn checked(width: u32, height: u32, rgba: Vec<u8>) -> Option<Pixels> {
    (fits(width, height) && rgba.len() as u64 == width as u64 * height as u64 * 4).then_some(
        Pixels {
            width,
            height,
            rgba,
        },
    )
}

/// An image as the engine works with it: 8-bit RGBA, row by row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Pixels {
    pub fn hash(&self) -> ImageHash {
        let mut h = blake3::Hasher::new();
        h.update(&self.width.to_le_bytes());
        h.update(&self.height.to_le_bytes());
        h.update(&self.rgba);
        ImageHash(*h.finalize().as_bytes())
    }

    pub fn to_webp(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut buf)
            .encode(
                &self.rgba,
                self.width,
                self.height,
                ExtendedColorType::Rgba8,
            )
            .expect("checked pixels always encode as lossless WebP");
        buf
    }

    pub fn from_webp(bytes: &[u8]) -> Option<Pixels> {
        rgba(image::load_from_memory_with_format(bytes, ImageFormat::WebP).ok()?)
    }
}

fn rgba(image: image::DynamicImage) -> Option<Pixels> {
    if !fits(image.width(), image.height()) {
        return None;
    }
    let image = image.to_rgba8();
    checked(image.width(), image.height(), image.into_raw())
}

/// Raw RGB (3 channels) or RGBA (4) pixels; `None` unless `data` holds
/// exactly `width * height` of them.
pub(crate) fn from_raw(data: &[u8], width: u32, height: u32, channels: u8) -> Option<Pixels> {
    if !matches!(channels, 3 | 4) || !fits(width, height) {
        return None;
    }
    let n = width as usize * height as usize;
    if data.len() != n * channels as usize {
        return None;
    }
    let rgba = if channels == 4 {
        data.to_vec()
    } else {
        let mut rgba = Vec::with_capacity(n * 4);
        for [r, g, b] in data.as_chunks::<3>().0 {
            rgba.extend_from_slice(&[*r, *g, *b, 255]);
        }
        rgba
    };
    checked(width, height, rgba)
}

/// PNG, JPEG, GIF (first frame), WebP or BMP, decoded within the limits.
pub(crate) fn from_encoded(bytes: &[u8]) -> Option<Pixels> {
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(2 * MAX_RGBA as u64);
    reader.limits(limits);
    rgba(reader.decode().ok()?)
}

/// Standard base64, with or without padding.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Standard base64, with or without padding. Whitespace anywhere is
/// skipped: programs that wrap their base64 put line breaks into it.
pub(crate) fn base64_decode(data: &[u8]) -> Option<Vec<u8>> {
    if data.iter().any(u8::is_ascii_whitespace) {
        let data: Vec<u8> = data
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        return LENIENT.decode(data).ok();
    }
    LENIENT.decode(data).ok()
}

pub(crate) fn base64_encode(data: &[u8]) -> String {
    STANDARD.encode(data)
}

/// Zlib data inflated to at most `limit` bytes; `None` past it.
pub(crate) fn inflate(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit).ok()
}

pub(crate) fn deflate(data: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
}

/// The VT340 colour registers 0..=15; the others start black.
const VT340: [[u8; 3]; 16] = [
    [0, 0, 0],
    [0x33, 0x33, 0xcc],
    [0xcc, 0x23, 0x23],
    [0x33, 0xcc, 0x33],
    [0xcc, 0x33, 0xcc],
    [0x33, 0xcc, 0xcc],
    [0xcc, 0xcc, 0xcc],
    [0x77, 0x77, 0x77],
    [0x44, 0x44, 0x44],
    [0x56, 0x56, 0x99],
    [0x99, 0x44, 0x44],
    [0x56, 0x99, 0x56],
    [0x99, 0x56, 0x99],
    [0x56, 0x99, 0x99],
    [0x99, 0x99, 0x56],
    [0xcc, 0xcc, 0xcc],
];

enum SixelOp {
    /// Six vertical pixels, `count` times.
    Data(u8, u32),
    CarriageReturn,
    NewLine,
    Define(u16, [u8; 3]),
    Select(u16),
}

/// HLS as sixel defines it: hue 0 is blue, so it turns by -120 degrees.
fn hls(hue: i64, lightness: i64, saturation: i64) -> [u8; 3] {
    let h = (hue as f64 - 120.0).rem_euclid(360.0) / 60.0;
    let (l, s) = (
        lightness.clamp(0, 100) as f64 / 100.0,
        saturation.clamp(0, 100) as f64 / 100.0,
    );
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    [r, g, b].map(|v| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8)
}

/// The commands of sixel data, as wezterm's `SixelBuilder` reads them.
fn sixel_ops(data: &[u8]) -> Vec<SixelOp> {
    let mut ops = Vec::new();
    let mut command = 0u8;
    let mut params: Vec<i64> = Vec::new();
    let finish = |command: &mut u8, params: &mut Vec<i64>, ops: &mut Vec<SixelOp>| {
        let p = |k: usize| params.get(k).copied().unwrap_or(0).max(0);
        if *command == b'#' {
            let n = p(0).min(u16::MAX as i64) as u16;
            if params.len() >= 5 {
                let rgb = if p(1) == 1 {
                    hls(p(2), p(3), p(4))
                } else {
                    [p(2), p(3), p(4)].map(|v| (v.min(100) * 255 / 100) as u8)
                };
                ops.push(SixelOp::Define(n, rgb));
            } else {
                ops.push(SixelOp::Select(n));
            }
        }
        *command = 0;
        params.clear();
    };
    for &b in data {
        match b {
            b'$' => {
                finish(&mut command, &mut params, &mut ops);
                ops.push(SixelOp::CarriageReturn);
            }
            b'-' => {
                finish(&mut command, &mut params, &mut ops);
                ops.push(SixelOp::NewLine);
            }
            0x3f..=0x7e if command == b'!' => {
                let count = params
                    .first()
                    .copied()
                    .unwrap_or(1)
                    .clamp(1, u32::MAX as i64);
                ops.push(SixelOp::Data(b - 0x3f, count as u32));
                finish(&mut command, &mut params, &mut ops);
            }
            0x3f..=0x7e => {
                finish(&mut command, &mut params, &mut ops);
                ops.push(SixelOp::Data(b - 0x3f, 1));
            }
            b'#' | b'!' | b'"' => {
                finish(&mut command, &mut params, &mut ops);
                command = b;
            }
            b'0'..=b'9' if command != 0 => {
                if params.is_empty() {
                    params.push(0);
                }
                let last = params.last_mut().expect("pushed above");
                *last = last.saturating_mul(10).saturating_add((b - b'0') as i64);
            }
            b';' if command != 0 => {
                if params.is_empty() {
                    params.push(0);
                }
                params.push(0);
            }
            _ => finish(&mut command, &mut params, &mut ops),
        }
    }
    finish(&mut command, &mut params, &mut ops);
    ops
}

/// Decodes sixel data with the DCS parameters `params`. The size is the
/// extent of what the data draws; raster attributes are ignored, so a
/// declared size never drives an allocation. Each image has its own VT340
/// colour registers; `P2 = 1` keeps undrawn pixels transparent, otherwise
/// they take register 0.
pub(crate) fn sixel(params: &[i64], data: &[u8]) -> Option<Pixels> {
    let ops = sixel_ops(data);
    let (mut x, mut band, mut width, mut height) = (0u64, 0u64, 0u64, 0u64);
    for op in &ops {
        match op {
            SixelOp::Data(_, count) => {
                x = x.saturating_add(*count as u64);
                width = width.max(x);
                height = height.max((band + 1) * 6);
            }
            SixelOp::CarriageReturn => x = 0,
            SixelOp::NewLine => {
                x = 0;
                band += 1;
            }
            SixelOp::Define(..) | SixelOp::Select(_) => {}
        }
    }
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return None;
    };
    if !fits(width, height) {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let background = if params.get(1) == Some(&1) {
        [0, 0, 0, 0]
    } else {
        let [r, g, b] = VT340[0];
        [r, g, b, 255]
    };
    let mut rgba = background.repeat(w * h);
    let mut registers: BTreeMap<u16, [u8; 3]> = (0..16).map(|n| (n, VT340[n as usize])).collect();
    let mut color = [0, 0xff, 0];
    let (mut x, mut y) = (0usize, 0usize);
    for op in ops {
        match op {
            SixelOp::Data(bits, count) => {
                let end = x.saturating_add(count as usize).min(w);
                for px in x..end {
                    for bit in 0..6 {
                        if bits & (1 << bit) != 0 && y + bit < h {
                            let at = ((y + bit) * w + px) * 4;
                            rgba[at..at + 4].copy_from_slice(&[color[0], color[1], color[2], 255]);
                        }
                    }
                }
                x = x.saturating_add(count as usize);
            }
            SixelOp::CarriageReturn => x = 0,
            SixelOp::NewLine => {
                x = 0;
                y += 6;
            }
            SixelOp::Define(n, rgb) => {
                registers.insert(n, rgb);
            }
            SixelOp::Select(n) => color = registers.get(&n).copied().unwrap_or([0, 0, 0]),
        }
    }
    checked(width, height, rgba)
}

/// A placement the engine still knows: it may have marks on a screen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Placed {
    pub public: Placement,
    /// Program image id and placement id (0: none) of a kitty placement.
    pub kitty: Option<(u32, u32)>,
    /// Rows the first live kitty placement covered; every later row went
    /// out as a placement of its own.
    pub live_rows: u16,
}

/// The keys of a chunked kitty transfer's first chunk and the base64
/// collected. An upload past the sequence limit collects nothing more and
/// fails when it ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Upload {
    pub keys: Vec<u8>,
    pub data: Vec<u8>,
    pub oversized: bool,
}

/// The engine's image state, part of every keyframe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Images {
    /// Placements that may still have marks on a screen.
    pub placed: BTreeMap<u64, Placed>,
    pub prune_at: usize,
    pub next_placement: u64,
    /// Program image id to the image and its size.
    pub by_kitty_id: BTreeMap<u32, KittyImage>,
    /// Image number (`I`) to the newest image id with it.
    pub by_number: BTreeMap<u32, u32>,
    /// Image ids for numbers sent without an id.
    pub next_auto_id: u32,
    /// Wire image ids, one per image.
    pub tids: BTreeMap<ImageHash, u32>,
    pub next_tid: u32,
    /// Wire placement ids; a placement reserves one per row.
    pub next_tp: u32,
    pub upload: Option<Upload>,
}

/// An image a program transmitted with an id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KittyImage {
    pub hash: ImageHash,
    pub width: u32,
    pub height: u32,
}

impl Default for Images {
    fn default() -> Images {
        Images {
            placed: BTreeMap::new(),
            prune_at: 64,
            next_placement: 0,
            by_kitty_id: BTreeMap::new(),
            by_number: BTreeMap::new(),
            next_auto_id: 0xC000_0000,
            tids: BTreeMap::new(),
            next_tid: 1,
            next_tp: 1,
            upload: None,
        }
    }
}

impl Images {
    /// What a terminal reset clears; the id counters keep counting.
    pub fn reset(&mut self) {
        self.placed.clear();
        self.by_kitty_id.clear();
        self.by_number.clear();
        self.upload = None;
    }

    /// The wire image id of `hash`, assigned on first use.
    pub fn tid(&mut self, hash: ImageHash) -> u32 {
        if let Some(&tid) = self.tids.get(&hash) {
            return tid;
        }
        let tid = self.next_tid;
        self.next_tid = self.next_tid.checked_add(1).unwrap_or(1);
        self.tids.insert(hash, tid);
        tid
    }

    /// Forgets program image ids past `KITTY_IDS`: first the smallest ids no
    /// placement in `marked` shows, then the smallest ids.
    pub fn evict_ids(&mut self, marked: &BTreeSet<u64>) {
        if self.by_kitty_id.len() <= KITTY_IDS {
            return;
        }
        let shown: BTreeSet<u32> = marked
            .iter()
            .filter_map(|id| self.placed.get(id)?.kitty.map(|k| k.0))
            .collect();
        let mut excess = self.by_kitty_id.len() - KITTY_IDS;
        let unshown: Vec<u32> = self
            .by_kitty_id
            .keys()
            .filter(|i| !shown.contains(i))
            .take(excess)
            .copied()
            .collect();
        for i in unshown {
            self.by_kitty_id.remove(&i);
            excess -= 1;
        }
        for _ in 0..excess {
            self.by_kitty_id.pop_first();
        }
        let ids = &self.by_kitty_id;
        self.by_number.retain(|_, i| ids.contains_key(i));
    }

    /// Whether `prune` has work to do.
    pub fn needs_prune(&self) -> bool {
        self.placed.len() > self.prune_at || self.tids.len() > self.prune_at
    }

    /// Forgets placements without a mark in `marked` and the wire ids of
    /// images neither a kept placement nor a program id uses. A forgotten
    /// image gets a fresh wire id when it comes again; stored placements
    /// keep theirs.
    pub fn prune(&mut self, marked: &BTreeSet<u64>) {
        self.placed.retain(|id, _| marked.contains(id));
        let used: BTreeSet<ImageHash> = self
            .placed
            .values()
            .map(|p| p.public.image)
            .chain(self.by_kitty_id.values().map(|k| k.hash))
            .collect();
        self.tids.retain(|hash, _| used.contains(hash));
        self.prune_at = 2 * self.placed.len().max(self.tids.len()) + 64;
    }

    /// `rows` consecutive wire placement ids; wraps past `u32::MAX` to 1.
    pub fn take_tps(&mut self, rows: u16) -> u32 {
        if self.next_tp.checked_add(rows as u32).is_none() {
            self.next_tp = 1;
        }
        let tp = self.next_tp;
        self.next_tp += rows as u32;
        tp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflate_stops_at_its_limit() {
        let data = deflate(&[0; 2000]);
        assert_eq!(inflate(&data, 1000), None);
        assert_eq!(inflate(&data, 2000), Some(vec![0; 2000]));
    }

    /// `base64` wraps its output at 76 columns; a PTY turns the line feeds
    /// into CR LF.
    #[test]
    fn wrapped_base64_still_decodes() {
        use crate::term::Signal;
        use crate::term::tests::{dims, run};
        let data = base64_encode(&crate::testgen::png(25, 45, &[90; 25 * 45 * 4]));
        let wrapped = |sep: &str| {
            data.as_bytes()
                .chunks(76)
                .map(|line| std::str::from_utf8(line).unwrap())
                .collect::<Vec<_>>()
                .join(sep)
        };
        for input in [
            format!("\x1b_Ga=T,f=100,i=1;{}\x1b\\", wrapped("\r\n")),
            format!("\x1b]1337;File=inline=1:{}\x07", wrapped(" \n")),
        ] {
            let mut t = crate::term::Term::new(dims(80, 24));
            let (out, _) = run(&mut t, input.as_bytes());
            let placed = out
                .signals
                .iter()
                .filter(|s| matches!(s, Signal::ImagePlaced { .. }))
                .count();
            assert_eq!(placed, 1, "{:?}", &input[..12]);
            assert_ne!(out.reply, b"\x1b_Gi=1;EINVAL:could not decode image\x1b\\");
        }
    }
}
