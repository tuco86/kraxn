//! Images the way nuntio draws them: kraxn's image records are taken out of
//! the stream before alacritty's parser sees them, and every placed run of
//! rows becomes placeholder cells in the grid. Images therefore scroll,
//! clear and get overwritten like text.
//!
//! An image cell is [`PLACEHOLDER`] with the run's 24-bit key as its RGB
//! foreground and exactly two combining marks, `MARK_BASE + row` and
//! `MARK_BASE + column` of the cell inside the run.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::vte::ansi::{Color, Processor, Rgb};
use kraxn::ImageHash;
use kraxn::native::{self, Piece, Record};

use crate::render::ImagePixels;

const PLACEHOLDER: char = '\u{10EEEE}';
const MARK_BASE: u32 = 0xF0000;
const MARK_COUNT: u32 = 0xFFFE;
const MAX_KEY: u32 = 0xFF_FFFF;
/// Runs remembered beyond this are dropped unless the screen shows them.
const SWEEP_AT: usize = 512;
/// Decoded images remembered beyond this are dropped once nothing holds
/// them.
const DECODED_SWEEP_AT: usize = 256;

/// Every image decoded and still held by some Term, by hash: the live
/// screen and the pages of every view share one copy of its pixels.
static DECODED: LazyLock<Mutex<HashMap<ImageHash, Weak<ImagePixels>>>> =
    LazyLock::new(Mutex::default);

/// What the cells of one placed run show.
#[derive(Clone, Debug)]
pub struct Placed {
    pub image: ImageHash,
    pub pixels: Arc<ImagePixels>,
    /// `[x, y, w, h]`: the part of the image the run shows.
    pub source: [u32; 4],
    pub cols: u16,
    pub rows: u16,
}

/// Where the runs a line's image cells name are found.
pub(crate) trait Placements {
    fn get(&self, key: u32) -> Option<&Placed>;
}

impl Placements for HashMap<u32, Placed> {
    fn get(&self, key: u32) -> Option<&Placed> {
        HashMap::get(self, &key)
    }
}

/// The images of one Term.
#[derive(Default)]
pub struct Images {
    /// Images by hash.
    images: HashMap<ImageHash, Arc<ImagePixels>>,
    /// Cell key to its run.
    placed: HashMap<u32, Placed>,
    /// kraxn placement to the cell keys of its runs.
    keys: HashMap<u64, Vec<u32>>,
    last_key: u32,
    records: native::Parser,
}

impl Placements for Images {
    fn get(&self, key: u32) -> Option<&Placed> {
        self.placed.get(&key)
    }
}

impl Images {
    /// Feeds `bytes` to `term`, taking kraxn's image records out.
    pub fn feed(&mut self, term: &mut Term<VoidListener>, parser: &mut Processor, bytes: &[u8]) {
        let mut records = std::mem::take(&mut self.records);
        records.feed(bytes, &mut |piece| match piece {
            Piece::Bytes(b) => parser.advance(term, b),
            Piece::Record(record) => {
                // Inside a synchronized update (mode 2026) the parser holds
                // the bytes before the record back; they apply first, and
                // the update goes on after it.
                let held = parser.sync_bytes_count() > 0;
                if held {
                    parser.stop_sync(term);
                }
                self.record(term, record);
                if held {
                    parser.advance(term, b"\x1b[?2026h");
                }
            }
        });
        self.records = records;
        if self.placed.len() > SWEEP_AT {
            self.sweep(term);
        }
    }

    fn record(&mut self, term: &mut Term<VoidListener>, record: Record) {
        match record {
            Record::Image { hash, webp } => {
                if let Some(pixels) = decode(hash, &webp) {
                    self.images.insert(hash, pixels);
                }
            }
            Record::Place(p) => {
                let Some(pixels) = self.images.get(&p.image) else {
                    return;
                };
                self.last_key = self.last_key % MAX_KEY + 1;
                let key = self.last_key;
                self.keys.entry(p.placement).or_default().push(key);
                let run = Placed {
                    image: p.image,
                    pixels: Arc::clone(pixels),
                    source: p.shown_source(),
                    cols: p.cols,
                    rows: p.count,
                };
                self.place(term, key, &run, p.at);
                self.placed.insert(key, run);
            }
            Record::Delete { placement } => {
                for key in self.keys.remove(&placement).unwrap_or_default() {
                    erase(term, key);
                    self.placed.remove(&key);
                }
            }
            _ => {}
        }
    }

    /// Writes the cells of a run at the cursor, which stays, or at `at`
    /// (screen line and column); what does not fit the screen is cut at its
    /// bottom and right edge.
    fn place(
        &mut self,
        term: &mut Term<VoidListener>,
        key: u32,
        run: &Placed,
        at: Option<(u16, u16)>,
    ) {
        let (screen_cols, screen_lines) = (term.columns(), term.screen_lines());
        let cursor = &term.grid().cursor;
        let (point, bg) = (cursor.point, cursor.template.bg);
        let (top, left) = match at {
            Some((line, col)) => (i32::from(line), usize::from(col)),
            None => (point.line.0, point.column.0),
        };
        let visible = usize::from(run.cols).min(screen_cols.saturating_sub(left));
        for row in 0..usize::from(run.rows) {
            let line = top + row as i32;
            if line >= screen_lines as i32 {
                break;
            }
            let cells = &mut term.grid_mut()[Line(line)];
            for col in 0..visible {
                let cell = &mut cells[Column(left + col)];
                // A restated run keeps the background the text left.
                let bg = if at.is_some() { cell.bg } else { bg };
                *cell = image_cell(key, row, col, bg);
            }
        }
    }

    /// Forgets the runs no screen cell shows. Only for a Term without
    /// scrollback, whose cells are all on the screen.
    fn sweep(&mut self, term: &Term<VoidListener>) {
        let grid = term.grid();
        let mut shown = std::collections::HashSet::new();
        for line in 0..grid.screen_lines() as i32 {
            for col in 0..grid.columns() {
                if let Some((key, ..)) = cell_ref(&grid[Line(line)][Column(col)]) {
                    shown.insert(key);
                }
            }
        }
        self.placed.retain(|key, _| shown.contains(key));
        self.keys.retain(|_, keys| {
            keys.retain(|key| shown.contains(key));
            !keys.is_empty()
        });
    }
}

/// The pixels of image `hash` from its WebP, decoded only when no Term holds
/// them already; `None` for an image that does not decode.
fn decode(hash: ImageHash, webp: &[u8]) -> Option<Arc<ImagePixels>> {
    let mut decoded = DECODED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(pixels) = decoded.get(&hash).and_then(Weak::upgrade) {
        return Some(pixels);
    }
    let rgba = image::load_from_memory_with_format(webp, image::ImageFormat::WebP)
        .ok()?
        .to_rgba8();
    let (width, height) = rgba.dimensions();
    let pixels = Arc::new(ImagePixels {
        width,
        height,
        rgba: rgba.into_raw(),
    });
    if decoded.len() >= DECODED_SWEEP_AT {
        decoded.retain(|_, pixels| pixels.strong_count() > 0);
    }
    decoded.insert(hash, Arc::downgrade(&pixels));
    Some(pixels)
}

fn mark(index: usize) -> char {
    char::from_u32(MARK_BASE + (index as u32).min(MARK_COUNT - 1)).expect("marks are characters")
}

pub fn image_cell(key: u32, row: usize, col: usize, bg: Color) -> Cell {
    let mut cell = Cell {
        c: PLACEHOLDER,
        fg: Color::Spec(Rgb {
            r: (key >> 16) as u8,
            g: (key >> 8) as u8,
            b: key as u8,
        }),
        bg,
        ..Cell::default()
    };
    cell.push_zerowidth(mark(row));
    cell.push_zerowidth(mark(col));
    cell
}

/// The key, row and column of an image cell.
pub fn cell_ref(cell: &Cell) -> Option<(u32, usize, usize)> {
    if cell.c != PLACEHOLDER {
        return None;
    }
    let Color::Spec(rgb) = cell.fg else {
        return None;
    };
    let [row, col, ..] = cell.zerowidth()? else {
        return None;
    };
    let index = |c: char| {
        let n = (c as u32).checked_sub(MARK_BASE)?;
        (n < MARK_COUNT).then_some(n as usize)
    };
    let key = (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b);
    Some((key, index(*row)?, index(*col)?))
}

/// Blanks the screen cells of placement `key`; cells above the screen
/// scroll away like text.
fn erase(term: &mut Term<VoidListener>, key: u32) {
    let (cols, lines) = (term.columns(), term.screen_lines());
    let grid = term.grid_mut();
    for line in 0..lines as i32 {
        let row = &mut grid[Line(line)];
        for col in 0..cols {
            let cell = &row[Column(col)];
            if cell_ref(cell).is_some_and(|(k, ..)| k == key) {
                row[Column(col)] = Cell {
                    bg: cell.bg,
                    ..Cell::default()
                };
            }
        }
    }
}
