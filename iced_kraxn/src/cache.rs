//! What the renderer keeps between frames: shaped rows, built instances, and
//! the glyph atlas's free space.
//!
//! The decomposition is WezTerm's, because it is the one that makes a
//! character-by-character terminal cheap. A row is shaped once per distinct
//! *content*, not per frame and not per screen position: the shape cache is
//! keyed by a hash of the row's spans plus the font, its size and the scale
//! factor, the only things that can change where a glyph lands. The instance
//! cache sits above it and is keyed by the same hash plus the palette and the
//! atlas generation: a palette change recolours without reshaping, and an
//! atlas rebuild invalidates the texture coordinates but not the shaping.
//!
//! Both caches are bounded. So is the atlas: a shelf packer over a fixed
//! square, and when it runs out the whole atlas is thrown away and rebuilt
//! from the rows still on screen. That is a visible hitch once in a very long
//! while, and it is preferable to an allocator that can grow without limit.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use iced::Font;
use unicode_width::UnicodeWidthChar;

use crate::render::{CellSpan, Palette};

/// Identifies a row's *appearance*: everything that decides which glyph lands
/// in which cell. Deliberately not the row's place in the log: two rows with
/// the same text shape identically and share one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RowKey {
    /// The spans and the font.
    pub content: u64,
    pub font_size: u32,
    /// The device scale factor. The widget does not know it -- only the
    /// renderer's viewport does -- so a key is stamped with it there.
    pub scale: u32,
}

impl RowKey {
    pub fn with_scale(self, scale: f32) -> RowKey {
        RowKey {
            scale: scale.to_bits(),
            ..self
        }
    }
}

/// The key of a built row of GPU instances: a shaped row resolved against one
/// palette, with texture coordinates from one atlas generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct InstanceKey {
    pub row: RowKey,
    pub palette: u64,
    pub atlas: u64,
}

/// Hashes a row's spans and font into a [`RowKey`], without a scale factor
/// yet.
pub(crate) fn row_key(spans: &[CellSpan], font: Font, font_size: f32) -> RowKey {
    let mut hasher = DefaultHasher::new();
    font.hash(&mut hasher);
    spans.hash(&mut hasher);
    RowKey {
        content: hasher.finish(),
        font_size: font_size.to_bits(),
        scale: 0,
    }
}

/// Hashes a palette so a change to it can invalidate built instances without
/// comparing 19 colours per row.
pub(crate) fn palette_generation(palette: &Palette) -> u64 {
    let mut hasher = DefaultHasher::new();
    palette.hash(&mut hasher);
    hasher.finish()
}

/// The grid column of every character of a span.
///
/// A combining mark has zero width and belongs to the cell of the character it
/// follows; a wide glyph advances two. The span was built so that this counts
/// the cells its chars cover in the grid.
pub(crate) fn char_columns(span: &CellSpan) -> CharColumns<'_> {
    CharColumns {
        chars: span.text.char_indices(),
        col: span.start_col,
        base: span.start_col,
    }
}

pub(crate) struct CharColumns<'a> {
    chars: std::str::CharIndices<'a>,
    col: u16,
    base: u16,
}

impl Iterator for CharColumns<'_> {
    /// `(byte offset in the span's text, character, grid column)`
    type Item = (usize, char, u16);

    fn next(&mut self) -> Option<Self::Item> {
        let (offset, ch) = self.chars.next()?;
        let width = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if width == 0 {
            return Some((offset, ch, self.base));
        }
        self.base = self.col;
        let col = self.col;
        self.col = self.col.saturating_add(width);
        Some((offset, ch, col))
    }
}

/// A bounded cache that drops the least recently used quarter when it is full.
///
/// Not a linked-list LRU: a terminal touches every live entry once per frame,
/// so the access order within a frame carries no information and the only
/// thing that matters is that entries nobody drew for a while eventually go.
#[derive(Debug)]
pub(crate) struct Lru<K, V> {
    entries: HashMap<K, (V, u64)>,
    clock: u64,
    capacity: usize,
}

impl<K: Eq + Hash + Clone, V> Lru<K, V> {
    pub fn new(capacity: usize) -> Self {
        Lru {
            entries: HashMap::new(),
            clock: 0,
            capacity: capacity.max(1),
        }
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.1 = clock;
        Some(&entry.0)
    }

    pub fn insert(&mut self, key: K, value: V) {
        self.clock += 1;
        let _ = self.entries.insert(key, (value, self.clock));
        if self.entries.len() > self.capacity {
            self.evict();
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn evict(&mut self) {
        let keep = self.capacity - self.capacity / 4;
        let mut stamps: Vec<u64> = self.entries.values().map(|(_, stamp)| *stamp).collect();
        stamps.sort_unstable();
        let Some(threshold) = stamps.get(stamps.len().saturating_sub(keep)).copied() else {
            return;
        };
        self.entries.retain(|_, (_, stamp)| *stamp >= threshold);
    }
}

/// A shelf packer over a fixed square atlas.
///
/// Glyph heights at one font size fall into a handful of buckets, so shelves
/// fill densely without a general rectangle packer. Heights are rounded up to
/// a bucket so that a one-pixel difference does not open a new shelf.
#[derive(Debug)]
pub(crate) struct Shelf {
    size: u32,
    rows: Vec<ShelfRow>,
    next_y: u32,
}

#[derive(Debug)]
struct ShelfRow {
    y: u32,
    height: u32,
    next_x: u32,
}

/// Heights are rounded up to a multiple of this before a shelf is chosen.
const HEIGHT_BUCKET: u32 = 4;

impl Shelf {
    pub fn new(size: u32) -> Self {
        Shelf {
            size: size.max(1),
            rows: Vec::new(),
            next_y: 0,
        }
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    /// Reserves a `width` x `height` rectangle, or `None` when the atlas is
    /// full. A zero-sized request allocates nothing and reports the origin.
    pub fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width == 0 || height == 0 {
            return Some((0, 0));
        }
        if width > self.size || height > self.size {
            return None;
        }
        let bucket = height.div_ceil(HEIGHT_BUCKET) * HEIGHT_BUCKET;

        for row in &mut self.rows {
            if row.height >= bucket && row.next_x + width <= self.size {
                let origin = (row.next_x, row.y);
                row.next_x += width;
                return Some(origin);
            }
        }

        if self.next_y + bucket > self.size {
            return None;
        }
        let y = self.next_y;
        self.next_y += bucket;
        self.rows.push(ShelfRow {
            y,
            height: bucket,
            next_x: width,
        });
        Some((0, y))
    }

    pub fn clear(&mut self) {
        self.rows.clear();
        self.next_y = 0;
    }
}
