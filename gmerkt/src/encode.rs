//! Synthesized VT bytes: rows for a viewer and a full restore for a new terminal.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::Arc;

use unicode_width::UnicodeWidthChar;

use crate::cell::{Attrs, Color, Hyperlink, ImageMark, LineKind, Placement, Row, Underline};
use crate::grid::{Cell, Grid};
use crate::image::ImageHash;
use crate::native;
use crate::term::{Charset, Saved, State, default_tabs};

/// How a viewer gets images. New variants may come in minor versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum ImageForm {
    /// No images; the cells they cover stay as the program left them.
    None,
    /// gmerkt's own records, which a renderer like `iced_gmerkt` draws.
    Native,
    /// Kitty direct transfers and placements.
    Kitty,
}

/// What the receiving terminal understands; features it lacks are left out
/// or downgraded. New fields may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Target {
    /// False: RGB goes out as the nearest index of the 6x6x6 cube or the grey ramp.
    pub truecolor: bool,
    /// False: every underline is SGR 4, and no underline colour is sent.
    pub styled_underline: bool,
    /// OSC 8.
    pub hyperlinks: bool,
    /// `CSI > flags u`.
    pub kitty_keyboard: bool,
    /// OSC 2 and OSC 1.
    pub titles: bool,
    /// OSC 7.
    pub cwd: bool,
    /// OSC 1337 SetUserVar.
    pub user_vars: bool,
    /// OSC 4 and OSC 10..=19.
    pub palette: bool,
    /// OSC 133 marks.
    pub annotations: bool,
    /// How images go; restores and pages carry gmerkt's records unless it is
    /// `None`, and an `Adapter` turns them into this form.
    pub images: ImageForm,
}

impl Target {
    pub const FULL: Target = Target {
        truecolor: true,
        styled_underline: true,
        hyperlinks: true,
        kitty_keyboard: true,
        titles: true,
        cwd: true,
        user_vars: true,
        palette: true,
        annotations: true,
        images: ImageForm::Kitty,
    };

    pub const BASIC: Target = Target {
        truecolor: false,
        styled_underline: false,
        hyperlinks: false,
        kitty_keyboard: false,
        titles: false,
        cwd: false,
        user_vars: false,
        palette: false,
        annotations: false,
        images: ImageForm::None,
    };

    /// `FULL` with gmerkt's own image records, for a renderer that draws
    /// them itself.
    pub const NATIVE: Target = Target {
        images: ImageForm::Native,
        ..Target::FULL
    };

    pub(crate) fn has_images(&self) -> bool {
        self.images != ImageForm::None
    }
}

/// vtparse keeps at most 32 parameters and separators of a CSI sequence.
const MAX_CSI_TOKENS: usize = 32;

/// Parameters and separators a parser sees in `params`.
fn tokens(params: &str) -> usize {
    let separators = params.bytes().filter(|b| matches!(b, b';' | b':')).count();
    let numbers = params
        .split([';', ':'])
        .filter(|part| !part.is_empty())
        .count();
    separators + numbers
}

fn nearest_index(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let rgb_of = |i: u8| -> (i32, i32, i32) {
        if i >= 232 {
            let v = 8 + 10 * (i as i32 - 232);
            (v, v, v)
        } else {
            let i = i as usize - 16;
            (LEVELS[i / 36], LEVELS[i / 6 % 6], LEVELS[i % 6])
        }
    };
    (16..=255u8)
        .min_by_key(|&i| {
            let (cr, cg, cb) = rgb_of(i);
            let (dr, dg, db) = (cr - r as i32, cg - g as i32, cb - b as i32);
            dr * dr + dg * dg + db * db
        })
        .expect("range is not empty")
}

fn color(base: u8, c: Color, target: &Target) -> Option<String> {
    match c {
        Color::Default => None,
        Color::Indexed(n) => Some(format!("{base};5;{n}")),
        Color::Rgb(r, g, b) if target.truecolor => Some(format!("{base};2;{r};{g};{b}")),
        Color::Rgb(r, g, b) => Some(format!("{base};5;{}", nearest_index(r, g, b))),
    }
}

/// The SGR parameters for `attrs`: `0`, then one group per attribute.
pub(crate) fn sgr_params(attrs: &Attrs, target: &Target) -> Vec<String> {
    let mut groups: Vec<String> = vec!["0".to_owned()];
    let mut flag = |on: bool, code: &str| {
        if on {
            groups.push(code.to_owned());
        }
    };
    flag(attrs.intensity == crate::cell::Intensity::Bold, "1");
    flag(attrs.intensity == crate::cell::Intensity::Half, "2");
    let underline = match (attrs.underline, target.styled_underline) {
        (Underline::None, _) => None,
        (Underline::Single, _) | (_, false) => Some("4"),
        (Underline::Double, true) => Some("4:2"),
        (Underline::Curly, true) => Some("4:3"),
        (Underline::Dotted, true) => Some("4:4"),
        (Underline::Dashed, true) => Some("4:5"),
    };
    if let Some(code) = underline {
        groups.push(code.to_owned());
    }
    match attrs.blink {
        crate::cell::Blink::None => {}
        crate::cell::Blink::Slow => groups.push("5".to_owned()),
        crate::cell::Blink::Rapid => groups.push("6".to_owned()),
    }
    let mut flag = |on: bool, code: &str| {
        if on {
            groups.push(code.to_owned());
        }
    };
    flag(attrs.italic, "3");
    flag(attrs.reverse, "7");
    flag(attrs.invisible, "8");
    flag(attrs.strikethrough, "9");
    flag(attrs.overline, "53");
    groups.extend(color(38, attrs.fg, target));
    groups.extend(color(48, attrs.bg, target));
    if target.styled_underline {
        groups.extend(color(58, attrs.underline_color, target));
    }
    groups
}

/// `CSI 0;...m` for `attrs`, split where one sequence would exceed what a parser keeps.
pub(crate) fn sgr(attrs: &Attrs, target: &Target, out: &mut Vec<u8>) {
    let mut groups = sgr_params(attrs, target).into_iter();
    let mut current = groups.next().expect("sgr_params starts with 0");
    let mut used = 1;
    for group in groups {
        let t = tokens(&group);
        if used + 1 + t > MAX_CSI_TOKENS {
            let _ = write!(out, "\x1b[{current}m");
            current = group;
            used = t;
        } else {
            current.push(';');
            current.push_str(&group);
            used += 1 + t;
        }
    }
    let _ = write!(out, "\x1b[{current}m");
}

fn osc8(link: Option<&Arc<Hyperlink>>, out: &mut Vec<u8>) {
    let _ = match link {
        Some(h) => write!(out, "\x1b]8;{};{}\x1b\\", h.params, h.uri),
        None => write!(out, "\x1b]8;;\x1b\\"),
    };
}

fn text_width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// Images by hash as lossless WebP.
pub(crate) type Webps = BTreeMap<ImageHash, Vec<u8>>;

/// The runs starting on each row, as the mark they start at and their
/// length. A run is a maximal sequence of rows carrying rows `k`, `k + 1`,
/// ... of one placement; one starting at row `i` is cut after `max_len(i)` rows.
fn runs(marks: &[&[ImageMark]], max_len: impl Fn(usize) -> usize) -> Vec<Vec<(ImageMark, u16)>> {
    let mut out: Vec<Vec<(ImageMark, u16)>> = vec![Vec::new(); marks.len()];
    // The row each run continues at: (placement, k) -> (start row, slot).
    let mut open: BTreeMap<(u64, u16), (usize, usize)> = BTreeMap::new();
    for (i, row) in marks.iter().enumerate() {
        let mut next = BTreeMap::new();
        for m in row.iter() {
            let continued = open
                .remove(&(m.placement, m.row))
                .filter(|&(start, slot)| (out[start][slot].1 as usize) < max_len(start));
            let (start, slot) = match continued {
                Some((start, slot)) => {
                    out[start][slot].1 += 1;
                    (start, slot)
                }
                None => {
                    out[i].push((*m, 1));
                    (i, out[i].len() - 1)
                }
            };
            if let Some(k) = m.row.checked_add(1) {
                next.insert((m.placement, k), (start, slot));
            }
        }
        open = next;
    }
    out
}

/// One row: its runs, default spaces up to `pad_to` columns, the line kind,
/// then its annotations and the image runs starting on it, each at its
/// column with the cursor put back after it. It starts and ends with the
/// default pen, so a plain row is its text.
///
/// A `continuation` row follows a wrapped one whose pending wrap is still set:
/// nothing may move the cursor before its first character, and an empty one
/// prints a space so the wrap happens.
pub(crate) fn row_bytes(
    row: &Row,
    target: &Target,
    pad_to: Option<u16>,
    continuation: bool,
    image_runs: &[(ImageMark, u16)],
    placements: &BTreeMap<u64, Placement>,
    out: &mut Vec<u8>,
) {
    let mut link: Option<&Arc<Hyperlink>> = None;
    let default = Attrs::default();
    let mut pen = &default;
    let mut width = 0;
    for run in &row.runs {
        let run_link = run.attrs.hyperlink.as_ref();
        if target.hyperlinks && run_link != link {
            osc8(run_link, out);
            link = run_link;
        }
        if run.attrs != *pen {
            sgr(&run.attrs, target, out);
            pen = &run.attrs;
        }
        out.extend_from_slice(run.text.as_bytes());
        width += text_width(&run.text);
    }
    if link.is_some() {
        osc8(None, out);
    }
    if *pen != default {
        out.extend_from_slice(b"\x1b[0m");
    }
    let fill = match pad_to {
        Some(cols) => (cols as usize).saturating_sub(width),
        None if continuation && width == 0 => 1,
        None => 0,
    };
    out.resize(out.len() + fill, b' ');
    match row.kind {
        LineKind::Single => {}
        LineKind::DoubleWidth => out.extend_from_slice(b"\x1b#6"),
        LineKind::DoubleHeightTop => out.extend_from_slice(b"\x1b#3"),
        LineKind::DoubleHeightBottom => out.extend_from_slice(b"\x1b#4"),
    }
    decorations(row, target, image_runs, placements, out);
}

/// A row's annotations and images, at the cursor's line; the cursor stays.
fn decorations(
    row: &Row,
    target: &Target,
    image_runs: &[(ImageMark, u16)],
    placements: &BTreeMap<u64, Placement>,
    out: &mut Vec<u8>,
) {
    let annotations = target.annotations && !row.annotations.is_empty();
    let images = target.has_images() && !image_runs.is_empty();
    if annotations || images {
        out.extend_from_slice(b"\x1b7");
    }
    if annotations {
        for a in &row.annotations {
            let _ = write!(out, "\x1b[{}G", a.col as u32 + 1);
            out.extend_from_slice(&a.bytes);
            out.extend_from_slice(b"\x1b8");
        }
    }
    if images {
        for &(m, len) in image_runs {
            let p = placements
                .get(&m.placement)
                .expect("callers load every placement their rows show");
            let _ = write!(out, "\x1b[{}G", p.col as u32 + 1);
            native::place(p, m.row, len, out);
            out.extend_from_slice(b"\x1b8");
        }
    }
}

/// Placements shown by `rows` and the screens of `state`.
pub(crate) fn placement_refs(state: &State, history: &[Row]) -> BTreeSet<u64> {
    let mut refs = state.marked();
    refs.extend(
        history
            .iter()
            .flat_map(|r| r.images.iter().map(|m| m.placement)),
    );
    refs
}

/// The images a restore sends: those of `placements` and every image a
/// program may place later by its id.
pub(crate) fn image_refs(
    state: &State,
    placements: &BTreeMap<u64, Placement>,
) -> BTreeSet<ImageHash> {
    let mut refs: BTreeSet<ImageHash> = placements.values().map(|p| p.image).collect();
    refs.extend(state.images.by_kitty_id.values().map(|k| k.hash));
    refs
}

fn send_images(refs: impl IntoIterator<Item = ImageHash>, webps: &Webps, out: &mut Vec<u8>) {
    for hash in refs {
        let webp = webps
            .get(&hash)
            .expect("callers load every image their placements show");
        native::image(&hash, webp, out);
    }
}

/// Rows for a viewer: their images first, then the rows with `\r\n` after
/// every row that is not wrapped. An image cut by the page's start or end
/// shows exactly its rows inside the page.
pub(crate) fn rows_bytes(
    rows: &[Row],
    target: &Target,
    placements: &BTreeMap<u64, Placement>,
    webps: &Webps,
    out: &mut Vec<u8>,
) {
    let marks: Vec<&[ImageMark]> = rows.iter().map(|r| &r.images[..]).collect();
    let image_runs = runs(&marks, |_| usize::MAX);
    if target.has_images() {
        let refs: BTreeSet<ImageHash> = image_runs
            .iter()
            .flatten()
            .map(|(m, _)| placements[&m.placement].image)
            .collect();
        send_images(refs, webps, out);
    }
    // A page may land in a terminal with any pen; rows start with the default one.
    out.extend_from_slice(b"\x1b[0m");
    let mut continuation = false;
    for (row, runs) in rows.iter().zip(&image_runs) {
        row_bytes(row, target, None, continuation, runs, placements, out);
        if !row.wrapped {
            out.extend_from_slice(b"\r\n");
        }
        continuation = row.wrapped;
    }
}

fn cup(row: u32, col: u32, out: &mut Vec<u8>) {
    let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
}

/// Pushes `history` into the terminal's scrollback and leaves the screen
/// blank. Row `k` is printed on screen line `min(k, rows - 1)`, so an image
/// run is cut where the screen ends: a terminal places no image rows below it.
fn history_bytes(
    history: &[Row],
    cols: u16,
    rows: u16,
    target: &Target,
    placements: &BTreeMap<u64, Placement>,
    out: &mut Vec<u8>,
) {
    let Some(last) = history.last() else { return };
    let marks: Vec<&[ImageMark]> = history.iter().map(|r| &r.images[..]).collect();
    let image_runs = runs(&marks, |k| rows as usize - k.min(rows as usize - 1));
    out.extend_from_slice(b"\x1b[1;1H");
    for (k, row) in history.iter().enumerate() {
        let continuation = k > 0 && history[k - 1].wrapped;
        let pad_to = row.wrapped.then_some(cols);
        row_bytes(
            row,
            target,
            pad_to,
            continuation,
            &image_runs[k],
            placements,
            out,
        );
        if !row.wrapped && k + 1 < history.len() {
            out.extend_from_slice(b"\r\n");
        }
    }
    // Without a trailing CRLF, `rows` line feeds push exactly the history off
    // the screen. A wrapped last row needs one more line to wrap into, which
    // then stays on the screen as a blank.
    let feeds = if last.wrapped {
        out.extend_from_slice(b"\x1b[0m ");
        rows - 1
    } else {
        rows
    };
    out.resize(out.len() + feeds as usize, b'\n');
    out.extend_from_slice(b"\x1b[H");
}

/// Draws every line of `grid` on a blank screen with full margins.
fn draw(
    grid: &Grid,
    cols: u16,
    target: &Target,
    placements: &BTreeMap<u64, Placement>,
    out: &mut Vec<u8>,
) {
    let rows = grid.lines.len();
    let marks: Vec<&[ImageMark]> = grid.lines.iter().map(|l| &l.images[..]).collect();
    let image_runs = runs(&marks, |_| usize::MAX);
    let mut continuation = false;
    for (i, line) in grid.lines.iter().enumerate() {
        let row = line.to_row();
        let last = i + 1 == rows;
        // The last row wraps without scrolling below a scroll region that
        // leaves it out, which takes two other rows.
        let wraps = line.wrapped && (!last || rows >= 3);
        let runs = if target.has_images() {
            &image_runs[i][..]
        } else {
            &[]
        };
        if !continuation {
            let blank = row.runs.is_empty() && row.annotations.is_empty() && runs.is_empty();
            if blank && row.kind == LineKind::Single && !wraps {
                continue;
            }
            cup(i as u32, 0, out);
        }
        if last && wraps {
            // Its text, then the wrap, which prints its first cell again:
            // that would remove a cell image placed before it.
            let text = Row {
                annotations: Vec::new(),
                ..row.clone()
            };
            row_bytes(
                &text,
                target,
                Some(cols),
                continuation,
                &[],
                placements,
                out,
            );
            wrap_last(grid, cols, target, out);
            cup(i as u32, 0, out);
            decorations(&row, target, runs, placements, out);
            break;
        }
        row_bytes(
            &row,
            target,
            wraps.then_some(cols),
            continuation,
            runs,
            placements,
            out,
        );
        continuation = wraps;
    }
}

/// Marks the last row of `grid`, drawn to its end, as wrapped without
/// scrolling: below a scroll region that leaves the row out, a wrap stays on
/// it. The cell under the pending wrap and the first cell print again.
fn wrap_last(grid: &Grid, cols: u16, target: &Target, out: &mut Vec<u8>) {
    let y = grid.lines.len() as u16 - 1;
    let _ = write!(out, "\x1b[1;{y}r");
    pending_wrap_cell(grid, y, cols - 1, (y, cols - 1), target, out);
    cell_bytes(&grid.lines[y as usize].cells[0], target, out);
    out.extend_from_slice(b"\x1b[0m\x1b[r");
}

/// Prints the cell under a pending wrap again, which sets the wrap without
/// changing the cell. `(row, col)` are the CUP coordinates of `(y, x)`.
fn pending_wrap_cell(
    grid: &Grid,
    y: u16,
    x: u16,
    at: (u16, u16),
    target: &Target,
    out: &mut Vec<u8>,
) {
    let line = &grid.lines[y as usize];
    let back = (line.cells[x as usize].width == 0 && x > 0) as u16;
    cup(at.0 as u32, (at.1 - back) as u32, out);
    cell_bytes(&line.cells[(x - back) as usize], target, out);
}

/// A cell with its pen and link, at the cursor.
fn cell_bytes(cell: &Cell, target: &Target, out: &mut Vec<u8>) {
    let link = cell.attrs.hyperlink.as_ref().filter(|_| target.hyperlinks);
    if link.is_some() {
        osc8(link, out);
    }
    sgr(&cell.attrs, target, out);
    cell.text.write_to(out);
    if link.is_some() {
        osc8(None, out);
    }
}

fn designate(g: u8, charset: Charset, out: &mut Vec<u8>) {
    let c = match charset {
        Charset::Ascii => b'B',
        Charset::Uk => b'A',
        Charset::DecSpecial => b'0',
    };
    out.extend_from_slice(&[0x1b, g, c]);
}

/// Sets up the terminal so that `op`, DECSC or entering mode 1049, saves `sv`
/// on the active screen, then puts back what the drawing relies on: default
/// pen and charsets, no origin mode, full margins.
fn save(sv: &Saved, state: &State, grid: &Grid, target: &Target, op: &[u8], out: &mut Vec<u8>) {
    // A pending wrap left of the last column was set at a right margin.
    let margin = sv.pending_wrap && sv.x + 1 < state.cols;
    if sv.origin {
        out.extend_from_slice(b"\x1b[?6h");
    }
    if margin {
        let _ = write!(out, "\x1b[?69h\x1b[1;{}s", sv.x + 1);
    }
    if sv.pending_wrap {
        pending_wrap_cell(grid, sv.y, sv.x, (sv.y, sv.x), target, out);
    } else {
        cup(sv.y as u32, sv.x as u32, out);
    }
    sgr(&sv.pen, target, out);
    let link = sv.pen.hyperlink.as_ref().filter(|_| target.hyperlinks);
    if link.is_some() {
        osc8(link, out);
    }
    designate(b'(', sv.g0, out);
    designate(b')', sv.g1, out);
    out.push(if sv.shift_out { 0x0e } else { 0x0f });
    out.extend_from_slice(op);
    if margin {
        out.extend_from_slice(b"\x1b[?69l");
    }
    unsave(sv, target, out);
}

/// Puts back the default pen and charsets and leaves origin mode after `sv`
/// was set up for a save or restored by leaving mode 1049.
fn unsave(sv: &Saved, target: &Target, out: &mut Vec<u8>) {
    if target.hyperlinks && sv.pen.hyperlink.is_some() {
        osc8(None, out);
    }
    out.extend_from_slice(b"\x1b[0m\x1b(B\x1b)B\x0f");
    if sv.origin {
        out.extend_from_slice(b"\x1b[?6l");
    }
}

fn kitty(stack: &[u16], target: &Target, out: &mut Vec<u8>) {
    if target.kitty_keyboard {
        for flags in stack {
            let _ = write!(out, "\x1b[>{flags}u");
        }
    }
}

fn osc(code: &str, value: &str, out: &mut Vec<u8>) {
    let _ = write!(out, "\x1b]{code};{value}\x1b\\");
}

/// Bytes that bring a terminal of `state`'s size from any state to `state`,
/// with `history` in its scrollback. The order of the steps matters: drawing
/// relies on a fresh pen, charset and margins, and the cursor with its
/// pending wrap is set after everything that moves it.
///
/// `placements` holds every placement `placement_refs` names, `pixels` every
/// image of them and of `state`'s program image ids.
pub(crate) fn restore(
    state: &State,
    target: &Target,
    history: &[Row],
    placements: &BTreeMap<u64, Placement>,
    webps: &Webps,
) -> Vec<u8> {
    let s = state;
    let mut out = b"\x1bc".to_vec();
    let out = &mut out;
    if target.has_images() {
        send_images(image_refs(s, placements), webps, out);
    }
    history_bytes(history, s.cols, s.rows, target, placements, out);

    draw(&s.primary, s.cols, target, placements, out);
    kitty(&s.kitty[0], target, out);

    let alternate_used = s.alt_active
        || !s.alternate.is_blank()
        || s.saved[1] != Saved::default()
        || !s.kitty[1].is_empty();
    if alternate_used {
        // Mode 1049, unlike 47, is known to every terminal (alacritty has
        // no other); entering it saves the primary screen's cursor.
        save(&s.saved[0], s, &s.primary, target, b"\x1b[?1049h", out);
        out.extend_from_slice(b"\x1b[H\x1b[2J");
        draw(&s.alternate, s.cols, target, placements, out);
        save(&s.saved[1], s, &s.alternate, target, b"\x1b7", out);
        kitty(&s.kitty[1], target, out);
        if !s.alt_active {
            out.extend_from_slice(b"\x1b[?1049l");
            unsave(&s.saved[0], target, out);
        }
    } else {
        save(&s.saved[0], s, &s.primary, target, b"\x1b7", out);
    }

    if s.tabs != default_tabs(s.cols, 0, Vec::new()) {
        out.extend_from_slice(b"\x1b[3g");
        for (c, _) in s.tabs.iter().enumerate().filter(|(_, stop)| **stop) {
            cup(0, c as u32, out);
            out.extend_from_slice(b"\x1bH");
        }
    }

    for (n, on) in &s.saved_modes {
        let _ = write!(out, "\x1b[?{n}{}\x1b[?{n}s", if *on { 'h' } else { 'l' });
    }

    if s.top != 0 || s.bottom != s.rows {
        let _ = write!(out, "\x1b[{};{}r", s.top + 1, s.bottom);
    }
    if s.lr_mode() {
        out.extend_from_slice(b"\x1b[?69h");
        if s.left != 0 || s.right != s.cols {
            let _ = write!(out, "\x1b[{};{}s", s.left + 1, s.right);
        }
    }
    let origin = s.mode(6);
    if let Some(on) = s.modes.get(&6) {
        let _ = write!(out, "\x1b[?6{}", if *on { 'h' } else { 'l' });
    }

    let at = if origin {
        (s.y.saturating_sub(s.top), s.x.saturating_sub(s.left))
    } else {
        (s.y, s.x)
    };
    // A pending wrap left of the right bound outlived the margin that set it
    // (DECLRMM was reset since, which leaves margins full): set that margin
    // again just for the print.
    let right_bound = if s.x < s.right { s.right } else { s.cols };
    let stray = s.pending_wrap && s.x + 1 != right_bound;
    if stray {
        let _ = write!(out, "\x1b[?69h\x1b[1;{}s", s.x + 1);
    }
    if s.pending_wrap {
        pending_wrap_cell(s.grid(), s.y, s.x, at, target, out);
    } else {
        cup(at.0 as u32, at.1 as u32, out);
    }
    if stray {
        out.extend_from_slice(b"\x1b[?69l");
        if s.lr_mode() {
            out.extend_from_slice(b"\x1b[?69h");
        }
    }

    if s.g0 != Charset::Ascii {
        designate(b'(', s.g0, out);
    }
    if s.g1 != Charset::Ascii {
        designate(b')', s.g1, out);
    }
    if s.shift_out {
        out.push(0x0e);
    }

    for (n, on) in s.modes.iter().filter(|(n, _)| **n != 6) {
        let _ = write!(out, "\x1b[?{n}{}", if *on { 'h' } else { 'l' });
    }
    if s.ansi_insert {
        out.extend_from_slice(b"\x1b[4h");
    }
    if s.ansi_newline {
        out.extend_from_slice(b"\x1b[20h");
    }
    if s.app_keypad {
        out.extend_from_slice(b"\x1b=");
    }
    if s.cursor_shape != 0 {
        let _ = write!(out, "\x1b[{} q", s.cursor_shape);
    }
    if let Some(n) = s.modify_other_keys {
        let _ = write!(out, "\x1b[>4;{n}m");
    }

    if target.titles {
        if !s.window_title.is_empty() {
            osc("2", &s.window_title, out);
        }
        if !s.icon_title.is_empty() {
            osc("1", &s.icon_title, out);
        }
    }
    if target.cwd
        && let Some(cwd) = &s.cwd
    {
        osc("7", cwd, out);
    }
    if target.user_vars {
        for (name, value) in &s.user_vars {
            osc("1337", &format!("SetUserVar={name}={value}"), out);
        }
    }
    if target.palette {
        for (i, spec) in &s.palette {
            osc("4", &format!("{i};{spec}"), out);
        }
        for (n, spec) in &s.dynamic {
            osc(&n.to_string(), spec, out);
        }
    }

    sgr(&s.pen, target, out);
    if target.hyperlinks && s.pen.hyperlink.is_some() {
        osc8(s.pen.hyperlink.as_ref(), out);
    }
    std::mem::take(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::grid::Line;
    use crate::term::tests::dims;
    use crate::term::{Effect, Output, Term};
    use crate::testgen::{Rng, Vocab, png, stream};

    /// What a term reported while being fed.
    #[derive(Default)]
    pub struct Seen {
        pub out: Output,
        pub rows: Vec<Row>,
        pub placements: BTreeMap<u64, Placement>,
        pub webps: Webps,
    }

    /// Feeds `bytes` in one call, collecting what the term reports; true
    /// when the parser reached its ground state.
    pub fn watch(term: &mut Term, bytes: &[u8], seen: &mut Seen) -> bool {
        use crate::image::NoImageSource;
        let mut ground = false;
        term.feed(bytes, &mut NoImageSource, &mut seen.out, &mut |e| match e {
            Effect::Image(hash, webp) => {
                seen.webps.insert(hash, webp.to_vec());
            }
            Effect::Placement(p) => {
                seen.placements.insert(p.id, p.clone());
            }
            Effect::Frozen { line, .. } => seen.rows.push(line.to_row()),
            Effect::Ground(..) => ground = true,
            Effect::Resolved(_) | Effect::HistoryErased { .. } => {}
        });
        ground
    }

    /// An image region: lines `start..start + len` show rows `y0..y1` of the
    /// source of `key` (image, its size, source x and width, col, cols, z).
    type Region = (
        usize,
        usize,
        (ImageHash, u32, u32, u32, u32, u16, u16, i32),
        u32,
        u32,
    );

    /// What the lines show of images, merged where a line continues the
    /// source rectangle of the line above. A run placed in pieces then equals
    /// one placed whole, and a placement equals a restored run of its rows.
    pub fn regions(lines: &[&[ImageMark]], placements: &BTreeMap<u64, Placement>) -> Vec<Region> {
        let mut done = Vec::new();
        let mut open: Vec<Region> = Vec::new();
        for (i, marks) in lines.iter().enumerate() {
            let mut next = Vec::new();
            for m in marks.iter() {
                let p = &placements[&m.placement];
                let [x, y0, w, h] = p.source_rows(m.row, m.row + 1);
                let key = (p.image, p.width, p.height, x, w, p.col, p.cols, p.z);
                match open.iter().position(|r| r.2 == key && r.4 == y0) {
                    Some(k) => {
                        let mut r = open.swap_remove(k);
                        (r.1, r.4) = (r.1 + 1, y0 + h);
                        next.push(r);
                    }
                    None => next.push((i, 1, key, y0, y0 + h)),
                }
            }
            done.append(&mut open);
            open = next;
        }
        done.append(&mut open);
        done.sort();
        done
    }

    fn grid_regions(grid: &Grid, s: &State) -> Vec<Region> {
        let placements = s
            .images
            .placed
            .iter()
            .map(|(id, p)| (*id, p.public.clone()))
            .collect();
        let marks: Vec<&[ImageMark]> = grid.lines.iter().map(|l| &l.images[..]).collect();
        regions(&marks, &placements)
    }

    fn line_difference(name: &str, a: &Line, b: &Line) -> String {
        let cell = a
            .cells
            .iter()
            .zip(&b.cells)
            .position(|(x, y)| x != y)
            .map(|i| format!("\n  cell {i}: {:?}\n       vs {:?}", a.cells[i], b.cells[i]))
            .unwrap_or_default();
        format!(
            "{name}: {:?}\n  vs {:?}{cell}",
            (a.wrapped, a.kind, &a.annotations, a.to_row().text()),
            (b.wrapped, b.kind, &b.annotations, b.to_row().text()),
        )
    }

    /// The first field in which two states differ, readable. The wrap flag of
    /// the last line of a screen under 3 rows is ignored: it cannot be
    /// produced without scrolling. Images compare by what the lines show,
    /// not by ids.
    pub fn difference(a: &State, b: &State) -> Option<String> {
        difference_of(a, b, true)
    }

    fn difference_of(a: &State, b: &State, images: bool) -> Option<String> {
        for (name, ga, gb) in [
            ("primary", &a.primary, &b.primary),
            ("alternate", &a.alternate, &b.alternate),
        ] {
            // Below 3 rows no scroll region leaves the last row out.
            let last = if ga.lines.len() < 3 {
                ga.lines.len().saturating_sub(1)
            } else {
                usize::MAX
            };
            let differs = |(i, (x, y)): &(usize, (&Line, &Line))| {
                x.cells != y.cells
                    || x.kind != y.kind
                    || x.annotations != y.annotations
                    || (*i != last && x.wrapped != y.wrapped)
            };
            let lines = ga.lines.iter().zip(&gb.lines).enumerate();
            if let Some((i, (x, y))) = lines.clone().find(|e| differs(e)) {
                return Some(line_difference(&format!("{name} line {i}"), x, y));
            }
            if images {
                let (ra, rb) = (grid_regions(ga, a), grid_regions(gb, b));
                if ra != rb {
                    return Some(format!("{name} images: {ra:?}\n  vs {rb:?}"));
                }
            }
        }
        macro_rules! fields {
            ($($f:ident),*) => {$(
                if a.$f != b.$f {
                    return Some(format!("{}: {:?} != {:?}", stringify!($f), a.$f, b.$f));
                }
            )*};
        }
        fields!(
            cols,
            rows,
            alt_active,
            x,
            y,
            pending_wrap,
            cursor_shape,
            pen,
            g0,
            g1,
            shift_out,
            top,
            bottom,
            left,
            right,
            tabs,
            saved,
            modes,
            ansi_insert,
            ansi_newline,
            app_keypad,
            saved_modes,
            kitty,
            modify_other_keys,
            window_title,
            icon_title,
            cwd,
            user_vars,
            palette,
            dynamic
        );
        None
    }

    fn feed(term: &mut Term, bytes: &[u8]) {
        term.feed(
            bytes,
            &mut crate::image::NoImageSource,
            &mut Output::default(),
            &mut |_| {},
        );
    }

    /// A restore of `state` for a full target, with the images `seen`
    /// collected, as a kitty terminal gets it.
    pub fn restore_seen(state: &State, history: &[Row], seen: &Seen) -> Vec<u8> {
        let placements = placement_refs(state, history)
            .into_iter()
            .map(|id| (id, seen.placements[&id].clone()))
            .collect();
        kitty(&restore(
            state,
            &Target::FULL,
            history,
            &placements,
            &seen.webps,
        ))
    }

    /// `bytes` through a fresh kitty adapter, for the engine to read back.
    pub fn kitty(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        crate::Adapter::new(&Target::FULL).adapt(bytes, &mut out);
        out
    }

    #[test]
    fn round_trip_from_any_cut() {
        for seed in 0..80 {
            let mut rng = Rng::new(seed);
            let d = dims(rng.range(20, 100) as u16, rng.range(5, 30) as u16);
            let input = stream(&mut rng, 2_000, d, Vocab { kitty_ids: false });
            let mut a = Term::new(d);
            let mut seen = Seen::default();
            let mut cuts = Vec::new();
            let mut at = 0;
            while at < input.len() {
                let end = (at + 37).min(input.len());
                // Byte by byte up to the first ground, so the cut is exact.
                let mut i = at;
                while i < end {
                    let ground = watch(&mut a, &input[i..i + 1], &mut seen);
                    i += 1;
                    // Inside a chunked upload a restore cannot pick up the
                    // program's remaining chunks.
                    if ground && a.state().images.upload.is_none() {
                        cuts.push((i, a.state().clone()));
                        break;
                    }
                }
                watch(&mut a, &input[i..end], &mut seen);
                at = end;
            }
            let last = a.state();
            for (cut, state) in cuts {
                let mut b = Term::new(d);
                feed(&mut b, &restore_seen(&state, &[], &seen));
                if let Some(diff) = difference(&state, b.state()) {
                    panic!(
                        "seed {seed} cut {cut}: {diff}\n{}",
                        context(&input[..cut], &state)
                    );
                }
                // The restored terminal holds every image as a kitty layer;
                // the live test covers how images go.
                feed(&mut b, &input[cut..]);
                if let Some(diff) = difference_of(last, b.state(), false) {
                    panic!("seed {seed} cut {cut}, then the rest: {diff}");
                }
            }
        }
    }

    #[test]
    fn a_wrapped_last_row_is_restored() {
        let d = dims(10, 4);
        let mut a = Term::new(d);
        // Row 2 wraps into row 3 and turns double width; scrolling down
        // makes it the last row, still wrapped.
        feed(&mut a, b"\x1b[3;1Habcdefghijkl\x1b[3;1H\x1b#6\x1b[T");
        let last = &a.state().primary.lines[3];
        assert!(last.wrapped && last.kind == LineKind::DoubleWidth);
        let mut b = Term::new(d);
        feed(&mut b, &restore_seen(a.state(), &[], &Seen::default()));
        assert_eq!(difference(a.state(), b.state()), None);
        // A line feed at the bottom scrolls it up, wrap flag and all.
        feed(&mut a, b"\x1b[4;1H\n");
        feed(&mut b, b"\x1b[4;1H\n");
        assert!(b.state().primary.lines[2].wrapped);
    }

    fn context(before: &[u8], s: &State) -> String {
        format!(
            "input tail {:?}\ncursor ({}, {}) wrap {} origin {} region {}..{} x {}..{} lr {} cols {} rows {} alt {}",
            String::from_utf8_lossy(&before[before.len().saturating_sub(160)..]),
            s.y,
            s.x,
            s.pending_wrap,
            s.mode(6),
            s.top,
            s.bottom,
            s.left,
            s.right,
            s.lr_mode(),
            s.cols,
            s.rows,
            s.alt_active
        )
    }

    #[test]
    fn a_state_survives_postcard() {
        let d = dims(50, 15);
        let mut t = Term::new(d);
        let vocab = Vocab { kitty_ids: true };
        feed(&mut t, &stream(&mut Rng::new(3), 5_000, d, vocab));
        let bytes = postcard::to_allocvec(t.state()).unwrap();
        let back: State = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(&back, t.state());
    }

    #[test]
    fn a_blank_keyframe_is_small() {
        // About 360 KB when every cell carried its attributes.
        let bytes = postcard::to_allocvec(&State::new(dims(200, 60))).unwrap();
        assert!(bytes.len() < 4096, "{} bytes", bytes.len());
    }

    fn png_command(w: u32, h: u32, keys: &str) -> Vec<u8> {
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 3) as u8).collect();
        let data = crate::image::base64_encode(&png(w, h, &rgba));
        format!("\x1b_G{keys},f=100;{data}\x1b\\").into_bytes()
    }

    #[test]
    fn a_basic_target_downgrades_colours_and_drops_links_and_images() {
        let mut t = Term::new(dims(20, 5));
        let mut seen = Seen::default();
        watch(
            &mut t,
            b"\x1b[38;2;255;0;0m\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\",
            &mut seen,
        );
        watch(&mut t, &png_command(4, 4, "a=T"), &mut seen);
        let none = BTreeMap::new();
        let bytes = restore(t.state(), &Target::BASIC, &[], &none, &BTreeMap::new());
        let bytes = String::from_utf8(bytes).unwrap();
        assert!(bytes.contains("38;5;196"), "{bytes:?}");
        assert!(!bytes.contains("38;2"), "{bytes:?}");
        assert!(!bytes.contains("\x1b]8"), "{bytes:?}");
        assert!(!bytes.contains("\x1b_"), "{bytes:?}");
        let placements = placement_refs(t.state(), &[])
            .into_iter()
            .map(|id| (id, seen.placements[&id].clone()))
            .collect();
        let full = restore(t.state(), &Target::FULL, &[], &placements, &seen.webps);
        let full = String::from_utf8(full).unwrap();
        assert!(full.contains("\x1b]8;;http://x\x1b\\") && full.contains("\x1b_gmerkt;i;"));
        assert!(full.contains("\x1b_gmerkt;p;"));
    }

    #[test]
    fn without_styled_underlines_a_curl_is_a_plain_underline() {
        let attrs = Attrs {
            underline: Underline::Curly,
            underline_color: Color::Indexed(3),
            ..Attrs::default()
        };
        let plain = Target {
            styled_underline: false,
            ..Target::FULL
        };
        let mut out = Vec::new();
        sgr(&attrs, &plain, &mut out);
        assert_eq!(out, b"\x1b[0;4m");
        out.clear();
        sgr(&attrs, &Target::FULL, &mut out);
        assert_eq!(out, b"\x1b[0;4:3;58;5;3m");
    }

    fn row_regions(rows: &[Row], placements: &BTreeMap<u64, Placement>) -> Vec<Region> {
        let marks: Vec<&[ImageMark]> = rows.iter().map(|r| &r.images[..]).collect();
        regions(&marks, placements)
    }

    #[test]
    fn history_freezes_again_as_the_same_rows() {
        let d = dims(60, 12);
        let mut a = Term::new(d);
        let mut seen = Seen::default();
        let vocab = Vocab { kitty_ids: false };
        watch(
            &mut a,
            &stream(&mut Rng::new(13), 30_000, d, vocab),
            &mut seen,
        );
        let rows = &seen.rows;
        assert!(rows.len() >= 50 && rows.iter().any(|r| r.wrapped));
        let history = &rows[rows.len() - 50..];
        assert!(history.iter().any(|r| !r.images.is_empty()));
        let mut b = Term::new(d);
        let mut again = Seen::default();
        watch(
            &mut b,
            &restore_seen(&State::new(d), history, &seen),
            &mut again,
        );
        let without_images = |rows: &[Row]| -> Vec<Row> {
            rows.iter()
                .map(|r| Row {
                    images: Vec::new(),
                    ..r.clone()
                })
                .collect()
        };
        assert_eq!(without_images(&again.rows), without_images(history));
        assert_eq!(
            row_regions(&again.rows, &again.placements),
            row_regions(history, &seen.placements)
        );
        assert!(b.state().primary.is_blank());
    }

    #[test]
    fn a_page_draws_exactly_its_image_rows() {
        let mut t = Term::new(dims(80, 24));
        let mut seen = Seen::default();
        let lines: String = (0..10).map(|n| format!("{n}\r\n")).collect();
        watch(&mut t, lines.as_bytes(), &mut seen);
        // 10x100 pixels in 10x20 cells: 5 rows, on screen lines 10..=14.
        watch(&mut t, &png_command(10, 100, "a=T"), &mut seen);
        watch(&mut t, "\r\n".repeat(40).as_bytes(), &mut seen);
        let rows = &seen.rows;
        let p = seen.placements.values().next().unwrap().clone();
        let marked: Vec<usize> = (0..rows.len())
            .filter(|&i| !rows[i].images.is_empty())
            .collect();
        assert_eq!(marked, [10, 11, 12, 13, 14]);
        let mut out = Vec::new();
        rows_bytes(
            &rows[12..20],
            &Target::FULL,
            &seen.placements,
            &seen.webps,
            &mut out,
        );
        let native = String::from_utf8(out.clone()).unwrap();
        assert_eq!(native.matches("\x1b_gmerkt;i;").count(), 1);
        assert_eq!(native.matches("\x1b_gmerkt;p;").count(), 1);
        assert!(native.contains(",k=2,n=3,"), "{native:?}");
        let out = String::from_utf8(kitty(&out)).unwrap();
        assert_eq!(out.matches("\x1b_Ga=t,").count(), 1);
        assert_eq!(out.matches("\x1b_Ga=p,").count(), 1);
        let [x, y, w, h] = p.source_rows(2, 5);
        let expected = format!("x={x},y={y},w={w},h={h},c=1,r=3,");
        assert!(out.contains(&expected), "{out:?}");
    }
}
