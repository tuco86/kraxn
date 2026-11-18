//! Synthesized VT bytes: rows for a viewer and a full restore for a new terminal.

use std::io::Write;
use std::sync::Arc;

use unicode_width::UnicodeWidthChar;

use crate::cell::{Attrs, Color, Hyperlink, LineKind, Row, Underline};
use crate::grid::Grid;
use crate::term::{Charset, Saved, State, default_tabs};

/// What the receiving terminal understands; features it lacks are left out
/// or downgraded.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// Images and OSC 133 marks.
    pub annotations: bool,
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
    };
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

/// One row: its runs, default spaces up to `pad_to` columns, the line kind,
/// then its annotations, each at its column with the cursor put back after it.
///
/// A `continuation` row follows a wrapped one whose pending wrap is still set:
/// nothing may move the cursor before its first character, and an empty one
/// prints a space so the wrap happens.
pub(crate) fn row_bytes(
    row: &Row,
    target: &Target,
    pad_to: Option<u16>,
    continuation: bool,
    out: &mut Vec<u8>,
) {
    let mut link: Option<&Arc<Hyperlink>> = None;
    let mut width = 0;
    for run in &row.runs {
        let run_link = run.attrs.hyperlink.as_ref();
        if target.hyperlinks && run_link != link {
            osc8(run_link, out);
            link = run_link;
        }
        sgr(&run.attrs, target, out);
        out.extend_from_slice(run.text.as_bytes());
        width += text_width(&run.text);
    }
    if link.is_some() {
        osc8(None, out);
    }
    out.extend_from_slice(b"\x1b[0m");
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
    if target.annotations && !row.annotations.is_empty() {
        out.extend_from_slice(b"\x1b7");
        for a in &row.annotations {
            let _ = write!(out, "\x1b[{}G", a.col as u32 + 1);
            out.extend_from_slice(&a.bytes);
            out.extend_from_slice(b"\x1b8");
        }
    }
}

/// Rows for a viewer: `\r\n` after every row that is not wrapped.
pub(crate) fn rows_bytes(rows: &[Row], target: &Target, out: &mut Vec<u8>) {
    let mut continuation = false;
    for row in rows {
        row_bytes(row, target, None, continuation, out);
        if !row.wrapped {
            out.extend_from_slice(b"\r\n");
        }
        continuation = row.wrapped;
    }
}

fn cup(row: u32, col: u32, out: &mut Vec<u8>) {
    let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
}

/// Pushes `history` into the terminal's scrollback and leaves the screen blank.
fn history_bytes(history: &[Row], cols: u16, rows: u16, target: &Target, out: &mut Vec<u8>) {
    let Some(last) = history.last() else { return };
    out.extend_from_slice(b"\x1b[1;1H");
    for (k, row) in history.iter().enumerate() {
        let continuation = k > 0 && history[k - 1].wrapped;
        row_bytes(row, target, row.wrapped.then_some(cols), continuation, out);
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
fn draw(grid: &Grid, cols: u16, target: &Target, out: &mut Vec<u8>) {
    let rows = grid.lines.len();
    let mut continuation = false;
    for (i, line) in grid.lines.iter().enumerate() {
        let row = line.to_row();
        // The last row cannot wrap without scrolling.
        let wraps = line.wrapped && i + 1 < rows;
        if !continuation {
            let blank = row.runs.is_empty() && row.annotations.is_empty();
            if blank && row.kind == LineKind::Single && !wraps {
                continue;
            }
            cup(i as u32, 0, out);
        }
        row_bytes(&row, target, wraps.then_some(cols), continuation, out);
        continuation = wraps;
    }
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
    let cell = &line.cells[(x - back) as usize];
    cup(at.0 as u32, (at.1 - back) as u32, out);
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

/// Sets up the terminal so that DECSC saves `sv` on the active screen, then
/// puts back what the drawing relies on: default pen and charsets, no origin
/// mode, full margins.
fn save(sv: &Saved, state: &State, grid: &Grid, target: &Target, out: &mut Vec<u8>) {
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
    out.extend_from_slice(b"\x1b7");
    if link.is_some() {
        osc8(None, out);
    }
    out.extend_from_slice(b"\x1b[0m\x1b(B\x1b)B\x0f");
    if margin {
        out.extend_from_slice(b"\x1b[?69l");
    }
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
pub(crate) fn restore(state: &State, target: &Target, history: &[Row]) -> Vec<u8> {
    let s = state;
    let mut out = b"\x1bc".to_vec();
    let out = &mut out;
    history_bytes(history, s.cols, s.rows, target, out);

    draw(&s.primary, s.cols, target, out);
    save(&s.saved[0], s, &s.primary, target, out);
    kitty(&s.kitty[0], target, out);

    let alternate_used = s.alt_active
        || !s.alternate.is_blank()
        || s.saved[1] != Saved::default()
        || !s.kitty[1].is_empty();
    if alternate_used {
        out.extend_from_slice(b"\x1b[?47h\x1b[H\x1b[2J");
        draw(&s.alternate, s.cols, target, out);
        save(&s.saved[1], s, &s.alternate, target, out);
        kitty(&s.kitty[1], target, out);
        if !s.alt_active {
            out.extend_from_slice(b"\x1b[?47l");
        }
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
    use crate::term::tests::{dims, run};
    use crate::term::{Effect, Output, Term};
    use crate::testgen::{Rng, stream};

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
    /// a last line is ignored: it cannot be produced without scrolling.
    pub fn difference(a: &State, b: &State) -> Option<String> {
        for (name, ga, gb) in [
            ("primary", &a.primary, &b.primary),
            ("alternate", &a.alternate, &b.alternate),
        ] {
            let last = ga.lines.len().saturating_sub(1);
            let differs = |(i, (x, y)): &(usize, (&Line, &Line))| {
                if *i == last {
                    x.cells != y.cells || x.kind != y.kind || x.annotations != y.annotations
                } else {
                    x != y
                }
            };
            let lines = ga.lines.iter().zip(&gb.lines).enumerate();
            if let Some((i, (x, y))) = lines.clone().find(|e| differs(e)) {
                return Some(line_difference(&format!("{name} line {i}"), x, y));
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
        term.feed(bytes, &mut Output::default(), &mut |_| {});
    }

    #[test]
    fn round_trip_from_any_cut() {
        for seed in 0..80 {
            let mut rng = Rng::new(seed);
            let d = dims(rng.range(20, 100) as u16, rng.range(5, 30) as u16);
            let input = stream(&mut rng, 2_000, d);
            let mut a = Term::new(d);
            let mut cuts = Vec::new();
            let mut at = 0;
            while at < input.len() {
                let end = (at + 37).min(input.len());
                // Byte by byte up to the first ground, so the cut is exact.
                let mut i = at;
                while i < end {
                    let mut ground = false;
                    a.feed(&input[i..i + 1], &mut Output::default(), &mut |e| {
                        ground |= matches!(e, Effect::Ground(..))
                    });
                    i += 1;
                    if ground {
                        cuts.push((i, a.state().clone()));
                        break;
                    }
                }
                feed(&mut a, &input[i..end]);
                at = end;
            }
            let last = a.state();
            for (cut, state) in cuts {
                let mut b = Term::new(d);
                feed(&mut b, &restore(&state, &Target::FULL, &[]));
                if let Some(diff) = difference(&state, b.state()) {
                    panic!(
                        "seed {seed} cut {cut}: {diff}\n{}",
                        context(&input[..cut], &state)
                    );
                }
                feed(&mut b, &input[cut..]);
                if let Some(diff) = difference(last, b.state()) {
                    panic!("seed {seed} cut {cut}, then the rest: {diff}");
                }
            }
        }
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
        feed(&mut t, &stream(&mut Rng::new(3), 5_000, d));
        let bytes = postcard::to_allocvec(t.state()).unwrap();
        let back: State = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(&back, t.state());
    }

    #[test]
    fn a_basic_target_downgrades_colours_and_drops_links_and_images() {
        let mut t = Term::new(dims(20, 5));
        feed(
            &mut t,
            b"\x1b[38;2;255;0;0m\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\x1b_Ga=T;AAAA\x1b\\",
        );
        let bytes = String::from_utf8(restore(t.state(), &Target::BASIC, &[])).unwrap();
        assert!(bytes.contains("38;5;196"), "{bytes:?}");
        assert!(!bytes.contains("38;2"), "{bytes:?}");
        assert!(!bytes.contains("\x1b]8"), "{bytes:?}");
        assert!(!bytes.contains("\x1b_G"), "{bytes:?}");
        let full = String::from_utf8(restore(t.state(), &Target::FULL, &[])).unwrap();
        assert!(full.contains("\x1b]8;;http://x\x1b\\") && full.contains("\x1b_Ga=T;AAAA"));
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

    #[test]
    fn history_freezes_again_as_the_same_rows() {
        let d = dims(60, 12);
        let mut a = Term::new(d);
        let (_, rows) = run(&mut a, &stream(&mut Rng::new(11), 30_000, d));
        assert!(rows.len() >= 50 && rows.iter().any(|r| r.wrapped));
        let history = &rows[rows.len() - 50..];
        let mut b = Term::new(d);
        let (_, again) = run(&mut b, &restore(&State::new(d), &Target::FULL, history));
        assert_eq!(again, history);
        assert!(b.state().primary.is_blank());
    }
}
