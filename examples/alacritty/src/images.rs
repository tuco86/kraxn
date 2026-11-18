//! Images the way nuntio draws them: the kitty graphics in gmerkt's output
//! are taken out of the stream before alacritty's parser sees them, and every
//! placement becomes placeholder cells in the grid. Images therefore scroll,
//! clear and get overwritten like text.
//!
//! gmerkt sends one dialect, whatever the program used (kitty, iTerm2,
//! sixel): `a=t` direct transfers of deflated RGBA (`f=32,o=z`, chunked with
//! `m=1`), `a=p` placements at the cursor with `C=1`, and `a=d,d=i` deletes
//! of one placement.
//!
//! An image cell is [`PLACEHOLDER`] with the placement's 24-bit key as its
//! RGB foreground and exactly two combining marks, `MARK_BASE + row` and
//! `MARK_BASE + column` of the cell inside the placement.

use std::collections::HashMap;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::vte::ansi::{Color, Processor, Rgb};
use base64::Engine as _;
use iced::widget::image::Handle;

const PLACEHOLDER: char = '\u{10EEEE}';
const MARK_BASE: u32 = 0xF0000;
const MARK_COUNT: u32 = 0xFFFE;
const MAX_KEY: u32 = 0xFF_FFFF;
const APC_START: &[u8] = b"\x1b_G";
const APC_END: &[u8] = b"\x1b\\";
/// Placements remembered beyond this are dropped unless the screen shows them.
const SWEEP_AT: usize = 512;

/// What the cells of one placement show.
#[derive(Clone, Debug)]
pub struct Placed {
    pub handle: Handle,
    /// The image's size in pixels.
    pub width: u32,
    pub height: u32,
    /// `[x, y, w, h]`: the part of the image the placement shows.
    pub source: [u32; 4],
    pub cols: u16,
    pub rows: u16,
}

struct Upload {
    id: u32,
    width: u32,
    height: u32,
    base64: Vec<u8>,
}

/// The images of one Term.
#[derive(Default)]
pub struct Images {
    /// Wire image id to its pixels.
    wire: HashMap<u32, (Handle, u32, u32)>,
    upload: Option<Upload>,
    /// Cell key to its placement.
    placed: HashMap<u32, Placed>,
    /// (wire image, wire placement) to cell key.
    keys: HashMap<(u32, u32), u32>,
    last_key: u32,
    /// An unterminated sequence from the previous call.
    pending: Vec<u8>,
}

impl Images {
    /// Feeds `bytes` to `term`, taking the kitty graphics out.
    pub fn feed(&mut self, term: &mut Term<VoidListener>, parser: &mut Processor, bytes: &[u8]) {
        let joined = (!self.pending.is_empty()).then(|| {
            let mut joined = std::mem::take(&mut self.pending);
            joined.extend_from_slice(bytes);
            joined
        });
        let mut rest = joined.as_deref().unwrap_or(bytes);
        loop {
            let Some(at) = find(rest, APC_START) else {
                let keep = (1..APC_START.len())
                    .rev()
                    .find(|&n| rest.ends_with(&APC_START[..n]))
                    .unwrap_or(0);
                parser.advance(term, &rest[..rest.len() - keep]);
                self.pending.extend_from_slice(&rest[rest.len() - keep..]);
                break;
            };
            parser.advance(term, &rest[..at]);
            let body = &rest[at + APC_START.len()..];
            let Some(end) = find(body, APC_END) else {
                self.pending.extend_from_slice(&rest[at..]);
                break;
            };
            self.command(term, &body[..end]);
            rest = &body[end + APC_END.len()..];
        }
        if self.placed.len() > SWEEP_AT {
            self.sweep(term);
        }
    }

    pub fn get(&self, key: u32) -> Option<&Placed> {
        self.placed.get(&key)
    }

    fn command(&mut self, term: &mut Term<VoidListener>, body: &[u8]) {
        let (control, payload) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        let value = |key: u8| {
            control
                .split(|&b| b == b',')
                .find(|kv| kv.len() > 2 && kv[0] == key && kv[1] == b'=')
                .map(|kv| &kv[2..])
        };
        let number = |key: u8| -> u32 {
            value(key)
                .and_then(|v| std::str::from_utf8(v).ok()?.parse().ok())
                .unwrap_or(0)
        };
        let more = number(b'm') == 1;
        match value(b'a') {
            Some(b"t") => {
                self.upload = Some(Upload {
                    id: number(b'i'),
                    width: number(b's'),
                    height: number(b'v'),
                    base64: payload.to_vec(),
                });
                if !more {
                    self.finish_upload();
                }
            }
            None => {
                if let Some(upload) = &mut self.upload {
                    upload.base64.extend_from_slice(payload);
                    if !more {
                        self.finish_upload();
                    }
                }
            }
            Some(b"p") => {
                let source = b"xywh".map(number);
                let (cols, rows) = (number(b'c') as u16, number(b'r') as u16);
                self.place(term, number(b'i'), number(b'p'), source, cols, rows);
            }
            Some(b"d") => {
                if let Some(key) = self.keys.remove(&(number(b'i'), number(b'p'))) {
                    erase(term, key);
                    self.placed.remove(&key);
                }
            }
            _ => {}
        }
    }

    fn finish_upload(&mut self) {
        let Some(u) = self.upload.take() else { return };
        let Ok(deflated) = base64::engine::general_purpose::STANDARD.decode(&u.base64) else {
            return;
        };
        let Ok(rgba) = miniz_oxide::inflate::decompress_to_vec_zlib(&deflated) else {
            return;
        };
        if rgba.len() as u64 == u64::from(u.width) * u64::from(u.height) * 4 {
            let handle = Handle::from_rgba(u.width, u.height, rgba);
            self.wire.insert(u.id, (handle, u.width, u.height));
        }
    }

    /// Writes the cells of a placement at the cursor, which stays (`C=1`);
    /// what does not fit the screen is cut at its bottom and right edge.
    fn place(
        &mut self,
        term: &mut Term<VoidListener>,
        image: u32,
        placement: u32,
        source: [u32; 4],
        cols: u16,
        rows: u16,
    ) {
        let Some((handle, width, height)) = self.wire.get(&image).cloned() else {
            return;
        };
        if let Some(old) = self.keys.remove(&(image, placement)) {
            erase(term, old);
            self.placed.remove(&old);
        }
        self.last_key = self.last_key % MAX_KEY + 1;
        let key = self.last_key;
        self.keys.insert((image, placement), key);
        self.placed.insert(
            key,
            Placed {
                handle,
                width,
                height,
                source,
                cols,
                rows,
            },
        );
        let (screen_cols, screen_lines) = (term.columns(), term.screen_lines());
        let cursor = &term.grid().cursor;
        let (point, bg) = (cursor.point, cursor.template.bg);
        let visible = usize::from(cols).min(screen_cols - point.column.0);
        for row in 0..usize::from(rows) {
            let line = point.line.0 + row as i32;
            if line >= screen_lines as i32 {
                break;
            }
            let cells = &mut term.grid_mut()[Line(line)];
            for col in 0..visible {
                cells[Column(point.column.0 + col)] = image_cell(key, row, col, bg);
            }
        }
    }

    /// Forgets the placements no screen cell shows. Only for a Term without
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
        self.keys.retain(|_, key| shown.contains(key));
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn mark(index: usize) -> char {
    char::from_u32(MARK_BASE + (index as u32).min(MARK_COUNT - 1)).expect("marks are characters")
}

fn image_cell(key: u32, row: usize, col: usize, bg: Color) -> Cell {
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
