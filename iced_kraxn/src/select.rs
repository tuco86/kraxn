//! Text selected with the mouse: a range of cells over history pages and
//! the live screen, by cell, word, logical line or block, and its text.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::{Dimensions as _, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};

use crate::images;
use crate::pager::{History, LineRef, Pager};
use crate::render::spacer;

/// What a selection takes between its ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectKind {
    /// The cells from one end to the other.
    Simple,
    /// Whole words at either end.
    Word,
    /// Whole logical lines, wrapped ones included.
    Line,
    /// The same columns on every line.
    Block,
}

/// Separate words, besides cells of images.
const DELIMITERS: &str = ",│`|:\"' ()[]{}<>\t";

/// A cell of the view, by the line that holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Point {
    pub at: LineRef,
    pub col: usize,
}

pub(crate) struct Selection {
    kind: SelectKind,
    /// Where the selection started.
    anchor: Point,
    /// Where it was dragged to.
    head: Point,
    /// The first and last cell taken, `anchor` and `head` in order and
    /// grown to `kind`.
    start: Point,
    end: Point,
    /// Text of the live lines the selection covers, as it was when last set.
    live: Vec<String>,
}

impl Selection {
    pub fn new(
        kind: SelectKind,
        at: Point,
        pager: &Pager<impl History>,
        live: &Term<VoidListener>,
    ) -> Self {
        let mut selection = Self {
            kind,
            anchor: at,
            head: at,
            start: at,
            end: at,
            live: Vec::new(),
        };
        selection.grow(pager, live);
        selection
    }

    pub fn set_head(&mut self, at: Point, pager: &Pager<impl History>, live: &Term<VoidListener>) {
        self.head = at;
        self.grow(pager, live);
    }

    /// A press without a drag: no selection.
    pub fn is_click(&self) -> bool {
        self.kind == SelectKind::Simple && self.anchor == self.head
    }

    /// The pages the selection covers, first and last.
    pub fn pages(&self) -> Option<(u64, u64)> {
        match (self.start.at, self.end.at) {
            (LineRef::History { page: a, .. }, LineRef::History { page: b, .. }) => Some((a, b)),
            (LineRef::History { page, .. }, LineRef::Live(_)) => Some((page, u64::MAX)),
            (LineRef::Live(_), _) => None,
        }
    }

    /// Whether a live line the selection covers shows other text than when
    /// it was set.
    pub fn live_changed(&self, live: &Term<VoidListener>) -> bool {
        self.live_texts(live) != self.live
    }

    /// The columns taken on line `at`, first and last, of `cols`.
    pub fn columns(&self, at: LineRef, cols: usize) -> Option<(usize, usize)> {
        if at < self.start.at || at > self.end.at || cols == 0 {
            return None;
        }
        if self.kind == SelectKind::Block {
            return Some((self.start.col, self.end.col.min(cols - 1)));
        }
        let first = if at == self.start.at {
            self.start.col
        } else {
            0
        };
        let last = if at == self.end.at {
            self.end.col.min(cols - 1)
        } else {
            cols - 1
        };
        (first <= last).then_some((first, last))
    }

    /// The selected text: a line wrapped by the terminal comes out whole,
    /// trailing blanks are dropped; `None` when that leaves nothing.
    pub fn text(&self, pager: &Pager<impl History>, live: &Term<VoidListener>) -> Option<String> {
        let lines = pager.walk_lines(self.start.at, self.end.at, live);
        let mut out = String::new();
        for (i, &at) in lines.iter().enumerate() {
            let Some((term, line)) = pager.resolve(at, live) else {
                continue;
            };
            let cols = term.columns();
            let Some((first, last)) = self.columns(at, cols) else {
                continue;
            };
            let row = &term.grid()[line];
            for col in first..=last {
                push_cell(&mut out, &row[Column(col)], Some(' '));
            }
            let final_line = i + 1 == lines.len();
            let wraps = row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            if self.kind != SelectKind::Block && last == cols - 1 && wraps && !final_line {
                continue;
            }
            out.truncate(out.trim_end_matches(' ').len());
            if !final_line {
                out.push('\n');
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// Orders and grows the ends by kind and takes the live snapshot.
    fn grow(&mut self, pager: &Pager<impl History>, live: &Term<VoidListener>) {
        let (mut start, mut end) = if self.head < self.anchor {
            (self.head, self.anchor)
        } else {
            (self.anchor, self.head)
        };
        match self.kind {
            SelectKind::Simple => {}
            SelectKind::Block => {
                start.col = self.anchor.col.min(self.head.col);
                end.col = self.anchor.col.max(self.head.col);
            }
            SelectKind::Word => {
                if let Some((term, line)) = pager.resolve(start.at, live) {
                    start.col = word_edge(&term.grid()[line], start.col, term.columns(), -1);
                }
                if let Some((term, line)) = pager.resolve(end.at, live) {
                    end.col = word_edge(&term.grid()[line], end.col, term.columns(), 1);
                }
            }
            SelectKind::Line => {
                if let Some((term, line)) = pager.resolve(start.at, live) {
                    let mut up = line;
                    let last = Column(term.columns() - 1);
                    while up > term.topmost_line()
                        && term.grid()[up - 1i32][last].flags.contains(Flags::WRAPLINE)
                    {
                        up -= 1i32;
                    }
                    start = Point {
                        at: start.at.offset(up.0 - line.0),
                        col: 0,
                    };
                }
                if let Some((term, line)) = pager.resolve(end.at, live) {
                    let mut down = line;
                    let last = Column(term.columns() - 1);
                    while down < term.bottommost_line()
                        && term.grid()[down][last].flags.contains(Flags::WRAPLINE)
                    {
                        down += 1i32;
                    }
                    end = Point {
                        at: end.at.offset(down.0 - line.0),
                        col: last.0,
                    };
                }
            }
        }
        self.start = start;
        self.end = end;
        self.live = self.live_texts(live);
    }

    /// Text of the live lines the selection covers, every column.
    fn live_texts(&self, live: &Term<VoidListener>) -> Vec<String> {
        let LineRef::Live(last) = self.end.at else {
            return Vec::new();
        };
        let first = match self.start.at {
            LineRef::Live(first) => first,
            LineRef::History { .. } => 0,
        };
        let last = last.min(live.screen_lines().saturating_sub(1));
        (first..=last)
            .map(|line| {
                let row = &live.grid()[Line(line as i32)];
                let mut text = String::new();
                for col in 0..live.columns() {
                    push_cell(&mut text, &row[Column(col)], Some(' '));
                }
                text
            })
            .collect()
    }
}

/// Appends what `cell` shows: nothing for the spacer of a wide char,
/// `image` for a cell of an image (its placeholder must not leak), else the
/// char and its combining marks.
pub(crate) fn push_cell(out: &mut String, cell: &Cell, image: Option<char>) {
    if spacer(cell) {
        return;
    }
    if images::cell_ref(cell).is_some() {
        out.extend(image);
        return;
    }
    out.push(cell.c);
    out.extend(cell.zerowidth().unwrap_or_default());
}

/// The last column of the word at `col` of `row` towards `step` (-1: left,
/// 1: right); a delimiter is a word of its own.
fn word_edge(row: &Row<Cell>, col: usize, cols: usize, step: isize) -> usize {
    let word = |c: usize| {
        let cell = &row[Column(c)];
        spacer(cell) || (!DELIMITERS.contains(cell.c) && images::cell_ref(cell).is_none())
    };
    let mut col = col.min(cols.saturating_sub(1));
    if !word(col) {
        return col;
    }
    while let Some(next) = col
        .checked_add_signed(step)
        .filter(|&n| n < cols && word(n))
    {
        col = next;
    }
    col
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::vte::ansi::{Color, NamedColor};
    use kraxn::{Dimensions, Target};

    use super::*;
    use crate::restored;

    /// No history: every line is on the live screen.
    struct Empty;

    impl History for Empty {
        fn rows(&mut self, _: std::ops::Range<u64>, _: &Target) -> kraxn::Result<Option<Vec<u8>>> {
            Ok(Some(Vec::new()))
        }
    }

    fn select(
        bytes: &[u8],
        cols: u16,
        kind: SelectKind,
        from: (usize, usize),
        to: (usize, usize),
        edit: impl FnOnce(&mut Term<VoidListener>),
    ) -> Option<String> {
        let (mut term, ..) = restored(bytes, Dimensions { cols, rows: 4 });
        edit(&mut term);
        let pager = Pager::new(Empty, Target::NATIVE, false);
        let point = |(line, col)| Point {
            at: LineRef::Live(line),
            col,
        };
        let mut selection = Selection::new(kind, point(from), &pager, &term);
        selection.set_head(point(to), &pager, &term);
        selection.text(&pager, &term)
    }

    #[test]
    fn a_wrapped_line_copies_without_a_newline() {
        let text = select(
            b"abcdefgh\r\nxy",
            5,
            SelectKind::Simple,
            (0, 0),
            (2, 4),
            |_| {},
        );
        assert_eq!(text.as_deref(), Some("abcdefgh\nxy"));
    }

    #[test]
    fn a_wide_char_copies_once() {
        let text = select(
            "a\u{4e2d}b".as_bytes(),
            10,
            SelectKind::Simple,
            (0, 0),
            (0, 9),
            |_| {},
        );
        assert_eq!(text.as_deref(), Some("a\u{4e2d}b"));
    }

    #[test]
    fn an_image_cell_copies_as_a_space() {
        let text = select(b"abXcd", 10, SelectKind::Simple, (0, 0), (0, 9), |term| {
            let image = images::image_cell(7, 0, 0, Color::Named(NamedColor::Background));
            term.grid_mut()[Line(0)][Column(2)] = image.clone();
            term.grid_mut()[Line(0)][Column(7)] = image;
        });
        assert_eq!(text.as_deref(), Some("ab cd"));
    }

    #[test]
    fn a_block_copies_the_columns_of_each_line() {
        let text = select(
            b"abcdef\r\nghijkl",
            10,
            SelectKind::Block,
            (0, 1),
            (1, 3),
            |_| {},
        );
        assert_eq!(text.as_deref(), Some("bcd\nhij"));
    }
}
