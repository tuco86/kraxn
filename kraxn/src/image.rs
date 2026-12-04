//! Decoded images, the engine's image state, and the codecs between them.
//!
//! Images are stored as lossless WebP under a hash of their pixels, so a
//! picture is stored once however it arrived. Base64 and deflate appear only
//! on the wire.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{self, Cursor};
use std::num::NonZeroU64;

use base64::Engine as _;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose::STANDARD};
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
        image_webp::WebPEncoder::new(&mut buf)
            .encode(
                &self.rgba,
                self.width,
                self.height,
                image_webp::ColorType::Rgba8,
            )
            .expect("checked pixels always encode as lossless WebP");
        buf
    }

    /// A WebP image, its first frame if it is animated.
    pub fn from_webp(bytes: &[u8]) -> Option<Pixels> {
        let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
        decoder.set_memory_limit(2 * MAX_RGBA);
        let (width, height) = decoder.dimensions();
        if !fits(width, height) {
            return None;
        }
        let mut buf = vec![0; decoder.output_buffer_size()?];
        decoder.read_image(&mut buf).ok()?;
        let channels = if decoder.has_alpha() { 4 } else { 3 };
        expand(Cow::Owned(buf), width, height, channels)
    }
}

/// `width x height` pixels of 1 (grey), 2 (grey and alpha), 3 (RGB) or 4
/// (RGBA) channels as RGBA; `None` unless `data` holds exactly them.
fn expand(data: Cow<'_, [u8]>, width: u32, height: u32, channels: u8) -> Option<Pixels> {
    if !fits(width, height) {
        return None;
    }
    let n = width as usize * height as usize;
    if data.len() != n * channels as usize {
        return None;
    }
    let rgba = match channels {
        4 => data.into_owned(),
        3 => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        2 => data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[v, a]| [v, v, v, a])
            .collect(),
        1 => data.iter().flat_map(|&v| [v, v, v, 255]).collect(),
        _ => return None,
    };
    checked(width, height, rgba)
}

/// Raw RGB (3 channels) or RGBA (4) pixels; `None` unless `data` holds
/// exactly `width * height` of them.
pub(crate) fn from_raw(data: &[u8], width: u32, height: u32, channels: u8) -> Option<Pixels> {
    if !matches!(channels, 3 | 4) {
        return None;
    }
    expand(Cow::Borrowed(data), width, height, channels)
}

/// PNG, JPEG, GIF or WebP, told apart by their signatures and decoded
/// within the limits; of an animation, the first frame.
pub(crate) fn from_encoded(bytes: &[u8]) -> Option<Pixels> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        from_png(bytes)
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        from_jpeg(bytes)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        from_gif(bytes)
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Pixels::from_webp(bytes)
    } else {
        None
    }
}

fn from_png(bytes: &[u8]) -> Option<Pixels> {
    use png::Transformations as T;
    let limits = png::Limits {
        bytes: 2 * MAX_RGBA,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
    // 8 bits per sample, palettes and transparency resolved, alpha always.
    decoder.set_transformations(T::EXPAND | T::STRIP_16 | T::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = reader.info().size();
    if !fits(width, height) {
        return None;
    }
    let channels = match reader.output_color_type() {
        (png::ColorType::Rgba, png::BitDepth::Eight) => 4,
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => 2,
        _ => return None,
    };
    let mut buf = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame.buffer_size());
    expand(Cow::Owned(buf), frame.width, frame.height, channels)
}

fn from_jpeg(bytes: &[u8]) -> Option<Pixels> {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGB)
        .set_max_width(MAX_SIDE as usize)
        .set_max_height(MAX_SIDE as usize);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    if !fits(width, height) {
        return None;
    }
    let rgb = decoder.decode().ok()?;
    expand(Cow::Owned(rgb), width, height, 3)
}

/// The first frame on the GIF's logical screen, which starts transparent.
fn from_gif(bytes: &[u8]) -> Option<Pixels> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.set_memory_limit(gif::MemoryLimit::Bytes(NonZeroU64::new(
        2 * MAX_RGBA as u64,
    )?));
    let mut decoder = options.read_info(Cursor::new(bytes)).ok()?;
    let (width, height) = (u32::from(decoder.width()), u32::from(decoder.height()));
    if !fits(width, height) {
        return None;
    }
    let frame = decoder.read_next_frame().ok()??;
    let (w, h) = (width as usize, height as usize);
    let mut rgba = vec![0; w * h * 4];
    let (left, top, fw) = (
        usize::from(frame.left),
        usize::from(frame.top),
        usize::from(frame.width),
    );
    // A frame that reaches past the screen is cut at its edge.
    let cols = fw.min(w.saturating_sub(left));
    if cols > 0 {
        for (y, row) in frame.buffer.chunks_exact(fw * 4).enumerate() {
            if top + y >= h {
                break;
            }
            let at = ((top + y) * w + left) * 4;
            rgba[at..at + cols * 4].copy_from_slice(&row[..cols * 4]);
        }
    }
    checked(width, height, rgba)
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

/// How often sixel data may set each pixel of its image, on average.
const SIXEL_OVERDRAW: u64 = 4;

/// Decodes sixel data with the DCS parameters `params`. The size is the
/// extent of what the data draws; raster attributes are ignored, so a
/// declared size never drives an allocation. Each image has its own VT340
/// colour registers; `P2 = 1` keeps undrawn pixels transparent, otherwise
/// they take register 0. Data that sets more than `SIXEL_OVERDRAW` times
/// the image's pixels is no image: repeats would make it cost far more
/// than its bytes.
pub(crate) fn sixel(params: &[i64], data: &[u8]) -> Option<Pixels> {
    let ops = sixel_ops(data);
    let (mut x, mut band, mut width, mut height) = (0u64, 0u64, 0u64, 0u64);
    let mut painted = 0u64;
    for op in &ops {
        match op {
            SixelOp::Data(bits, count) => {
                painted = painted.saturating_add(bits.count_ones() as u64 * *count as u64);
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
    if !fits(width, height) || painted > SIXEL_OVERDRAW * width as u64 * height as u64 {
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
                if bits != 0 {
                    for px in x..end {
                        for bit in 0..6 {
                            if bits & (1 << bit) != 0 && y + bit < h {
                                let at = ((y + bit) * w + px) * 4;
                                rgba[at..at + 4]
                                    .copy_from_slice(&[color[0], color[1], color[2], 255]);
                            }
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
        self.placed.len() > self.prune_at
    }

    /// Forgets placements without a mark in `marked`.
    pub fn prune(&mut self, marked: &BTreeSet<u64>) {
        self.placed.retain(|id, _| marked.contains(id));
        self.prune_at = 2 * self.placed.len() + 64;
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

    #[test]
    fn every_format_decodes_to_rgba() {
        let mut grey = Vec::new();
        let mut encoder = png::Encoder::new(&mut grey, 2, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[10, 200]).unwrap();
        writer.finish().unwrap();
        assert_eq!(
            from_encoded(&grey).unwrap().rgba,
            [10, 10, 10, 255, 200, 200, 200, 255]
        );
        let rgba = [1, 2, 3, 4, 5, 6, 7, 8];
        let png = crate::testgen::png(2, 1, &rgba);
        assert_eq!(from_encoded(&png).unwrap().rgba, rgba);
        let pixels = from_raw(&rgba, 2, 1, 4).unwrap();
        assert_eq!(from_encoded(&pixels.to_webp()), Some(pixels));
        let jpeg = from_encoded(crate::testgen::JPEG_4X4).unwrap();
        assert_eq!((jpeg.width, jpeg.height, jpeg.rgba[3]), (4, 4, 255));
        assert_eq!(from_encoded(b"no image at all"), None);
    }

    #[test]
    fn a_gif_shows_its_first_frame_where_it_lies_on_the_screen() {
        let mut gif = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut gif, 3, 2, &[]).unwrap();
            // A red pixel at (2, 1) of a 3x2 screen; a second frame after it.
            let red = gif::Frame {
                left: 2,
                top: 1,
                ..gif::Frame::from_palette_pixels(1, 1, [0], [255, 0, 0], None)
            };
            encoder.write_frame(&red).unwrap();
            let blue = gif::Frame::from_palette_pixels(1, 1, [0], [0, 0, 255], None);
            encoder.write_frame(&blue).unwrap();
        }
        let pixels = from_encoded(&gif).unwrap();
        assert_eq!((pixels.width, pixels.height), (3, 2));
        let mut expected = vec![0; 3 * 2 * 4];
        expected[(3 + 2) * 4..][..4].copy_from_slice(&[255, 0, 0, 255]);
        assert_eq!(pixels.rgba, expected);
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
