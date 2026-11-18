//! Draws an alacritty Term's visible grid on an iced canvas.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color as TermColor, CursorShape, NamedColor};
use gmerkt::TerminalInfo;
use iced::widget::canvas::{self, Geometry};
use iced::widget::text::{LineHeight, Shaping};
use iced::{Color, Font, Pixels, Point, Rectangle, Renderer, Size, Theme, font, mouse};

use crate::{CELL_HEIGHT, CELL_WIDTH, FONT_SIZE, Message};

pub struct Screen<'a> {
    pub term: &'a Term<VoidListener>,
    pub info: &'a TerminalInfo,
    pub cache: &'a canvas::Cache,
}

impl canvas::Program<Message> for Screen<'_> {
    type State = ();

    fn draw(
        &self,
        _: &(),
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<Geometry> {
        vec![self.cache.draw(renderer, bounds.size(), |frame| {
            let info = self.info;
            let (w, h) = (f32::from(CELL_WIDTH), f32::from(CELL_HEIGHT));
            let background = rgb(info.background);
            let cursor_color = rgb(info.cursor);
            frame.fill_rectangle(Point::ORIGIN, frame.size(), background);

            let content = self.term.renderable_content();
            let offset = content.display_offset as i32;
            let cursor = content.cursor;
            let colors = content.colors;
            for cell in content.display_iter {
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let row = cell.point.line.0 + offset;
                let col = cell.point.column.0;
                let mut fg = color(cell.fg, colors, info);
                let mut bg = color(cell.bg, colors, info);
                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.flags.contains(Flags::DIM) {
                    fg = dim(fg);
                }
                if cell.point == cursor.point
                    && matches!(cursor.shape, CursorShape::Block | CursorShape::HollowBlock)
                {
                    bg = cursor_color;
                    fg = background;
                }
                let cells = if cell.flags.contains(Flags::WIDE_CHAR) {
                    2.0
                } else {
                    1.0
                };
                let (x, y) = (col as f32 * w, row as f32 * h);
                if bg != background {
                    frame.fill_rectangle(Point::new(x, y), Size::new(cells * w, h), bg);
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
                        position: Point::new(x, y),
                        color: fg,
                        size: Pixels(FONT_SIZE),
                        line_height: LineHeight::Absolute(Pixels(h)),
                        font,
                        shaping: Shaping::Advanced,
                        ..canvas::Text::default()
                    });
                }
                if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                    frame.fill_rectangle(Point::new(x, y + h - 3.0), Size::new(cells * w, 1.0), fg);
                }
                if cell.flags.contains(Flags::STRIKEOUT) {
                    frame.fill_rectangle(Point::new(x, y + h / 2.0), Size::new(cells * w, 1.0), fg);
                }
            }

            // The cursor point and the iterator's points are both grid
            // coordinates, so the block cursor above needed no conversion.
            let crow = cursor.point.line.0 + offset;
            if (0..self.term.screen_lines() as i32).contains(&crow) {
                let (x, y) = (cursor.point.column.0 as f32 * w, crow as f32 * h);
                match cursor.shape {
                    CursorShape::Beam => {
                        frame.fill_rectangle(Point::new(x, y), Size::new(2.0, h), cursor_color);
                    }
                    CursorShape::Underline => frame.fill_rectangle(
                        Point::new(x, y + h - 2.0),
                        Size::new(w, 2.0),
                        cursor_color,
                    ),
                    _ => {}
                }
            }
        })]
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
