//! What one frame draws: the view's lines as spans, runs of cells that share
//! a style, and the runs of image cells among them, built from alacritty's
//! cells. Colours stay what a cell names (the default foreground or
//! background, an indexed colour, RGB) until the pipeline resolves them
//! against the frame's palette, so a palette change rebuilds no span.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{
    Color as TermColor, CursorShape as TermCursor, NamedColor, Rgb,
};
use iced::Font;
use kraxn::TerminalInfo;
use unicode_width::UnicodeWidthChar;

use crate::Terminal;
use crate::cache::{palette_generation, row_key};
use crate::geometry::CellMetrics;
use crate::images::{self, Placed, Placements};
use crate::pager::{History, ViewLine};
use crate::pipeline::{
    CursorShape, CursorSpec, Frame, FrameImage, FrameRow, Highlight, ProgressBar,
};
use crate::progress::Progress;
use crate::style::Style;

/// A colour as a cell names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Color {
    /// The palette's foreground.
    Foreground,
    /// The palette's background.
    Background,
    /// 0 to 15 from the palette; the cube and the greys by convention.
    Indexed(u8),
    Rgb([u8; 3]),
}

/// A cell's attributes besides its colours and its underline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct StyleFlags(u8);

impl StyleFlags {
    pub(crate) const BOLD: StyleFlags = StyleFlags(1);
    pub(crate) const ITALIC: StyleFlags = StyleFlags(1 << 1);
    pub(crate) const DIM: StyleFlags = StyleFlags(1 << 2);
    pub(crate) const REVERSE: StyleFlags = StyleFlags(1 << 3);
    pub(crate) const INVISIBLE: StyleFlags = StyleFlags(1 << 4);
    pub(crate) const STRIKETHROUGH: StyleFlags = StyleFlags(1 << 5);

    pub(crate) fn has(self, flag: StyleFlags) -> bool {
        self.0 & flag.0 != 0
    }

    fn with(self, flag: StyleFlags) -> StyleFlags {
        StyleFlags(self.0 | flag.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// How a run of cells is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CellStyle {
    pub fg: Color,
    pub bg: Color,
    pub flags: StyleFlags,
    pub underline: Underline,
    /// `None`: the foreground's.
    pub underline_color: Option<Color>,
}

impl Default for CellStyle {
    fn default() -> CellStyle {
        CellStyle {
            fg: Color::Foreground,
            bg: Color::Background,
            flags: StyleFlags::default(),
            underline: Underline::None,
            underline_color: None,
        }
    }
}

/// Cells `start_col..start_col + cell_count` of one row, which share a
/// style. Every char of `text` lands in the column its width gives it: a
/// combining mark in its base's cell, a wide char over two.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CellSpan {
    pub start_col: u16,
    pub cell_count: u16,
    pub text: String,
    pub style: CellStyle,
}

/// The colours cells are drawn in. A program's own colours (OSC 4, 10, 11
/// and 12) replace those it names; the rest come from here.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Palette {
    /// ANSI colours 0 to 15.
    pub ansi: [[u8; 3]; 16],
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
}

impl From<&TerminalInfo> for Palette {
    fn from(info: &TerminalInfo) -> Palette {
        Palette {
            ansi: info.palette,
            foreground: info.foreground,
            background: info.background,
            cursor: info.cursor,
        }
    }
}

impl Default for Palette {
    /// The colours of `TerminalInfo::default()`, which a recorder answers
    /// colour queries with when its host sets none.
    fn default() -> Palette {
        Palette::from(&TerminalInfo::default())
    }
}

impl Palette {
    /// This palette with the colours a program set on the live screen.
    fn with(mut self, colors: &Colors) -> Palette {
        let pick = |set: Option<Rgb>, slot: &mut [u8; 3]| {
            if let Some(c) = set {
                *slot = [c.r, c.g, c.b];
            }
        };
        for (k, slot) in self.ansi.iter_mut().enumerate() {
            pick(colors[k], slot);
        }
        pick(colors[NamedColor::Foreground], &mut self.foreground);
        pick(colors[NamedColor::Background], &mut self.background);
        pick(colors[NamedColor::Cursor], &mut self.cursor);
        self
    }
}

/// An image's pixels as RGBA, decoded once per hash.
pub(crate) struct ImagePixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl fmt::Debug for ImagePixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImagePixels({}x{})", self.width, self.height)
    }
}

/// The cells of one view line and what they refer to.
pub(crate) struct Line<'a> {
    pub cells: &'a [Cell],
    /// The colours the program of these cells set.
    pub colors: &'a Colors,
    pub images: &'a dyn Placements,
}

impl<'a> Line<'a> {
    pub(crate) fn of(view: &ViewLine<'a>) -> Line<'a> {
        Line {
            cells: &view.term.grid()[view.line][..],
            colors: view.term.colors(),
            images: view.images,
        }
    }
}

/// A view line copied out of its Term: quick select draws what it labelled
/// while output goes on.
pub(crate) struct Frozen {
    cells: Vec<Cell>,
    colors: Colors,
    images: HashMap<u32, Placed>,
}

impl Frozen {
    pub(crate) fn new(view: &ViewLine<'_>) -> Frozen {
        let cells = view.term.grid()[view.line][..].to_vec();
        let images = cells
            .iter()
            .filter_map(images::cell_ref)
            .filter_map(|(key, ..)| Some((key, view.images.get(key)?.clone())))
            .collect();
        Frozen {
            cells,
            colors: *view.term.colors(),
            images,
        }
    }

    pub(crate) fn line(&self) -> Line<'_> {
        Line {
            cells: &self.cells,
            colors: &self.colors,
            images: &self.images,
        }
    }
}

/// A char drawn instead of the cells it covers, from column `col` on.
#[derive(Clone, Copy)]
pub(crate) struct Patch {
    pub col: usize,
    pub c: char,
    pub style: CellStyle,
}

/// What the widget adds to the terminal's lines.
pub(crate) struct Setup<'a> {
    pub font: Font,
    pub font_size: f32,
    pub metrics: CellMetrics,
    pub style: &'a Style,
    /// The OSC 8 link under the pointer: its cells are underlined.
    pub hovered: Option<&'a Hyperlink>,
    /// What the input method composes, shown at the cursor.
    pub preedit: Option<&'a str>,
    /// The cursor is drawn: `Some(focused)`; `None` while it blinks off.
    pub cursor: Option<bool>,
}

/// The frame `terminal` shows: its lines, or quick select's frozen ones with
/// their labels, the selection, the cursor and the progress bar.
pub(crate) fn frame<H: History>(terminal: &Terminal<H>, setup: &Setup<'_>) -> Frame {
    let palette = match &setup.style.palette {
        Some(palette) => palette.clone(),
        None => Palette::from(terminal.info()),
    }
    .with(terminal.term.colors());
    let dims = terminal.dims();
    let mut frame = Frame {
        cols: dims.cols,
        rows: dims.rows,
        metrics: setup.metrics,
        font: setup.font,
        font_size: setup.font_size,
        palette_generation: palette_generation(&palette),
        palette,
        lines: Vec::with_capacity(dims.rows.into()),
        images: Vec::new(),
        highlights: Vec::new(),
        cursor: None,
        progress: None,
    };
    frame.progress = terminal.progress.map(|p| progress(p, &frame.palette));
    if let Some(quick) = terminal.quick.borrow().as_ref() {
        // Labels in the accent colour, over its tint on every cell of a
        // match still possible.
        let accent = frame.palette.ansi[3];
        let tint = iced::Color::from_rgba8(accent[0], accent[1], accent[2], 0.35);
        let label = CellStyle {
            fg: Color::Rgb(frame.palette.background),
            bg: Color::Rgb(accent),
            flags: StyleFlags::BOLD,
            ..CellStyle::default()
        };
        let mut patches: Vec<Vec<Patch>> = vec![Vec::new(); quick.lines.len()];
        for (text, cells) in quick.hints.shown() {
            for &(y, x) in cells {
                highlight(&mut frame.highlights, y, x, x + 1, tint);
            }
            let (y, x) = cells[0];
            for (k, c) in text.chars().enumerate() {
                patches[y].push(Patch {
                    col: x + k,
                    c,
                    style: label,
                });
            }
        }
        for (y, frozen) in quick.lines.iter().enumerate() {
            patches[y].sort_by_key(|p| p.col);
            push_row(&mut frame, y, &frozen.line(), None, &patches[y]);
        }
        return frame;
    }

    let lines = terminal.lines();
    let cursor = terminal.cursor(&lines);
    let preedit: Vec<Patch> = match (cursor, setup.preedit) {
        (Some((_, col, _)), Some(text)) => preedit(usize::from(col), text),
        _ => Vec::new(),
    };
    for (y, view) in lines.iter().enumerate() {
        let patches = match cursor {
            Some((row, ..)) if usize::from(row) == y => &preedit[..],
            _ => &[],
        };
        push_row(&mut frame, y, &Line::of(view), setup.hovered, patches);
    }
    if let Some(selection) = terminal.selection.borrow().as_ref() {
        for (y, view) in lines.iter().enumerate() {
            if let Some((first, last)) = selection.columns(view.at, view.term.columns()) {
                highlight(
                    &mut frame.highlights,
                    y,
                    first,
                    last + 1,
                    setup.style.selection,
                );
            }
        }
    }
    frame.cursor = match (cursor, setup.cursor) {
        (Some((row, col, shape)), Some(focused)) => {
            let shape = match shape {
                TermCursor::Block => Some(CursorShape::Block),
                TermCursor::Underline => Some(CursorShape::Underline),
                TermCursor::Beam => Some(CursorShape::Bar),
                TermCursor::HollowBlock => Some(CursorShape::Hollow),
                TermCursor::Hidden => None,
            };
            shape.map(|shape| CursorSpec {
                col,
                row,
                shape,
                focused,
            })
        }
        _ => None,
    };
    frame
}

/// The bar a program's OSC 9;4 progress shows as.
fn progress(progress: Progress, palette: &Palette) -> ProgressBar {
    let part = |pct: u8| f32::from(pct) / 100.0;
    let (color, part, alpha) = match progress {
        Progress::Normal(pct) => (palette.ansi[4], part(pct), 1.0),
        Progress::Error(pct) => (palette.ansi[1], part(pct), 1.0),
        Progress::Paused(pct) => (palette.ansi[3], part(pct), 1.0),
        Progress::Indeterminate => (palette.ansi[4], 1.0, 0.5),
    };
    ProgressBar { part, color, alpha }
}

/// Tints cells `from..to` of view line `y`, joined to the last tint when it
/// ends where this one starts.
fn highlight(out: &mut Vec<Highlight>, y: usize, from: usize, to: usize, color: iced::Color) {
    let (row, from, to) = (y as u16, from as u16, to as u16);
    if let Some(last) = out.last_mut()
        && last.row == row
        && last.to == from
        && last.color == color
    {
        last.to = to;
        return;
    }
    out.push(Highlight {
        row,
        from,
        to,
        color,
    });
}

/// The input method's composition at column `col`, underlined.
fn preedit(col: usize, text: &str) -> Vec<Patch> {
    let style = CellStyle {
        underline: Underline::Single,
        ..CellStyle::default()
    };
    let mut col = col;
    let mut out = Vec::new();
    for c in text.chars() {
        let width = c.width().unwrap_or(0);
        if width == 0 {
            continue;
        }
        out.push(Patch { col, c, style });
        col += width;
    }
    out
}

fn push_row(
    frame: &mut Frame,
    y: usize,
    line: &Line<'_>,
    hovered: Option<&Hyperlink>,
    patches: &[Patch],
) {
    let spans = spans(y as u16, line, hovered, patches, &mut frame.images);
    frame.lines.push(FrameRow {
        key: row_key(&spans, frame.font, frame.font_size),
        spans,
    });
}

/// The spans of view line `y`; its image runs go to `images`. Cells of
/// `hovered` are underlined; `patches`, ordered by column, replace the cells
/// they cover.
fn spans(
    y: u16,
    line: &Line<'_>,
    hovered: Option<&Hyperlink>,
    patches: &[Patch],
    images: &mut Vec<FrameImage>,
) -> Vec<CellSpan> {
    let mut spans = Spans::default();
    let mut runs: Vec<Run<'_>> = Vec::new();
    let mut patches = patches.iter().peekable();
    let mut col = 0;
    while col < line.cells.len() {
        // A patch that starts under a char drawn already is lost.
        while patches.next_if(|p| p.col < col).is_some() {}
        if let Some(patch) = patches.next_if(|p| p.col == col) {
            let width = patch.c.width().unwrap_or(1).max(1);
            spans.push(col, width, patch.c, &[], patch.style);
            col += width;
            continue;
        }
        let cell = &line.cells[col];
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        // A wide char a patch cuts in half is not drawn.
        if spacer(cell) || (wide && patches.peek().is_some_and(|p| p.col == col + 1)) {
            spans.close();
            col += 1;
            continue;
        }
        if let Some((key, row, image_col)) = images::cell_ref(cell) {
            if let Some(placed) = line.images.get(key) {
                match runs.last_mut() {
                    Some(run)
                        if run.key == key
                            && run.row == row
                            && run.start + run.count == col
                            && run.image_col + run.count == image_col =>
                    {
                        run.count += 1;
                    }
                    _ => runs.push(Run {
                        placed,
                        key,
                        row,
                        image_col,
                        start: col,
                        count: 1,
                    }),
                }
            }
            // The image covers the cell; the background the text left
            // shows where the image is transparent.
            let style = CellStyle {
                bg: color(cell.bg, line.colors),
                ..CellStyle::default()
            };
            spans.push(col, 1, ' ', &[], style);
            col += 1;
            continue;
        }
        let width = if wide { 2 } else { 1 };
        let marks = cell.zerowidth().unwrap_or_default();
        spans.push(col, width, cell.c, marks, style(cell, line.colors, hovered));
        col += width;
    }
    images.extend(runs.into_iter().map(|run| run.image(y)));
    spans.finish()
}

/// Cells `start..start + count` of a view line show columns `image_col..` of
/// row `row` of a placed run.
struct Run<'a> {
    placed: &'a Placed,
    key: u32,
    row: usize,
    image_col: usize,
    start: usize,
    count: usize,
}

impl Run<'_> {
    fn image(self, y: u16) -> FrameImage {
        let p = self.placed;
        let [x, top, w, h] = p.source.map(|v| v as f32);
        let (cols, rows) = (f32::from(p.cols.max(1)), f32::from(p.rows.max(1)));
        let left = x + self.image_col as f32 * w / cols;
        let right = x + (self.image_col + self.count) as f32 * w / cols;
        let upper = top + self.row as f32 * h / rows;
        let lower = top + (self.row + 1) as f32 * h / rows;
        FrameImage {
            row: y,
            start_col: self.start as u16,
            cell_count: self.count as u16,
            source: [left, upper, right, lower],
            image: p.image,
            pixels: Arc::clone(&p.pixels),
        }
    }
}

/// Spans being built from cells left to right.
#[derive(Default)]
struct Spans {
    spans: Vec<CellSpan>,
    /// The last span takes no more cells.
    closed: bool,
}

impl Spans {
    /// Cells `col..col + width` show `c` and its combining `marks`.
    fn push(&mut self, col: usize, width: usize, c: char, marks: &[char], style: CellStyle) {
        // The pipeline lays a span's chars out by their widths: a char whose
        // width differs from the cells it covers gets a span of its own.
        let fits = c.width().unwrap_or(0) == width;
        match self.spans.last_mut() {
            Some(last)
                if fits
                    && !self.closed
                    && last.style == style
                    && usize::from(last.start_col + last.cell_count) == col =>
            {
                last.text.push(c);
                last.text.extend(marks);
                last.cell_count += width as u16;
            }
            _ => {
                let mut text = String::from(c);
                text.extend(marks);
                self.spans.push(CellSpan {
                    start_col: col as u16,
                    cell_count: width as u16,
                    text,
                    style,
                });
            }
        }
        self.closed = !fits;
    }

    fn close(&mut self) {
        self.closed = true;
    }

    /// The spans, without the blanks that draw nothing at the end.
    fn finish(mut self) -> Vec<CellSpan> {
        while let Some(last) = self.spans.last_mut() {
            if last.style != CellStyle::default() {
                break;
            }
            let kept = last.text.trim_end_matches(' ').len();
            let blanks = last.text.len() - kept;
            if blanks == 0 {
                break;
            }
            last.text.truncate(kept);
            last.cell_count -= blanks as u16;
            if !last.text.is_empty() {
                break;
            }
            self.spans.pop();
        }
        self.spans
    }
}

/// How `cell` is drawn; a cell of `hovered` is underlined.
fn style(cell: &Cell, colors: &Colors, hovered: Option<&Hyperlink>) -> CellStyle {
    let mut flags = StyleFlags::default();
    for (flag, style) in [
        (Flags::BOLD, StyleFlags::BOLD),
        (Flags::ITALIC, StyleFlags::ITALIC),
        (Flags::DIM, StyleFlags::DIM),
        (Flags::INVERSE, StyleFlags::REVERSE),
        (Flags::HIDDEN, StyleFlags::INVISIBLE),
        (Flags::STRIKEOUT, StyleFlags::STRIKETHROUGH),
    ] {
        if cell.flags.contains(flag) {
            flags = flags.with(style);
        }
    }
    // Alacritty keeps one underline style set.
    let mut underline = [
        (Flags::DOUBLE_UNDERLINE, Underline::Double),
        (Flags::UNDERCURL, Underline::Curly),
        (Flags::DOTTED_UNDERLINE, Underline::Dotted),
        (Flags::DASHED_UNDERLINE, Underline::Dashed),
        (Flags::UNDERLINE, Underline::Single),
    ]
    .into_iter()
    .find_map(|(flag, underline)| cell.flags.contains(flag).then_some(underline))
    .unwrap_or_default();
    if underline == Underline::None
        && hovered.is_some_and(|link| cell.hyperlink().as_ref() == Some(link))
    {
        underline = Underline::Single;
    }
    CellStyle {
        fg: color(cell.fg, colors),
        bg: color(cell.bg, colors),
        flags,
        underline,
        underline_color: cell.underline_color().map(|c| color(c, colors)),
    }
}

/// The colour a cell names. Alacritty's `Colors` holds only what the
/// program set (OSC 4, 10, 11, 12); the 16 ANSI colours and the defaults
/// stay the palette's, which takes those of the live screen, and the cube
/// and greys follow xterm unless the program set them.
fn color(c: TermColor, colors: &Colors) -> Color {
    let rgb = |c: Rgb| Color::Rgb([c.r, c.g, c.b]);
    match c {
        TermColor::Spec(c) => rgb(c),
        TermColor::Indexed(i @ 16..=255) => colors[usize::from(i)].map_or(Color::Indexed(i), rgb),
        TermColor::Indexed(i) => Color::Indexed(i),
        TermColor::Named(NamedColor::Background) => Color::Background,
        TermColor::Named(n) => match n as usize {
            i @ 0..=15 => Color::Indexed(i as u8),
            // The dim variants of the eight base colours.
            i @ 259..=266 => Color::Indexed((i - 259) as u8),
            _ => Color::Foreground,
        },
    }
}

/// The right half of a wide char, or the blank before one wrapped to the
/// next line: drawn with the char.
pub(crate) fn spacer(cell: &Cell) -> bool {
    cell.flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}
