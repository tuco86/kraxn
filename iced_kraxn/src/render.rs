//! Draws the view's lines, pages of the scrollback and the live screen, on
//! an iced canvas: cell backgrounds, then images, then glyphs and the cursor,
//! all cached; above them an overlay drawn every time (the link under the
//! pointer).

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color as TermColor, CursorShape, NamedColor};
use iced::widget::canvas::{self, Frame, Geometry};
use iced::widget::text::{LineHeight, Shaping};
use iced::{Color, Font, Pixels, Point, Rectangle, Renderer, Size, Theme, font, mouse};
use kraxn::TerminalInfo;

use crate::hints::Hints;
use crate::images::{self, Placed};
use crate::pager::{LineRef, ViewLine};
use crate::progress::Progress;

const FONT_SIZE: f32 = 14.0;

pub struct Screen<'a> {
    pub lines: Vec<ViewLine<'a>>,
    /// The live Term, whose cursor is drawn.
    pub live: &'a Term<VoidListener>,
    pub info: &'a TerminalInfo,
    pub cache: &'a canvas::Cache,
    pub overlay: Overlay<'a>,
}

/// What the overlay draws besides the cells.
pub(crate) struct Overlay<'a> {
    /// Underline the link under the pointer.
    pub hover_links: bool,
    /// Selected cells: view line, first and last column.
    pub selection: Vec<(usize, usize, usize)>,
    /// Quick select's labels, drawn instead of the rest.
    pub hints: Option<&'a Hints>,
    /// The program's progress: a bar along the top edge.
    pub progress: Option<Progress>,
}

/// Cells `x..x + n` of view line `y` show columns `col..` of row `row` of a
/// placement.
struct ImageRun<'a> {
    placed: &'a Placed,
    key: u32,
    y: usize,
    x: usize,
    n: usize,
    row: usize,
    col: usize,
}

impl<Message> canvas::Program<Message> for Screen<'_> {
    type State = ();

    fn update(
        &self,
        _: &mut (),
        event: &canvas::Event,
        _: Rectangle,
        _: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        // The overlay follows the pointer.
        matches!(
            event,
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. })
        )
        .then(canvas::Action::request_redraw)
    }

    fn mouse_interaction(
        &self,
        _: &(),
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        match cursor.position_in(bounds) {
            Some(p) if self.overlay.hover_links && self.link_at(p).is_some() => {
                mouse::Interaction::Pointer
            }
            _ => mouse::Interaction::default(),
        }
    }

    fn draw(
        &self,
        _: &(),
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let cells = self.cells(renderer, bounds);
        let mut overlay = Frame::new(renderer, bounds.size());
        if let Some(hints) = self.overlay.hints {
            self.draw_hints(&mut overlay, hints);
        } else {
            self.draw_selection(&mut overlay);
            if self.overlay.hover_links
                && let Some(link) = cursor.position_in(bounds).and_then(|p| self.link_at(p))
            {
                self.underline_link(&mut overlay, &link);
            }
        }
        if let Some(progress) = self.overlay.progress {
            self.draw_progress(&mut overlay, progress);
        }
        vec![cells, overlay.into_geometry()]
    }
}

impl Screen<'_> {
    fn cell_size(&self) -> (f32, f32) {
        (
            f32::from(self.info.cell_width),
            f32::from(self.info.cell_height),
        )
    }

    fn draw_progress(&self, frame: &mut Frame, progress: Progress) {
        let palette = |k: usize| rgb(self.info.palette[k]);
        let (color, part) = match progress {
            Progress::Normal(pct) => (palette(4), f32::from(pct) / 100.0),
            Progress::Error(pct) => (palette(1), f32::from(pct) / 100.0),
            Progress::Paused(pct) => (palette(3), f32::from(pct) / 100.0),
            Progress::Indeterminate => (
                Color {
                    a: 0.5,
                    ..palette(4)
                },
                1.0,
            ),
        };
        let width = frame.width() * part;
        frame.fill_rectangle(Point::ORIGIN, Size::new(width, 2.0), color);
    }

    fn draw_selection(&self, frame: &mut Frame) {
        let (w, h) = self.cell_size();
        let selected = Color {
            a: 0.35,
            ..rgb(self.info.foreground)
        };
        for &(y, first, last) in &self.overlay.selection {
            frame.fill_rectangle(
                Point::new(first as f32 * w, y as f32 * h),
                Size::new((last + 1 - first) as f32 * w, h),
                selected,
            );
        }
    }

    /// Tints the cells of every match still possible and puts its label on
    /// its first cell.
    fn draw_hints(&self, frame: &mut Frame, hints: &Hints) {
        let (w, h) = self.cell_size();
        let accent = rgb(self.info.palette[3]);
        let tint = Color { a: 0.35, ..accent };
        let ink = rgb(self.info.background);
        for (label, cells) in hints.shown() {
            for &(y, x) in cells {
                frame.fill_rectangle(
                    Point::new(x as f32 * w, y as f32 * h),
                    Size::new(w, h),
                    tint,
                );
            }
            let (y, x) = cells[0];
            let at = Point::new(x as f32 * w, y as f32 * h);
            frame.fill_rectangle(at, Size::new(label.len() as f32 * w, h), accent);
            frame.fill_text(canvas::Text {
                content: label.to_owned(),
                position: at,
                color: ink,
                size: Pixels(FONT_SIZE),
                line_height: LineHeight::Absolute(Pixels(h)),
                font: Font {
                    weight: font::Weight::Bold,
                    ..Font::MONOSPACE
                },
                shaping: Shaping::Advanced,
                ..canvas::Text::default()
            });
        }
    }

    /// View line and column of the cell under `p`, relative to the canvas.
    fn cell_at(&self, p: Point) -> Option<(usize, usize)> {
        let (w, h) = (
            f32::from(self.info.cell_width.max(1)),
            f32::from(self.info.cell_height.max(1)),
        );
        let (x, y) = ((p.x.max(0.0) / w) as usize, (p.y.max(0.0) / h) as usize);
        let view = self.lines.get(y)?;
        (x < view.term.grid().columns()).then_some((y, x))
    }

    fn link_at(&self, p: Point) -> Option<Hyperlink> {
        let (y, x) = self.cell_at(p)?;
        let view = &self.lines[y];
        view.term.grid()[view.line][Column(x)].hyperlink()
    }

    /// Underlines every shown cell of `link`.
    fn underline_link(&self, frame: &mut Frame, link: &Hyperlink) {
        let (w, h) = (
            f32::from(self.info.cell_width),
            f32::from(self.info.cell_height),
        );
        for (y, view) in self.lines.iter().enumerate() {
            let row = &view.term.grid()[view.line];
            for col in 0..view.term.grid().columns() {
                let cell = &row[Column(col)];
                if spacer(cell) || cell.hyperlink().as_ref() != Some(link) {
                    continue;
                }
                let fg = cell_fg(cell, view.term.colors(), self.info);
                frame.fill_rectangle(
                    Point::new(col as f32 * w, y as f32 * h + h - 1.0),
                    Size::new(cell_span(cell) * w, 1.0),
                    fg,
                );
            }
        }
    }

    /// The cached cells.
    fn cells(&self, renderer: &Renderer, bounds: Rectangle) -> Geometry {
        self.cache.draw(renderer, bounds.size(), |frame| {
            let info = self.info;
            let (w, h) = (f32::from(info.cell_width), f32::from(info.cell_height));
            let background = rgb(info.background);
            let cursor_color = rgb(info.cursor);
            frame.fill_rectangle(Point::ORIGIN, frame.size(), background);

            let cursor = self.live.renderable_content().cursor;
            let mut runs: Vec<ImageRun<'_>> = Vec::new();
            for (y, view) in self.lines.iter().enumerate() {
                let grid = view.term.grid();
                let colors = view.term.colors();
                let row = &grid[view.line];
                let cursor_col = (matches!(view.at, LineRef::Live(_))
                    && cursor.point.line == view.line)
                    .then_some(cursor.point.column.0);
                for col in 0..grid.columns() {
                    let cell = &row[Column(col)];
                    if spacer(cell) {
                        continue;
                    }
                    let (x, top) = (col as f32 * w, y as f32 * h);
                    let mut fg = color(cell.fg, colors, info);
                    let mut bg = color(cell.bg, colors, info);
                    if let Some((key, row, image_col)) = images::cell_ref(cell) {
                        if bg != background {
                            frame.fill_rectangle(Point::new(x, top), Size::new(w, h), bg);
                        }
                        match runs.last_mut() {
                            Some(r)
                                if r.key == key
                                    && r.y == y
                                    && r.row == row
                                    && r.x + r.n == col
                                    && r.col + r.n == image_col =>
                            {
                                r.n += 1;
                            }
                            _ => {
                                if let Some(placed) = view.images.get(key) {
                                    runs.push(ImageRun {
                                        placed,
                                        key,
                                        y,
                                        x: col,
                                        n: 1,
                                        row,
                                        col: image_col,
                                    });
                                }
                            }
                        }
                        continue;
                    }
                    if cell.flags.contains(Flags::INVERSE) {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if cell.flags.contains(Flags::DIM) {
                        fg = dim(fg);
                    }
                    if cursor_col == Some(col)
                        && matches!(cursor.shape, CursorShape::Block | CursorShape::HollowBlock)
                    {
                        bg = cursor_color;
                        fg = background;
                    }
                    let cells = cell_span(cell);
                    if bg != background {
                        frame.fill_rectangle(Point::new(x, top), Size::new(cells * w, h), bg);
                    }
                    if cell.c != ' ' && !cell.flags.contains(Flags::HIDDEN) {
                        let mut content = String::from(cell.c);
                        content.extend(cell.zerowidth().unwrap_or_default());
                        let mut font = Font::MONOSPACE;
                        if cell.flags.contains(Flags::BOLD) {
                            font.weight = font::Weight::Bold;
                        }
                        if cell.flags.contains(Flags::ITALIC) {
                            font.style = font::Style::Italic;
                        }
                        frame.fill_text(canvas::Text {
                            content,
                            position: Point::new(x, top),
                            color: fg,
                            size: Pixels(FONT_SIZE),
                            line_height: LineHeight::Absolute(Pixels(h)),
                            font,
                            shaping: Shaping::Advanced,
                            ..canvas::Text::default()
                        });
                    }
                    if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                        let ul = cell
                            .underline_color()
                            .map_or(fg, |c| color(c, colors, info));
                        let at = Rectangle::new(Point::new(x, top), Size::new(cells * w, h));
                        draw_underline(frame, cell.flags, at, w, ul);
                    }
                    if cell.flags.contains(Flags::STRIKEOUT) {
                        let at = Point::new(x, top + h / 2.0);
                        frame.fill_rectangle(at, Size::new(cells * w, 1.0), fg);
                    }
                }
                if let Some(col) = cursor_col {
                    let (x, top) = (col as f32 * w, y as f32 * h);
                    match cursor.shape {
                        CursorShape::Beam => {
                            frame.fill_rectangle(
                                Point::new(x, top),
                                Size::new(2.0, h),
                                cursor_color,
                            );
                        }
                        CursorShape::Underline => frame.fill_rectangle(
                            Point::new(x, top + h - 2.0),
                            Size::new(w, 2.0),
                            cursor_color,
                        ),
                        _ => {}
                    }
                }
            }
            // A canvas draws text above everything else, so images may come last.
            for run in &runs {
                draw_image_run(frame, run, w, h);
            }
        })
    }
}

/// The right half of a wide char, or the blank before one wrapped to the
/// next line: drawn with the char.
pub(crate) fn spacer(cell: &Cell) -> bool {
    cell.flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}

/// Cells the glyph of `cell` covers.
fn cell_span(cell: &Cell) -> f32 {
    if cell.flags.contains(Flags::WIDE_CHAR) {
        2.0
    } else {
        1.0
    }
}

/// The colour `cell`'s glyph is drawn in.
fn cell_fg(cell: &Cell, colors: &Colors, info: &TerminalInfo) -> Color {
    let fg = if cell.flags.contains(Flags::INVERSE) {
        color(cell.bg, colors, info)
    } else {
        color(cell.fg, colors, info)
    };
    if cell.flags.contains(Flags::DIM) {
        dim(fg)
    } else {
        fg
    }
}

/// Draws the whole image scaled so that the placement's source rectangle
/// fills its cells, clipped to the run's cells.
fn draw_image_run(frame: &mut Frame, run: &ImageRun<'_>, w: f32, h: f32) {
    let p = run.placed;
    let [sx, sy, sw, sh] = p.source.map(|v| v as f32);
    if sw == 0.0 || sh == 0.0 {
        return;
    }
    let (scale_x, scale_y) = (f32::from(p.cols) * w / sw, f32::from(p.rows) * h / sh);
    let (box_x, box_y) = (
        (run.x as f32 - run.col as f32) * w,
        (run.y as f32 - run.row as f32) * h,
    );
    let image = Rectangle {
        x: box_x - sx * scale_x,
        y: box_y - sy * scale_y,
        width: p.width as f32 * scale_x,
        height: p.height as f32 * scale_y,
    };
    let clip = Rectangle {
        x: run.x as f32 * w,
        y: run.y as f32 * h,
        width: run.n as f32 * w,
        height: h,
    };
    frame.with_clip(clip, |frame| frame.draw_image(image, &p.handle));
}

/// The underline style `flags` holds (alacritty keeps one of them set) under
/// the cells `at` covers, `w` wide each, in `ul`.
fn draw_underline(frame: &mut Frame, flags: Flags, at: Rectangle, w: f32, ul: Color) {
    let (x, top, h, span) = (at.x, at.y, at.height, at.width);
    let cells = (span / w).round();
    let line = |frame: &mut Frame, x: f32, y: f32, width: f32| {
        frame.fill_rectangle(Point::new(x, y), Size::new(width, 1.0), ul);
    };
    if flags.contains(Flags::DOUBLE_UNDERLINE) {
        line(frame, x, top + h - 4.0, span);
        line(frame, x, top + h - 2.0, span);
    } else if flags.contains(Flags::UNDERCURL) {
        let base = top + h - 2.5;
        let halves = (cells * 2.0) as usize;
        let path = canvas::Path::new(|b| {
            b.move_to(Point::new(x, base));
            for k in 1..=halves {
                let end = x + k as f32 * w / 2.0;
                let dy = if k % 2 == 1 { -1.5 } else { 1.5 };
                b.quadratic_curve_to(Point::new(end - w / 4.0, base + dy), Point::new(end, base));
            }
        });
        frame.stroke(
            &path,
            canvas::Stroke::default().with_color(ul).with_width(1.0),
        );
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        let mut dx = 0.0;
        while dx < span {
            line(frame, x + dx, top + h - 2.0, 1.0);
            dx += 2.0;
        }
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        for c in 0..cells as usize {
            let cx = x + c as f32 * w;
            line(frame, cx + 0.05 * w, top + h - 2.0, 0.35 * w);
            line(frame, cx + 0.55 * w, top + h - 2.0, 0.35 * w);
        }
    } else {
        line(frame, x, top + h - 3.0, span);
    }
}

fn rgb([r, g, b]: [u8; 3]) -> Color {
    Color::from_rgb8(r, g, b)
}

/// Two thirds of the colour's brightness.
fn dim(c: Color) -> Color {
    Color {
        r: c.r * 2.0 / 3.0,
        g: c.g * 2.0 / 3.0,
        b: c.b * 2.0 / 3.0,
        a: c.a,
    }
}

/// Alacritty's `Colors` holds only the OSC 4/10/11/12 overrides; the rest
/// comes from the host's palette and the xterm 256-colour layout.
fn color(c: TermColor, colors: &Colors, info: &TerminalInfo) -> Color {
    match c {
        TermColor::Spec(rgb) => Color::from_rgb8(rgb.r, rgb.g, rgb.b),
        TermColor::Indexed(i) => match colors[i as usize] {
            Some(rgb) => Color::from_rgb8(rgb.r, rgb.g, rgb.b),
            None => indexed(i, info),
        },
        TermColor::Named(n) => match colors[n] {
            Some(rgb) => Color::from_rgb8(rgb.r, rgb.g, rgb.b),
            None => named(n, info),
        },
    }
}

fn indexed(i: u8, info: &TerminalInfo) -> Color {
    match i {
        0..=15 => rgb(info.palette[usize::from(i)]),
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let i = usize::from(i - 16);
            Color::from_rgb8(LEVELS[i / 36], LEVELS[(i / 6) % 6], LEVELS[i % 6])
        }
        232..=255 => {
            let grey = 8 + 10 * (i - 232);
            Color::from_rgb8(grey, grey, grey)
        }
    }
}

fn named(n: NamedColor, info: &TerminalInfo) -> Color {
    match n {
        NamedColor::Foreground | NamedColor::BrightForeground => rgb(info.foreground),
        NamedColor::DimForeground => dim(rgb(info.foreground)),
        NamedColor::Background => rgb(info.background),
        NamedColor::Cursor => rgb(info.cursor),
        _ => match n as usize {
            i @ 0..=15 => rgb(info.palette[i]),
            i @ 259..=266 => dim(rgb(info.palette[i - 259])),
            _ => rgb(info.foreground),
        },
    }
}
