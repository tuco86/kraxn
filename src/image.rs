//! Decoded images, the engine's image state, and the codecs between them.
//!
//! Images are stored as lossless WebP under a hash of their pixels, so a
//! picture is stored once however it arrived. Base64 and deflate appear only
//! on the wire.

use std::collections::BTreeMap;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose::STANDARD};
use image::{ExtendedColorType, ImageFormat};
use serde::{Deserialize, Serialize};

use crate::cell::Placement;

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
            .expect("lossless WebP encodes every RGBA image into a vector");
        buf
    }

    pub fn from_webp(bytes: &[u8]) -> Option<Pixels> {
        let image = image::load_from_memory_with_format(bytes, ImageFormat::WebP).ok()?;
        Some(rgba(image))
    }
}

fn rgba(image: image::DynamicImage) -> Pixels {
    let image = image.to_rgba8();
    Pixels {
        width: image.width(),
        height: image.height(),
        rgba: image.into_raw(),
    }
}

/// Raw RGB (3 channels) or RGBA (4) pixels; `None` unless `data` holds
/// exactly `width * height` of them.
pub(crate) fn from_raw(data: &[u8], width: u32, height: u32, channels: u8) -> Option<Pixels> {
    let n = (width as usize).checked_mul(height as usize)?;
    if !matches!(channels, 3 | 4) || n == 0 || data.len() != n.checked_mul(channels as usize)? {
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
    Some(Pixels {
        width,
        height,
        rgba,
    })
}

/// PNG, JPEG, GIF (first frame), WebP or BMP.
pub(crate) fn from_encoded(bytes: &[u8]) -> Option<Pixels> {
    let pixels = rgba(image::load_from_memory(bytes).ok()?);
    (pixels.width > 0 && pixels.height > 0).then_some(pixels)
}

/// Standard base64, with or without padding.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub(crate) fn base64_decode(data: &[u8]) -> Option<Vec<u8>> {
    LENIENT.decode(data).ok()
}

pub(crate) fn base64_encode(data: &[u8]) -> String {
    STANDARD.encode(data)
}

pub(crate) fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    miniz_oxide::inflate::decompress_to_vec_zlib(data).ok()
}

pub(crate) fn deflate(data: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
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

/// The keys of a chunked kitty transfer's first chunk and the base64 collected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Upload {
    pub keys: Vec<u8>,
    pub data: Vec<u8>,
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
