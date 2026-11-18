//! The VT engine: a screen without scrollback that freezes the rows leaving it.
//!
//! Semantics follow xterm's ctlseqs; wezterm's terminal state decides edge
//! cases. Sequences not handled here pass through as shared bytes and are
//! absent after a restore.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;
use vtparse::{CsiParam, VTActor, VTParser};

use crate::cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, Intensity, LineKind, Row, Underline,
};
use crate::grid::{Cell, Grid, Line, Text};

/// A screen size in cells; both values are at least 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Dimensions {
    pub cols: u16,
    pub rows: u16,
}

/// The kind of a sequence that belongs to one terminal, not to the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExclusiveKind {
    /// OSC 52, set and read alike.
    Clipboard,
    /// A request the terminal answers (DA, DSR, DECRQM, XTGETTCAP, colour queries, ...).
    Query,
    /// OSC 9 and OSC 777.
    Notification,
    Bell,
}

/// Output for terminals: `Shared` goes to every attached terminal, `Exclusive`
/// only to the one the user is at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    Shared(Vec<u8>),
    Exclusive { kind: ExclusiveKind, bytes: Vec<u8> },
}

pub(crate) enum Effect<'a> {
    Piece(Piece),
    /// A row left the primary screen; `at` is the input index after the byte that froze it.
    Frozen {
        row: Row,
        at: usize,
    },
    /// The parser is in its ground state after input index `.0` (exclusive).
    Ground(usize, &'a State),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Charset {
    #[default]
    Ascii,
    Uk,
    DecSpecial,
}

/// What DECSC saves, per screen. The default is what DECRC restores when nothing was saved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    pub x: u16,
    pub y: u16,
    pub pending_wrap: bool,
    pub pen: Attrs,
    pub origin: bool,
    pub g0: Charset,
    pub g1: Charset,
    pub shift_out: bool,
}

/// Everything a keyframe needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub cols: u16,
    pub rows: u16,
    pub primary: Grid,
    pub alternate: Grid,
    pub alt_active: bool,
    pub x: u16,
    pub y: u16,
    pub pending_wrap: bool,
    pub cursor_shape: u8,
    pub pen: Attrs,
    pub g0: Charset,
    pub g1: Charset,
    pub shift_out: bool,
    /// Scroll region rows `[top, bottom)` and columns `[left, right)`.
    pub top: u16,
    pub bottom: u16,
    pub left: u16,
    pub right: u16,
    pub tabs: Vec<bool>,
    /// DECSC per screen: `[primary, alternate]`.
    pub saved: [Saved; 2],
    /// Every DEC private mode ever set or reset, by number. The screen
    /// switches (47, 1047, 1048, 1049) live in `alt_active` and `saved`.
    pub modes: BTreeMap<u16, bool>,
    pub ansi_insert: bool,
    pub ansi_newline: bool,
    pub app_keypad: bool,
    pub saved_modes: BTreeMap<u16, bool>,
    /// Kitty keyboard flag stack per screen.
    pub kitty: [Vec<u16>; 2],
    pub modify_other_keys: Option<u8>,
    pub window_title: String,
    pub icon_title: String,
    pub cwd: Option<String>,
    /// Name to base64 value, as received.
    pub user_vars: BTreeMap<String, String>,
    /// OSC 4 index to colour spec, as received.
    pub palette: BTreeMap<u8, String>,
    /// OSC 10..=19 to colour spec, as received.
    pub dynamic: BTreeMap<u8, String>,
}

/// Modes whose effect lives outside `modes`; XTSAVE and XTRESTORE skip them.
const SCREEN_MODES: [u16; 6] = [6, 47, 69, 1047, 1048, 1049];

impl State {
    pub fn new(dims: Dimensions) -> State {
        State {
            cols: dims.cols,
            rows: dims.rows,
            primary: Grid::new(dims.cols, dims.rows),
            alternate: Grid::new(dims.cols, dims.rows),
            alt_active: false,
            x: 0,
            y: 0,
            pending_wrap: false,
            cursor_shape: 0,
            pen: Attrs::default(),
            g0: Charset::Ascii,
            g1: Charset::Ascii,
            shift_out: false,
            top: 0,
            bottom: dims.rows,
            left: 0,
            right: dims.cols,
            tabs: default_tabs(dims.cols, 0, Vec::new()),
            saved: Default::default(),
            modes: BTreeMap::new(),
            ansi_insert: false,
            ansi_newline: false,
            app_keypad: false,
            saved_modes: BTreeMap::new(),
            kitty: Default::default(),
            modify_other_keys: None,
            window_title: String::new(),
            icon_title: String::new(),
            cwd: None,
            user_vars: BTreeMap::new(),
            palette: BTreeMap::new(),
            dynamic: BTreeMap::new(),
        }
    }

    pub fn dims(&self) -> Dimensions {
        Dimensions {
            cols: self.cols,
            rows: self.rows,
        }
    }

    /// The stored value of DEC private mode `n`, else its default.
    pub fn mode(&self, n: u16) -> bool {
        self.modes.get(&n).copied().unwrap_or(matches!(n, 7 | 25))
    }

    pub fn lr_mode(&self) -> bool {
        self.mode(69)
    }

    pub fn grid(&self) -> &Grid {
        if self.alt_active {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn grid_mut(&mut self) -> &mut Grid {
        if self.alt_active {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    fn line_mut(&mut self) -> &mut Line {
        let y = self.y as usize;
        &mut self.grid_mut().lines[y]
    }

    fn screen(&self) -> usize {
        self.alt_active as usize
    }
}

/// Stops every 8 columns from `from` on, keeping `old` below it.
pub(crate) fn default_tabs(cols: u16, from: u16, mut old: Vec<bool>) -> Vec<bool> {
    old.truncate(from as usize);
    old.extend((from..cols).map(|c| c != 0 && c % 8 == 0));
    old.truncate(cols as usize);
    old
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Shared,
    Exclusive(ExclusiveKind),
}

/// A CSI sequence split into private marker, intermediates and `;`-groups of `:`-subparameters.
struct Csi {
    private: Option<u8>,
    inter: Vec<u8>,
    groups: Vec<Vec<Option<i64>>>,
}

impl Csi {
    fn parse(params: &[CsiParam]) -> Csi {
        let mut csi = Csi {
            private: None,
            inter: Vec::new(),
            groups: Vec::new(),
        };
        let mut group = vec![None];
        let mut any = false;
        for p in params {
            match *p {
                CsiParam::Integer(n) => {
                    *group.last_mut().expect("group is never empty") = Some(n);
                    any = true;
                }
                CsiParam::P(b';') => {
                    csi.groups.push(std::mem::replace(&mut group, vec![None]));
                    any = true;
                }
                CsiParam::P(b':') => group.push(None),
                CsiParam::P(b @ 0x3c..=0x3f) if !any && csi.private.is_none() => {
                    csi.private = Some(b)
                }
                CsiParam::P(b @ 0x20..=0x2f) => csi.inter.push(b),
                CsiParam::P(_) => {}
            }
        }
        if any {
            csi.groups.push(group);
        }
        csi
    }

    /// Parameter `i` as given, 0 when omitted.
    fn num(&self, i: usize) -> i64 {
        self.groups.get(i).and_then(|g| g[0]).unwrap_or(0)
    }

    /// A count: omitted and 0 both mean 1; capped at `u16::MAX`.
    fn count(&self, i: usize) -> usize {
        self.num(i).clamp(1, u16::MAX as i64) as usize
    }
}

struct Engine {
    state: State,
    class: Class,
    /// Row and column the current sequence is anchored at, when it is an annotation.
    annotate: Option<(u16, u16)>,
    last_char: Option<char>,
    frozen: Vec<Row>,
}

pub(crate) struct Term {
    parser: VTParser,
    engine: Engine,
    /// Bytes of a sequence the previous call left unfinished.
    carry: Vec<u8>,
}

impl Term {
    pub fn new(dims: Dimensions) -> Term {
        Term::from_state(State::new(dims))
    }

    pub fn from_state(state: State) -> Term {
        Term {
            parser: VTParser::new(),
            engine: Engine {
                state,
                class: Class::Shared,
                annotate: None,
                last_char: None,
                frozen: Vec::new(),
            },
            carry: Vec::new(),
        }
    }

    pub fn state(&self) -> &State {
        &self.engine.state
    }

    /// Bytes of an unfinished sequence held for the next call.
    pub fn carry_len(&self) -> usize {
        self.carry.len()
    }

    pub fn feed(&mut self, bytes: &[u8], sink: &mut dyn FnMut(Effect<'_>)) {
        let prefix = std::mem::take(&mut self.carry);
        // The first sequence of this call began in an earlier one and owns `prefix`.
        let mut prefix_live = !prefix.is_empty();
        // Pending shared bytes: `prefix` when `run_has_prefix`, then `bytes[run_start..seq_start]`.
        let mut run_start = 0;
        let mut run_has_prefix = false;
        let mut seq_start = 0;
        let flush = |sink: &mut dyn FnMut(Effect<'_>), with_prefix: bool, tail: &[u8]| {
            if with_prefix || !tail.is_empty() {
                let mut shared = Vec::with_capacity(prefix.len() + tail.len());
                if with_prefix {
                    shared.extend_from_slice(&prefix);
                }
                shared.extend_from_slice(tail);
                sink(Effect::Piece(Piece::Shared(shared)));
            }
        };
        for (i, &b) in bytes.iter().enumerate() {
            self.parser.parse_byte(b, &mut self.engine);
            for row in self.engine.frozen.drain(..) {
                sink(Effect::Frozen { row, at: i + 1 });
            }
            if !self.parser.is_ground() {
                continue;
            }
            let sequence = || {
                let mut seq = Vec::new();
                if prefix_live {
                    seq.extend_from_slice(&prefix);
                }
                seq.extend_from_slice(&bytes[seq_start..=i]);
                seq
            };
            if let Some((y, col)) = self.engine.annotate.take() {
                let bytes = sequence();
                let grid = self.engine.state.grid_mut();
                if let Some(line) = grid.lines.get_mut(y as usize) {
                    line.annotations.push(Annotation { col, bytes });
                }
            }
            match std::mem::replace(&mut self.engine.class, Class::Shared) {
                Class::Shared => run_has_prefix |= prefix_live,
                Class::Exclusive(kind) => {
                    flush(sink, run_has_prefix, &bytes[run_start..seq_start]);
                    sink(Effect::Piece(Piece::Exclusive {
                        kind,
                        bytes: sequence(),
                    }));
                    run_start = i + 1;
                    run_has_prefix = false;
                }
            }
            prefix_live = false;
            seq_start = i + 1;
            sink(Effect::Ground(i + 1, &self.engine.state));
        }
        flush(sink, run_has_prefix, &bytes[run_start..seq_start]);
        if prefix_live {
            self.carry = prefix;
        }
        self.carry.extend_from_slice(&bytes[seq_start..]);
    }

    /// Applies a new window size without reflow; lines pushed off the top of
    /// the primary screen are frozen.
    pub fn resize(&mut self, dims: Dimensions, sink: &mut dyn FnMut(Effect<'_>)) {
        let s = &mut self.engine.state;
        if dims.cols != s.cols {
            for line in s.primary.lines.iter_mut().chain(&mut s.alternate.lines) {
                line.set_cols(dims.cols);
            }
            s.tabs = default_tabs(dims.cols, s.cols, std::mem::take(&mut s.tabs));
            s.cols = dims.cols;
        }
        if dims.rows < s.rows {
            let k = (s.y as usize + 1).saturating_sub(dims.rows as usize);
            for line in s.primary.lines.drain(..k) {
                sink(Effect::Frozen {
                    row: line.to_row(),
                    at: 0,
                });
            }
            s.alternate.lines.drain(..k);
            s.primary.lines.truncate(dims.rows as usize);
            s.alternate.lines.truncate(dims.rows as usize);
            s.y -= k as u16;
            for sv in &mut s.saved {
                sv.y = sv.y.saturating_sub(k as u16);
            }
        } else {
            for grid in [&mut s.primary, &mut s.alternate] {
                grid.lines
                    .resize(dims.rows as usize, Line::new(dims.cols, Color::Default));
            }
        }
        s.rows = dims.rows;
        s.top = 0;
        s.bottom = dims.rows;
        s.left = 0;
        s.right = dims.cols;
        s.x = s.x.min(dims.cols - 1);
        s.y = s.y.min(dims.rows - 1);
        s.pending_wrap = false;
        for sv in &mut s.saved {
            sv.x = sv.x.min(dims.cols - 1);
            sv.pending_wrap = false;
            sv.y = sv.y.min(dims.rows - 1);
        }
    }
}

const DEC_SPECIAL: [char; 32] = [
    '\u{a0}', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻',
    '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
];

fn charset_of(byte: u8) -> Option<Charset> {
    match byte {
        b'0' => Some(Charset::DecSpecial),
        b'A' => Some(Charset::Uk),
        b'B' => Some(Charset::Ascii),
        _ => None,
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// OSC parameters from `from` on, joined again with the `;` the parser split at.
fn joined(params: &[&[u8]], from: usize) -> String {
    params
        .get(from..)
        .unwrap_or_default()
        .iter()
        .map(|p| lossy(p))
        .collect::<Vec<_>>()
        .join(";")
}

impl Engine {
    fn exclusive(&mut self, kind: ExclusiveKind) {
        if self.class == Class::Shared {
            self.class = Class::Exclusive(kind);
        }
    }

    fn anchor(&mut self) {
        self.annotate = Some((self.state.y, self.state.x));
    }

    // Cursor bounds: the margins when the cursor is inside them, else the screen.

    fn right_bound(&self) -> u16 {
        let s = &self.state;
        if s.x < s.right { s.right } else { s.cols }
    }

    fn left_bound(&self) -> u16 {
        let s = &self.state;
        if s.x >= s.left { s.left } else { 0 }
    }

    fn put_char(&mut self, c: char) {
        let s = &self.state;
        let charset = if s.shift_out { s.g1 } else { s.g0 };
        let c = match (charset, c) {
            (Charset::DecSpecial, '\x5f'..='\x7e') => DEC_SPECIAL[c as usize - 0x5f],
            (Charset::Uk, '#') => '£',
            _ => c,
        };
        let Some(width) = c.width() else { return };
        self.last_char = Some(c);
        if width == 0 {
            let s = &mut self.state;
            let mut x = if s.pending_wrap {
                s.x as usize
            } else if s.x > 0 {
                s.x as usize - 1
            } else {
                return;
            };
            let line = s.line_mut();
            if line.cells[x].width == 0 && x > 0 {
                x -= 1;
            }
            line.cells[x].text.push(c);
            return;
        }
        let width = width.min(2) as u16;
        let autowrap = self.state.mode(7);
        if self.state.pending_wrap && autowrap {
            self.wrap();
        }
        let mut right = self.right_bound();
        if width == 2 && self.state.x + 1 >= right {
            if !autowrap || right - self.left_bound() < 2 {
                return;
            }
            self.wrap();
            right = self.right_bound();
        }
        let s = &mut self.state;
        let x = s.x as usize;
        if s.ansi_insert {
            let bg = s.pen.bg;
            s.line_mut()
                .insert_blanks(x, width as usize, right as usize, bg);
        }
        let cell = Cell {
            text: Text::One(c),
            width: width as u8,
            attrs: s.pen.clone(),
        };
        s.line_mut().put(x, cell);
        if s.x + width >= right {
            s.x = right - 1;
            s.pending_wrap = true;
        } else {
            s.x += width;
            s.pending_wrap = false;
        }
    }

    /// Soft wrap: marks the line and continues at the left margin of the next one.
    fn wrap(&mut self) {
        let left = self.left_bound();
        self.state.line_mut().wrapped = true;
        self.state.x = left;
        self.linefeed();
    }

    fn linefeed(&mut self) {
        let s = &mut self.state;
        s.pending_wrap = false;
        if s.y + 1 == s.bottom {
            self.scroll_up(1);
        } else if s.y + 1 < s.rows {
            s.y += 1;
        }
    }

    fn carriage_return(&mut self) {
        self.state.x = self.left_bound();
        self.state.pending_wrap = false;
    }

    fn reverse_index(&mut self) {
        let s = &mut self.state;
        s.pending_wrap = false;
        if s.y == s.top {
            self.scroll_down(1);
        } else if s.y > 0 {
            s.y -= 1;
        }
    }

    /// Scrolls the scroll region up, freezing what leaves the primary screen at the top.
    fn scroll_up(&mut self, n: usize) {
        let s = &mut self.state;
        let freeze = !s.alt_active && s.top == 0 && s.left == 0 && s.right == s.cols;
        let (top, bottom, left, right, bg) = (s.top, s.bottom, s.left, s.right, s.pen.bg);
        let gone = s.grid_mut().scroll_up(
            top as usize,
            bottom as usize,
            left as usize,
            right as usize,
            n,
            bg,
        );
        if freeze {
            self.frozen.extend(gone.iter().map(Line::to_row));
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let s = &mut self.state;
        let (top, bottom, left, right, bg) = (s.top, s.bottom, s.left, s.right, s.pen.bg);
        s.grid_mut().scroll_down(
            top as usize,
            bottom as usize,
            left as usize,
            right as usize,
            n,
            bg,
        );
    }

    /// Freezes rows `0..=last non-blank` of the primary screen.
    fn freeze_screen(&mut self) {
        let s = &self.state;
        if s.alt_active {
            return;
        }
        if let Some(last) = s.primary.lines.iter().rposition(|l| !l.is_blank()) {
            self.frozen
                .extend(s.primary.lines[..=last].iter().map(Line::to_row));
        }
    }

    fn tab_forward(&mut self, n: usize) {
        let end = self.right_bound() - 1;
        let s = &mut self.state;
        s.pending_wrap = false;
        for _ in 0..n.min(s.cols as usize) {
            s.x = (s.x + 1..end)
                .find(|&c| s.tabs[c as usize])
                .unwrap_or(end)
                .max(s.x);
        }
    }

    fn tab_backward(&mut self, n: usize) {
        let start = self.left_bound();
        let s = &mut self.state;
        s.pending_wrap = false;
        for _ in 0..n.min(s.cols as usize) {
            s.x = (start..s.x)
                .rev()
                .find(|&c| s.tabs[c as usize])
                .unwrap_or(start)
                .min(s.x);
        }
    }

    /// Moves to a row given relative to the origin (0-based).
    fn set_row(&mut self, row: i64) {
        let s = &mut self.state;
        let (lo, hi) = if s.mode(6) {
            (s.top as i64, s.bottom as i64 - 1)
        } else {
            (0, s.rows as i64 - 1)
        };
        s.y = (lo + row).clamp(lo, hi) as u16;
        s.pending_wrap = false;
    }

    /// Moves to a column given relative to the origin (0-based).
    fn set_col(&mut self, col: i64) {
        let s = &mut self.state;
        let (lo, hi) = if s.mode(6) {
            (s.left as i64, s.right as i64 - 1)
        } else {
            (0, s.cols as i64 - 1)
        };
        s.x = (lo + col).clamp(lo, hi) as u16;
        s.pending_wrap = false;
    }

    fn home(&mut self) {
        self.set_row(0);
        self.set_col(0);
    }

    fn save_cursor(&mut self) {
        let s = &mut self.state;
        let i = s.screen();
        s.saved[i] = Saved {
            x: s.x,
            y: s.y,
            pending_wrap: s.pending_wrap,
            pen: s.pen.clone(),
            origin: s.mode(6),
            g0: s.g0,
            g1: s.g1,
            shift_out: s.shift_out,
        };
    }

    fn restore_cursor(&mut self) {
        let s = &mut self.state;
        let sv = s.saved[s.screen()].clone();
        if s.mode(6) != sv.origin {
            s.modes.insert(6, sv.origin);
        }
        s.x = sv.x.min(s.cols - 1);
        s.y = sv.y.min(s.rows - 1);
        s.pending_wrap = sv.pending_wrap;
        // Like xterm's CursorRestore: under origin mode the position is
        // clamped into the scroll region.
        if sv.origin {
            let (x, y) = (
                s.x.clamp(s.left, s.right - 1),
                s.y.clamp(s.top, s.bottom - 1),
            );
            if (x, y) != (s.x, s.y) {
                (s.x, s.y, s.pending_wrap) = (x, y, false);
            }
        }
        s.pen = sv.pen;
        s.g0 = sv.g0;
        s.g1 = sv.g1;
        s.shift_out = sv.shift_out;
    }

    fn clear_grid(&mut self) {
        let s = &mut self.state;
        let (cols, bg) = (s.cols, s.pen.bg);
        for line in &mut s.grid_mut().lines {
            *line = Line::new(cols, bg);
        }
    }

    fn set_dec_mode(&mut self, n: u16, on: bool) {
        match n {
            47 => self.state.alt_active = on,
            1047 => {
                if !on && self.state.alt_active {
                    self.clear_grid();
                }
                self.state.alt_active = on;
            }
            1048 => {
                if on {
                    self.save_cursor()
                } else {
                    self.restore_cursor()
                }
            }
            1049 => {
                if on && !self.state.alt_active {
                    self.save_cursor();
                    self.state.alt_active = true;
                    self.clear_grid();
                } else if !on && self.state.alt_active {
                    self.state.alt_active = false;
                    self.restore_cursor();
                }
            }
            _ => {
                self.state.modes.insert(n, on);
                match n {
                    6 => self.home(),
                    69 if !on => {
                        self.state.left = 0;
                        self.state.right = self.state.cols;
                    }
                    _ => {}
                }
            }
        }
    }

    fn erase_display(&mut self, mode: i64) {
        let s = &mut self.state;
        let (x, y, cols, bg) = (s.x as usize, s.y as usize, s.cols, s.pen.bg);
        match mode {
            0 => {
                let lines = &mut s.grid_mut().lines;
                lines[y].erase(x, cols as usize, bg);
                lines[y].wrapped = false;
                for line in &mut lines[y + 1..] {
                    *line = Line::new(cols, bg);
                }
            }
            1 => {
                let lines = &mut s.grid_mut().lines;
                for line in &mut lines[..y] {
                    *line = Line::new(cols, bg);
                }
                lines[y].erase(0, x + 1, bg);
            }
            2 => {
                self.freeze_screen();
                self.clear_grid();
            }
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: i64) {
        let s = &mut self.state;
        let (x, cols, bg) = (s.x as usize, s.cols as usize, s.pen.bg);
        let line = s.line_mut();
        match mode {
            0 => {
                line.erase(x, cols, bg);
                line.wrapped = false;
            }
            1 => line.erase(0, x + 1, bg),
            2 => {
                line.erase(0, cols, bg);
                line.wrapped = false;
            }
            _ => {}
        }
    }

    fn insert_lines(&mut self, n: usize, delete: bool) {
        let s = &mut self.state;
        if s.y < s.top || s.y >= s.bottom || s.x < s.left || s.x >= s.right {
            return;
        }
        let (y, bottom, left, right, bg) = (s.y, s.bottom, s.left, s.right, s.pen.bg);
        let grid = s.grid_mut();
        let (y, bottom, left, right) = (y as usize, bottom as usize, left as usize, right as usize);
        if delete {
            grid.scroll_up(y, bottom, left, right, n, bg);
        } else {
            grid.scroll_down(y, bottom, left, right, n, bg);
        }
        s.x = s.left;
        s.pending_wrap = false;
    }

    fn sgr(&mut self, groups: &[Vec<Option<i64>>]) {
        let pen = &mut self.state.pen;
        if groups.is_empty() {
            reset_pen(pen);
            return;
        }
        let mut i = 0;
        while i < groups.len() {
            let g = &groups[i];
            match g[0].unwrap_or(0) {
                0 => reset_pen(pen),
                1 => pen.intensity = Intensity::Bold,
                2 => pen.intensity = Intensity::Half,
                3 => pen.italic = true,
                4 => {
                    pen.underline = match g.get(1).copied().flatten() {
                        None | Some(1) => Underline::Single,
                        Some(0) => Underline::None,
                        Some(2) => Underline::Double,
                        Some(3) => Underline::Curly,
                        Some(4) => Underline::Dotted,
                        Some(5) => Underline::Dashed,
                        Some(_) => pen.underline,
                    }
                }
                5 => pen.blink = Blink::Slow,
                6 => pen.blink = Blink::Rapid,
                7 => pen.reverse = true,
                8 => pen.invisible = true,
                9 => pen.strikethrough = true,
                21 => pen.underline = Underline::Double,
                22 => pen.intensity = Intensity::Normal,
                23 => pen.italic = false,
                24 => pen.underline = Underline::None,
                25 => pen.blink = Blink::None,
                27 => pen.reverse = false,
                28 => pen.invisible = false,
                29 => pen.strikethrough = false,
                n @ 30..=37 => pen.fg = Color::Indexed(n as u8 - 30),
                39 => pen.fg = Color::Default,
                n @ 40..=47 => pen.bg = Color::Indexed(n as u8 - 40),
                49 => pen.bg = Color::Default,
                53 => pen.overline = true,
                55 => pen.overline = false,
                59 => pen.underline_color = Color::Default,
                n @ 90..=97 => pen.fg = Color::Indexed(n as u8 - 90 + 8),
                n @ 100..=107 => pen.bg = Color::Indexed(n as u8 - 100 + 8),
                n @ (38 | 48 | 58) => {
                    let (color, used) = extended_color(groups, i);
                    i += used;
                    if let Some(color) = color {
                        match n {
                            38 => pen.fg = color,
                            48 => pen.bg = color,
                            _ => pen.underline_color = color,
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn osc(&mut self, params: &[&[u8]]) {
        let Some(cmd) = params
            .first()
            .and_then(|p| std::str::from_utf8(p).ok())
            .and_then(|p| p.parse::<u16>().ok())
        else {
            return;
        };
        let s = &mut self.state;
        match cmd {
            0 => {
                s.window_title = joined(params, 1);
                s.icon_title = s.window_title.clone();
            }
            1 => s.icon_title = joined(params, 1),
            2 => s.window_title = joined(params, 1),
            4 => {
                let pairs: Vec<(Option<u8>, &[u8])> = params[1..]
                    .chunks(2)
                    .filter(|c| c.len() == 2)
                    .map(|c| (lossy(c[0]).parse::<u8>().ok(), c[1]))
                    .collect();
                if pairs.iter().any(|(_, spec)| *spec == b"?") {
                    self.exclusive(ExclusiveKind::Query);
                    return;
                }
                for (index, spec) in pairs {
                    if let Some(index) = index {
                        s.palette.insert(index, lossy(spec));
                    }
                }
            }
            7 => s.cwd = Some(joined(params, 1)),
            8 => {
                let uri = joined(params, 2);
                s.pen.hyperlink = (!uri.is_empty()).then(|| {
                    Arc::new(Hyperlink {
                        params: params.get(1).map(|p| lossy(p)).unwrap_or_default(),
                        uri,
                    })
                });
            }
            9 => {
                if params.get(1).copied() != Some(b"4") {
                    self.exclusive(ExclusiveKind::Notification);
                }
            }
            10..=19 => {
                let specs = &params[1..];
                if specs.iter().any(|spec| *spec == b"?") {
                    self.exclusive(ExclusiveKind::Query);
                    return;
                }
                for (k, spec) in specs.iter().enumerate() {
                    if cmd as usize + k <= 19 {
                        s.dynamic.insert(cmd as u8 + k as u8, lossy(spec));
                    }
                }
            }
            52 => self.exclusive(ExclusiveKind::Clipboard),
            104 => {
                let indices: Vec<&[u8]> = params[1..]
                    .iter()
                    .copied()
                    .filter(|p| !p.is_empty())
                    .collect();
                if indices.is_empty() {
                    s.palette.clear();
                }
                for index in indices {
                    if let Ok(index) = lossy(index).parse::<u8>() {
                        s.palette.remove(&index);
                    }
                }
            }
            110..=119 => {
                s.dynamic.remove(&(cmd as u8 - 100));
            }
            133 => self.anchor(),
            777 => self.exclusive(ExclusiveKind::Notification),
            1337 => {
                let rest = joined(params, 1);
                if let Some(var) = rest.strip_prefix("SetUserVar=") {
                    if let Some((name, value)) = var.split_once('=') {
                        s.user_vars.insert(name.to_owned(), value.to_owned());
                    }
                } else if rest.starts_with("File=") {
                    self.anchor();
                }
            }
            _ => {}
        }
    }

    fn csi(&mut self, csi: &Csi, fin: u8) {
        use ExclusiveKind::Query;
        match (csi.private, csi.inter.as_slice(), fin) {
            (_, _, b't')
            | (None | Some(b'>' | b'='), [], b'c')
            | (None | Some(b'?'), [], b'n')
            | (None | Some(b'?'), [b'$'], b'p')
            | (Some(b'>'), [], b'q')
            | (Some(b'?'), [], b'u') => self.exclusive(Query),
            (None, [], b'@') => {
                let right = self.right_bound() as usize;
                let s = &mut self.state;
                let (x, bg) = (s.x as usize, s.pen.bg);
                s.line_mut().insert_blanks(x, csi.count(0), right, bg);
                s.pending_wrap = false;
            }
            (None, [], b'A') => self.cursor_up(csi.count(0)),
            (None, [], b'B' | b'e') => self.cursor_down(csi.count(0)),
            // xterm's HPR and VPR are CUF and CUD.
            (None, [], b'C' | b'a') => {
                let max = self.right_bound() - 1;
                let s = &mut self.state;
                s.x = s.x.saturating_add(csi.count(0) as u16).min(max);
                s.pending_wrap = false;
            }
            (None, [], b'D') => {
                let min = self.left_bound();
                let s = &mut self.state;
                s.x = s.x.saturating_sub(csi.count(0) as u16).max(min);
                s.pending_wrap = false;
            }
            (None, [], b'E') => {
                self.cursor_down(csi.count(0));
                self.state.x = self.left_bound();
            }
            (None, [], b'F') => {
                self.cursor_up(csi.count(0));
                self.state.x = self.left_bound();
            }
            (None, [], b'G' | b'`') => self.set_col(csi.count(0) as i64 - 1),
            (None, [], b'H' | b'f') => {
                self.set_row(csi.count(0) as i64 - 1);
                self.set_col(csi.count(1) as i64 - 1);
            }
            (None, [], b'I') => self.tab_forward(csi.count(0)),
            (None, [], b'Z') => self.tab_backward(csi.count(0)),
            (None | Some(b'?'), [], b'J') => self.erase_display(csi.num(0)),
            (None | Some(b'?'), [], b'K') => self.erase_line(csi.num(0)),
            (None, [], b'L') => self.insert_lines(csi.count(0), false),
            (None, [], b'M') => self.insert_lines(csi.count(0), true),
            (None, [], b'P') => {
                let right = self.right_bound() as usize;
                let s = &mut self.state;
                let (x, bg) = (s.x as usize, s.pen.bg);
                s.line_mut().delete_cells(x, csi.count(0), right, bg);
                s.pending_wrap = false;
            }
            (None, [], b'S') => self.scroll_up(csi.count(0)),
            (None, [], b'T') if csi.groups.len() <= 1 => self.scroll_down(csi.count(0)),
            (None, [], b'X') => {
                let s = &mut self.state;
                let (x, bg) = (s.x as usize, s.pen.bg);
                s.line_mut().erase(x, x + csi.count(0), bg);
            }
            (None, [], b'b') => {
                if let Some(c) = self.last_char {
                    for _ in 0..csi.count(0) {
                        self.put_char(c);
                    }
                }
            }
            (None, [], b'd') => self.set_row(csi.count(0) as i64 - 1),
            (None, [], b'g') => {
                let s = &mut self.state;
                match csi.num(0) {
                    0 => s.tabs[s.x as usize] = false,
                    3 => s.tabs.fill(false),
                    _ => {}
                }
            }
            (None, [], b'h' | b'l') => {
                let on = fin == b'h';
                for g in &csi.groups {
                    match g[0] {
                        Some(4) => self.state.ansi_insert = on,
                        Some(20) => self.state.ansi_newline = on,
                        _ => {}
                    }
                }
            }
            (Some(b'?'), [], b'h' | b'l') => {
                for n in mode_numbers(csi) {
                    self.set_dec_mode(n, fin == b'h');
                }
            }
            (None, [], b'm') => self.sgr(&csi.groups),
            (Some(b'>'), [], b'm') => {
                if csi.groups.is_empty() || csi.num(0) == 4 {
                    self.state.modify_other_keys = csi
                        .groups
                        .get(1)
                        .and_then(|g| g[0])
                        .map(|v| v.clamp(0, 255) as u8);
                }
            }
            (None, [], b'r') => {
                let rows = self.state.rows;
                if let Some((top, bottom)) = margins(csi, rows) {
                    self.state.top = top;
                    self.state.bottom = bottom;
                    self.home();
                }
            }
            (None, [], b's') if self.state.lr_mode() => {
                let cols = self.state.cols;
                if let Some((left, right)) = margins(csi, cols) {
                    self.state.left = left;
                    self.state.right = right;
                    self.home();
                }
            }
            (None, [], b's') => self.save_cursor(),
            (None, [], b'u') => self.restore_cursor(),
            (Some(b'>'), [], b'u') => {
                let s = &mut self.state;
                let i = s.screen();
                s.kitty[i].push(csi.num(0).clamp(0, u16::MAX as i64) as u16);
            }
            (Some(b'<'), [], b'u') => {
                let s = &mut self.state;
                let stack = &mut s.kitty[s.alt_active as usize];
                let keep = stack.len().saturating_sub(csi.count(0));
                stack.truncate(keep);
            }
            (Some(b'='), [], b'u') => {
                let s = &mut self.state;
                let stack = &mut s.kitty[s.alt_active as usize];
                let flags = csi.num(0).clamp(0, u16::MAX as i64) as u16;
                if stack.is_empty() {
                    stack.push(0);
                }
                let top = stack.last_mut().expect("pushed above");
                match csi.groups.get(1).and_then(|g| g[0]).unwrap_or(1) {
                    1 => *top = flags,
                    2 => *top |= flags,
                    3 => *top &= !flags,
                    _ => {}
                }
            }
            (Some(b'?'), [], b's') => {
                for n in mode_numbers(csi).filter(|n| !SCREEN_MODES.contains(n)) {
                    let s = &mut self.state;
                    let on = s.mode(n);
                    s.saved_modes.insert(n, on);
                    s.modes.insert(n, on);
                }
            }
            (Some(b'?'), [], b'r') => {
                for n in mode_numbers(csi) {
                    if let Some(&on) = self.state.saved_modes.get(&n) {
                        self.set_dec_mode(n, on);
                    }
                }
            }
            (None, [b' '], b'q') => self.state.cursor_shape = csi.num(0).clamp(0, 255) as u8,
            (None, [b'!'], b'p') => {
                let s = &mut self.state;
                s.modes.insert(25, true);
                s.modes.insert(6, false);
                s.modes.insert(7, true);
                s.ansi_insert = false;
                (s.top, s.bottom, s.left, s.right) = (0, s.rows, 0, s.cols);
                s.pen = Attrs::default();
                (s.g0, s.g1, s.shift_out) = (Charset::Ascii, Charset::Ascii, false);
                let i = s.screen();
                s.saved[i] = Saved::default();
            }
            _ => {}
        }
    }

    fn cursor_up(&mut self, n: usize) {
        let s = &mut self.state;
        let min = if s.y >= s.top { s.top } else { 0 };
        s.y = s.y.saturating_sub(n as u16).max(min);
        s.pending_wrap = false;
    }

    fn cursor_down(&mut self, n: usize) {
        let s = &mut self.state;
        let max = if s.y < s.bottom { s.bottom } else { s.rows } - 1;
        s.y = s.y.saturating_add(n as u16).min(max);
        s.pending_wrap = false;
    }

    fn decaln(&mut self) {
        let s = &mut self.state;
        let cols = s.cols;
        for line in &mut s.grid_mut().lines {
            *line = Line::new(cols, Color::Default);
            for cell in &mut line.cells {
                cell.text = Text::One('E');
            }
        }
        (s.top, s.bottom, s.left, s.right) = (0, s.rows, 0, s.cols);
        (s.x, s.y, s.pending_wrap) = (0, 0, false);
    }
}

impl VTActor for Engine {
    fn print(&mut self, c: char) {
        self.put_char(c);
    }

    fn execute_c0_or_c1(&mut self, control: u8) {
        match control {
            0x05 => self.exclusive(ExclusiveKind::Query),
            0x07 => self.exclusive(ExclusiveKind::Bell),
            0x08 => {
                let min = self.left_bound();
                let s = &mut self.state;
                if s.x > min {
                    s.x -= 1;
                }
                s.pending_wrap = false;
            }
            0x09 => self.tab_forward(1),
            0x0a..=0x0c => {
                self.linefeed();
                if self.state.ansi_newline {
                    self.carriage_return();
                }
            }
            0x0d => self.carriage_return(),
            0x0e => self.state.shift_out = true,
            0x0f => self.state.shift_out = false,
            0x84 => self.linefeed(),
            0x85 => {
                self.carriage_return();
                self.linefeed();
            }
            0x88 => {
                let s = &mut self.state;
                s.tabs[s.x as usize] = true;
            }
            0x8d => self.reverse_index(),
            _ => {}
        }
    }

    fn dcs_hook(&mut self, byte: u8, _params: &[i64], intermediates: &[u8], _ignored: bool) {
        match (intermediates, byte) {
            ([], b'q') => self.anchor(),
            ([b'$' | b'+'], b'q') => self.exclusive(ExclusiveKind::Query),
            _ => {}
        }
    }

    fn dcs_put(&mut self, _byte: u8) {}

    fn dcs_unhook(&mut self) {}

    fn esc_dispatch(&mut self, _params: &[i64], intermediates: &[u8], _ignored: bool, byte: u8) {
        match (intermediates, byte) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.carriage_return();
                self.linefeed();
            }
            ([], b'H') => {
                let s = &mut self.state;
                s.tabs[s.x as usize] = true;
            }
            ([], b'M') => self.reverse_index(),
            ([], b'c') => {
                self.freeze_screen();
                self.state = State::new(self.state.dims());
                self.last_char = None;
            }
            ([], b'=') => self.state.app_keypad = true,
            ([], b'>') => self.state.app_keypad = false,
            ([b'('], c) => {
                if let Some(charset) = charset_of(c) {
                    self.state.g0 = charset;
                }
            }
            ([b')'], c) => {
                if let Some(charset) = charset_of(c) {
                    self.state.g1 = charset;
                }
            }
            ([b'#'], b'3' | b'4' | b'5' | b'6') => {
                self.state.line_mut().kind = match byte {
                    b'3' => LineKind::DoubleHeightTop,
                    b'4' => LineKind::DoubleHeightBottom,
                    b'5' => LineKind::Single,
                    _ => LineKind::DoubleWidth,
                };
            }
            ([b'#'], b'8') => self.decaln(),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &[CsiParam], _truncated: bool, byte: u8) {
        self.csi(&Csi::parse(params), byte);
    }

    fn osc_dispatch(&mut self, params: &[&[u8]]) {
        self.osc(params);
    }

    fn apc_dispatch(&mut self, data: Vec<u8>) {
        let Some(rest) = data.strip_prefix(b"G") else {
            return;
        };
        let controls = rest.split(|&b| b == b';').next().unwrap_or_default();
        if controls.split(|&b| b == b',').any(|kv| kv == b"a=q") {
            self.exclusive(ExclusiveKind::Query);
        } else {
            self.anchor();
        }
    }
}

/// The mode numbers of a DECSET/DECRST/XTSAVE/XTRESTORE sequence.
fn mode_numbers(csi: &Csi) -> impl Iterator<Item = u16> + '_ {
    csi.groups
        .iter()
        .filter_map(|g| g[0])
        .filter_map(|n| u16::try_from(n).ok())
}

/// DECSTBM/DECSLRM parameters as `[first, last)`, when they span at least two lines or columns.
fn margins(csi: &Csi, size: u16) -> Option<(u16, u16)> {
    let first = csi.num(0).clamp(1, size as i64) as u16 - 1;
    let last = match csi.num(1) {
        0 => size,
        n => n.clamp(1, size as i64) as u16,
    };
    (first + 1 < last).then_some((first, last))
}

fn reset_pen(pen: &mut Attrs) {
    *pen = Attrs {
        hyperlink: pen.hyperlink.take(),
        ..Attrs::default()
    };
}

/// SGR 38/48/58 in the colon form (one group) or the semicolon form (the
/// following groups). Returns the colour and how many further groups it used.
fn extended_color(groups: &[Vec<Option<i64>>], i: usize) -> (Option<Color>, usize) {
    let byte = |v: Option<i64>| v.unwrap_or(0).clamp(0, 255) as u8;
    let g = &groups[i];
    if g.len() > 1 {
        let color = match g[1] {
            Some(5) => Some(Color::Indexed(byte(g.get(2).copied().flatten()))),
            Some(2) => {
                let rgb = if g.len() >= 6 { &g[3..6] } else { &g[2..] };
                let at = |k: usize| byte(rgb.get(k).copied().flatten());
                Some(Color::Rgb(at(0), at(1), at(2)))
            }
            _ => None,
        };
        return (color, 0);
    }
    let at = |k: usize| byte(groups.get(i + k).and_then(|g| g[0]));
    match groups.get(i + 1).and_then(|g| g[0]) {
        Some(5) => (Some(Color::Indexed(at(2))), 2),
        Some(2) => (Some(Color::Rgb(at(2), at(3), at(4))), 4),
        _ => (None, 0),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testgen::{Rng, stream};

    pub fn dims(cols: u16, rows: u16) -> Dimensions {
        Dimensions { cols, rows }
    }

    /// Feeds `bytes` in one call; returns the pieces and the frozen rows.
    pub fn run(term: &mut Term, bytes: &[u8]) -> (Vec<Piece>, Vec<Row>) {
        let (mut pieces, mut frozen) = (Vec::new(), Vec::new());
        term.feed(bytes, &mut |e| match e {
            Effect::Piece(p) => pieces.push(p),
            Effect::Frozen { row, .. } => frozen.push(row),
            Effect::Ground(..) => {}
        });
        (pieces, frozen)
    }

    fn text(term: &Term, y: usize) -> String {
        term.state().grid().lines[y].to_row().text()
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(Row::text).collect()
    }

    fn cursor(term: &Term) -> (u16, u16) {
        (term.state().y, term.state().x)
    }

    mod screen {
        use super::*;

        #[test]
        fn the_last_column_sets_a_pending_wrap() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"abcdefghij");
            assert_eq!(cursor(&t), (0, 9));
            assert!(t.state().pending_wrap);
            assert!(!t.state().grid().lines[0].wrapped);
            run(&mut t, b"k");
            assert!(t.state().grid().lines[0].wrapped);
            assert_eq!(text(&t, 1), "k");
            assert_eq!(cursor(&t), (1, 1));
        }

        #[test]
        fn a_wide_character_over_the_last_column_wraps_first() {
            let mut t = Term::new(dims(5, 3));
            run(&mut t, "abcd日".as_bytes());
            assert_eq!(text(&t, 0), "abcd");
            assert!(t.state().grid().lines[0].wrapped);
            assert_eq!(text(&t, 1), "日");
            assert_eq!(cursor(&t), (1, 2));
        }

        #[test]
        fn overwriting_half_of_a_wide_character_blanks_the_other_half() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, "日本\x1b[1;2Hx\x1b[1;3Hy".as_bytes());
            assert_eq!(text(&t, 0), " xy");
        }

        #[test]
        fn a_combining_mark_joins_the_previous_cell() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, "e\u{301}x".as_bytes());
            assert_eq!(
                t.state().grid().lines[0].cells[0].text,
                Text::Many("e\u{301}".to_owned())
            );
            assert_eq!(text(&t, 0), "e\u{301}x");
            assert_eq!(cursor(&t), (0, 2));
        }

        #[test]
        fn dec_special_graphics_draws_lines() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"\x1b(0qx\x1b(Bq\x1b)0\x0eq\x0fq");
            assert_eq!(text(&t, 0), "─│q─q");
        }

        #[test]
        fn tabs_stop_every_8_columns_until_cleared() {
            let mut t = Term::new(dims(20, 3));
            run(&mut t, b"\tX");
            assert_eq!(cursor(&t), (0, 9));
            run(&mut t, b"\x1b[1;5H\x1bH\r\tY\x1b[3g\r\tZ");
            assert_eq!(text(&t, 0), format!("    Y   X{}Z", " ".repeat(10)));
        }

        #[test]
        fn characters_insert_and_delete_inside_the_margins() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"abcdefgh\x1b[?69h\x1b[3;6s\x1b[1;3H\x1b[@");
            assert_eq!(text(&t, 0), "ab cdegh");
            run(&mut t, b"\x1b[2P");
            assert_eq!(text(&t, 0), "abde  gh");
        }

        #[test]
        fn lines_insert_and_delete_inside_the_margins() {
            let mut t = Term::new(dims(10, 5));
            run(&mut t, b"1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[2;1H\x1b[L");
            let lines: Vec<String> = (0..5).map(|y| text(&t, y)).collect();
            assert_eq!(lines, ["1", "", "2", "3", "5"]);
            run(&mut t, b"\x1b[2M");
            let lines: Vec<String> = (0..5).map(|y| text(&t, y)).collect();
            assert_eq!(lines, ["1", "3", "", "", "5"]);
        }

        #[test]
        fn origin_mode_homes_to_the_margins() {
            let mut t = Term::new(dims(10, 10));
            run(&mut t, b"\x1b[3;5r\x1b[?6h");
            assert_eq!(cursor(&t), (2, 0));
            run(&mut t, b"\x1b[2;4H");
            assert_eq!(cursor(&t), (3, 3));
            run(&mut t, b"\x1b[9;1H");
            assert_eq!(cursor(&t), (4, 0));
        }

        #[test]
        fn the_saved_cursor_is_per_screen() {
            let mut t = Term::new(dims(10, 10));
            run(
                &mut t,
                b"\x1b[2;3H\x1b7\x1b[?47h\x1b[5;5H\x1b7\x1b[?47l\x1b[1;1H\x1b8",
            );
            assert_eq!(cursor(&t), (1, 2));
            run(&mut t, b"\x1b[?47h\x1b[1;1H\x1b8");
            assert_eq!(cursor(&t), (4, 4));
        }

        #[test]
        fn mode_1049_keeps_the_primary_rows() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"hello\x1b[?1049h\x1b[2;2Halt");
            assert_eq!(text(&t, 1), " alt");
            run(&mut t, b"\x1b[?1049l");
            assert_eq!(text(&t, 0), "hello");
            assert_eq!(text(&t, 1), "");
            assert_eq!(cursor(&t), (0, 5));
        }

        #[test]
        fn xtsave_and_xtrestore_bring_back_bracketed_paste() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"\x1b[?2004h\x1b[?2004s\x1b[?2004l");
            assert!(!t.state().mode(2004));
            run(&mut t, b"\x1b[?2004r");
            assert!(t.state().mode(2004));
        }

        #[test]
        fn colon_and_semicolon_colours_are_equal() {
            let mut a = Term::new(dims(10, 3));
            run(&mut a, b"\x1b[38;2;1;2;3;48;5;7;58;2;4;5;6;4;3m");
            let mut b = Term::new(dims(10, 3));
            run(
                &mut b,
                b"\x1b[38:2::1:2:3m\x1b[48:5:7m\x1b[58:2:4:5:6m\x1b[4m\x1b[3m",
            );
            assert_eq!(a.state().pen, b.state().pen);
            assert_eq!(a.state().pen.fg, Color::Rgb(1, 2, 3));
            assert!(a.state().pen.italic);
            run(&mut b, b"\x1b[4:3m");
            assert_eq!(b.state().pen.underline, Underline::Curly);
        }

        #[test]
        fn rep_repeats_the_last_character() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"ab\x1b[3b");
            assert_eq!(text(&t, 0), "abbbb");
        }

        #[test]
        fn shrinking_with_the_cursor_at_the_bottom_freezes_the_top_lines() {
            let mut t = Term::new(dims(80, 30));
            let lines: Vec<String> = (1..=30).map(|n| format!("r{n}")).collect();
            run(&mut t, lines.join("\r\n").as_bytes());
            assert_eq!(cursor(&t), (29, 3));
            let mut frozen = Vec::new();
            t.resize(dims(80, 10), &mut |e| {
                if let Effect::Frozen { row, .. } = e {
                    frozen.push(row)
                }
            });
            assert_eq!(texts(&frozen), lines[..20]);
            assert_eq!(text(&t, 0), "r21");
            assert_eq!(cursor(&t), (9, 3));
        }

        #[test]
        fn growing_appends_blank_lines() {
            let mut t = Term::new(dims(80, 10));
            run(&mut t, b"top\x1b[10;1Hbottom");
            t.resize(dims(80, 20), &mut |_| panic!("growing freezes nothing"));
            assert_eq!(t.state().grid().lines.len(), 20);
            assert_eq!(text(&t, 0), "top");
            assert_eq!(text(&t, 9), "bottom");
            assert!(t.state().grid().lines[10..].iter().all(Line::is_blank));
            assert_eq!(cursor(&t), (9, 6));
        }
    }

    mod freezing {
        use super::*;

        #[test]
        fn a_progress_bar_leaves_one_row() {
            let mut t = Term::new(dims(80, 24));
            let mut frozen = Vec::new();
            for k in 1..=10_000 {
                frozen.extend(run(&mut t, format!("\r{k}%").as_bytes()).1);
            }
            frozen.extend(run(&mut t, "\r\n".repeat(23).as_bytes()).1);
            assert!(frozen.is_empty());
            frozen.extend(run(&mut t, b"\r\n").1);
            assert_eq!(texts(&frozen), ["10000%"]);
        }

        #[test]
        fn lines_scrolling_off_freeze_in_order() {
            let mut t = Term::new(dims(80, 24));
            let input: String = (1..=100).map(|n| format!("{n}\r\n")).collect();
            let (_, frozen) = run(&mut t, input.as_bytes());
            let expected: Vec<String> = (1..=77).map(|n| n.to_string()).collect();
            assert_eq!(texts(&frozen), expected);
        }

        #[test]
        fn a_scroll_region_below_the_top_freezes_nothing() {
            let mut t = Term::new(dims(80, 24));
            let input: String = (1..=100).map(|n| format!("{n}\r\n")).collect();
            let (_, frozen) = run(&mut t, format!("\x1b[2;24r\x1b[2;1H{input}").as_bytes());
            assert!(frozen.is_empty());
        }

        #[test]
        fn the_alternate_screen_freezes_nothing() {
            let mut t = Term::new(dims(80, 24));
            let input: String = (1..=100).map(|n| format!("{n}\r\n")).collect();
            let (_, frozen) = run(&mut t, format!("\x1b[?1049h{input}\x1b[2J").as_bytes());
            assert!(frozen.is_empty());
        }

        #[test]
        fn clearing_the_screen_freezes_what_was_on_it() {
            let mut t = Term::new(dims(80, 24));
            let (_, frozen) = run(&mut t, b"1\r\n2\r\n3\r\n4\r\n5\r\n\x1b[2J");
            assert_eq!(texts(&frozen), ["1", "2", "3", "4", "5"]);
            assert!(t.state().grid().is_blank());
        }

        #[test]
        fn erasing_scrollback_changes_nothing() {
            let mut t = Term::new(dims(80, 24));
            run(&mut t, b"1\r\n2\r\n3");
            let before = t.state().clone();
            let (_, frozen) = run(&mut t, b"\x1b[3J");
            assert!(frozen.is_empty());
            assert_eq!(*t.state(), before);
        }
    }

    mod classify {
        use super::*;

        fn shared(s: &[u8]) -> Piece {
            Piece::Shared(s.to_vec())
        }

        fn exclusive(kind: ExclusiveKind, s: &[u8]) -> Piece {
            Piece::Exclusive {
                kind,
                bytes: s.to_vec(),
            }
        }

        #[test]
        fn a_clipboard_write_is_one_exclusive_piece() {
            let mut t = Term::new(dims(80, 24));
            let (pieces, _) = run(&mut t, b"a\x1b]52;c;aGk=\x07b");
            assert_eq!(
                pieces,
                [
                    shared(b"a"),
                    exclusive(ExclusiveKind::Clipboard, b"\x1b]52;c;aGk=\x07"),
                    shared(b"b"),
                ]
            );
        }

        #[test]
        fn the_string_terminator_stays_inside_the_piece() {
            let mut t = Term::new(dims(80, 24));
            let (pieces, _) = run(&mut t, b"a\x1b]52;c;aGk=\x1b\\b");
            assert_eq!(
                pieces,
                [
                    shared(b"a"),
                    exclusive(ExclusiveKind::Clipboard, b"\x1b]52;c;aGk=\x1b\\"),
                    shared(b"b"),
                ]
            );
        }

        #[test]
        fn a_split_query_waits_for_its_end() {
            let mut t = Term::new(dims(80, 24));
            assert!(run(&mut t, b"\x1b[").0.is_empty());
            assert_eq!(
                run(&mut t, b"6n").0,
                [exclusive(ExclusiveKind::Query, b"\x1b[6n")]
            );
        }

        #[test]
        fn bells_and_notifications_are_exclusive_but_progress_is_shared() {
            let mut t = Term::new(dims(80, 24));
            assert_eq!(
                run(&mut t, b"\x07").0,
                [exclusive(ExclusiveKind::Bell, b"\x07")]
            );
            assert_eq!(
                run(&mut t, b"\x1b]9;done\x07").0,
                [exclusive(ExclusiveKind::Notification, b"\x1b]9;done\x07")]
            );
            assert_eq!(
                run(&mut t, b"\x1b]9;4;1;50\x07").0,
                [shared(b"\x1b]9;4;1;50\x07")]
            );
        }

        #[test]
        fn a_kitty_graphics_query_is_exclusive_and_a_placement_annotates() {
            let mut t = Term::new(dims(80, 24));
            let query = b"\x1b_Gi=1,a=q;AAAA\x1b\\";
            assert_eq!(
                run(&mut t, query).0,
                [exclusive(ExclusiveKind::Query, query)]
            );
            let place = b"\x1b_Ga=T,f=100;AAAA\x1b\\";
            assert_eq!(run(&mut t, b"ab").0, [shared(b"ab")]);
            assert_eq!(run(&mut t, place).0, [shared(place)]);
            assert_eq!(
                t.state().grid().lines[0].annotations,
                [Annotation {
                    col: 2,
                    bytes: place.to_vec()
                }]
            );
        }

        #[test]
        fn the_pieces_concatenate_to_the_input() {
            for seed in 0..20 {
                let mut rng = Rng::new(seed);
                let input = stream(&mut rng, 4_000, dims(40, 12));
                let mut t = Term::new(dims(40, 12));
                let mut out = Vec::new();
                let mut at = 0;
                while at < input.len() {
                    let end = (at + rng.range(1, 64) as usize).min(input.len());
                    for piece in run(&mut t, &input[at..end]).0 {
                        match piece {
                            Piece::Shared(b) | Piece::Exclusive { bytes: b, .. } => out.extend(b),
                        }
                    }
                    at = end;
                }
                out.extend_from_slice(&t.carry);
                assert_eq!(out, input, "seed {seed}");
            }
        }
    }
}
