//! The screen as cells. Crate-private: rows leave it as `Row`.

use serde::{Deserialize, Serialize};

use crate::cell::{Annotation, Attrs, Color, ImageMark, LineKind, Row, Run};

/// A cell's text: one character inline, a string once combining marks joined it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Text {
    One(char),
    Many(String),
}

/// The most bytes a cell's text holds; combining marks past it are dropped.
pub(crate) const MAX_CELL_TEXT: usize = 128;

impl Text {
    /// Joins a combining mark, unless the cell holds `MAX_CELL_TEXT` bytes.
    pub fn push(&mut self, c: char) {
        match self {
            Text::One(first) => *self = Text::Many([*first, c].iter().collect()),
            Text::Many(s) if s.len() + c.len_utf8() <= MAX_CELL_TEXT => s.push(c),
            Text::Many(_) => {}
        }
    }

    pub fn push_to(&self, out: &mut String) {
        match self {
            Text::One(c) => out.push(*c),
            Text::Many(s) => out.push_str(s),
        }
    }

    pub fn write_to(&self, out: &mut Vec<u8>) {
        match self {
            Text::One(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Text::Many(s) => out.extend_from_slice(s.as_bytes()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cell {
    pub text: Text,
    /// 1, 2 for a wide character, 0 for the spacer right of a wide character.
    pub width: u8,
    pub attrs: Attrs,
}

impl Cell {
    /// An erased cell: a space carrying only the background (xterm BCE).
    pub fn blank(bg: Color) -> Cell {
        Cell {
            text: Text::One(' '),
            width: 1,
            attrs: Attrs {
                bg,
                ..Attrs::default()
            },
        }
    }

    pub fn is_default_blank(&self) -> bool {
        self.width == 1 && matches!(self.text, Text::One(' ')) && self.attrs == Attrs::DEFAULT
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Line {
    #[serde(with = "cell_runs")]
    pub cells: Vec<Cell>,
    pub wrapped: bool,
    pub kind: LineKind,
    pub annotations: Vec<Annotation>,
    /// Image rows on this line. Text never touches them; they move with the
    /// line and go when the line is replaced.
    pub images: Vec<ImageMark>,
    /// The `at_micros` of the output that first wrote a visible cell since
    /// the line was last blank: new, scrolled in, cleared or erased whole.
    /// Its row carries it into the history as the time its text appeared.
    pub first_at: Option<u64>,
}

/// `Line::cells` as keyframes store them: runs of cells with equal
/// attributes, each a list of runs of equal text and width as
/// `(count, text, width)`. A blank line is a few bytes instead of a full
/// `Attrs` per cell.
mod cell_runs {
    use serde::de::Error as _;
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{Cell, Text};
    use crate::cell::Attrs;

    /// Cells with equal attributes, as `(count, text, width)` runs.
    type Runs<A, T> = Vec<(A, Vec<(u32, T, u8)>)>;

    pub fn serialize<S: Serializer>(cells: &[Cell], s: S) -> Result<S::Ok, S::Error> {
        AttrRuns(cells).serialize(s)
    }

    /// Cells as `Runs`, borrowed: runs of equal attributes, each `(attrs, TextRuns)`.
    struct AttrRuns<'a>(&'a [Cell]);

    impl Serialize for AttrRuns<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let runs = || self.0.chunk_by(|a, b| a.attrs == b.attrs);
            let mut seq = s.serialize_seq(Some(runs().count()))?;
            for run in runs() {
                seq.serialize_element(&(&run[0].attrs, TextRuns(run)))?;
            }
            seq.end()
        }
    }

    /// Cells as runs of equal text and width, each `(count, text, width)`.
    struct TextRuns<'a>(&'a [Cell]);

    impl Serialize for TextRuns<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let runs = || {
                self.0
                    .chunk_by(|a, b| a.text == b.text && a.width == b.width)
            };
            let mut seq = s.serialize_seq(Some(runs().count()))?;
            for run in runs() {
                seq.serialize_element(&(run.len() as u32, &run[0].text, run[0].width))?;
            }
            seq.end()
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Cell>, D::Error> {
        let runs = Runs::<Attrs, Text>::deserialize(d)?;
        let mut cells = Vec::new();
        for (attrs, same) in runs {
            for (n, text, width) in same {
                // A line has at most `u16::MAX` cells; a corrupt count must
                // not allocate more.
                if cells.len() + n as usize > u16::MAX as usize {
                    return Err(D::Error::custom("a line holds more than 65535 cells"));
                }
                cells.extend((0..n).map(|_| Cell {
                    text: text.clone(),
                    width,
                    attrs: attrs.clone(),
                }));
            }
        }
        Ok(cells)
    }
}

impl Line {
    pub fn new(cols: u16, bg: Color) -> Line {
        Line {
            cells: vec![Cell::blank(bg); cols as usize],
            wrapped: false,
            kind: LineKind::Single,
            annotations: Vec::new(),
            images: Vec::new(),
            first_at: None,
        }
    }

    /// Blanks the cells and resets everything but the image marks.
    pub fn clear(&mut self, bg: Color) {
        self.cells.fill(Cell::blank(bg));
        self.wrapped = false;
        self.kind = LineKind::Single;
        self.annotations.clear();
        self.first_at = None;
    }

    /// Makes this a blank line of `cols` cells, as `Line::new` gives, keeping its allocations.
    pub fn reset(&mut self, cols: u16, bg: Color) {
        self.cells.clear();
        self.cells.resize(cols as usize, Cell::blank(bg));
        self.wrapped = false;
        self.kind = LineKind::Single;
        self.annotations.clear();
        self.images.clear();
        self.first_at = None;
    }

    /// Makes this a copy of `other`, keeping its allocations where they suffice.
    pub fn copy_from(&mut self, other: &Line) {
        self.cells.clone_from(&other.cells);
        self.annotations.clone_from(&other.annotations);
        self.images.clone_from(&other.images);
        self.wrapped = other.wrapped;
        self.kind = other.kind;
        self.first_at = other.first_at;
    }

    /// Notes that output at `now` wrote a visible cell, unless output did
    /// since the line was last blank.
    pub fn written(&mut self, now: u64) {
        if self.first_at.is_none() {
            self.first_at = Some(now);
        }
    }

    pub fn is_blank(&self) -> bool {
        self.kind == LineKind::Single
            && self.annotations.is_empty()
            && self.images.is_empty()
            && self.cells.iter().all(Cell::is_default_blank)
    }

    /// What `to_row` builds, without allocating once the buffers are large
    /// enough: the text of its runs concatenated into `text`, and per run the
    /// end of its text in `text` and the index of its first cell.
    pub fn runs_into(&self, text: &mut String, runs: &mut Vec<(usize, usize)>) {
        text.clear();
        runs.clear();
        let end = self
            .cells
            .iter()
            .rposition(|c| !c.is_default_blank())
            .map_or(0, |i| i + 1);
        for (i, cell) in self.cells[..end].iter().enumerate() {
            if cell.width == 0 {
                continue;
            }
            match runs.last() {
                Some(&(_, first)) if self.cells[first].attrs == cell.attrs => {}
                _ => runs.push((0, i)),
            }
            cell.text.push_to(text);
            runs.last_mut().expect("pushed above").0 = text.len();
        }
    }

    pub fn to_row(&self) -> Row {
        let (mut text, mut runs) = (String::new(), Vec::new());
        self.runs_into(&mut text, &mut runs);
        let mut start = 0;
        let runs = runs
            .iter()
            .map(|&(end, first)| {
                let run = Run {
                    text: text[start..end].to_owned(),
                    attrs: self.cells[first].attrs.clone(),
                };
                start = end;
                run
            })
            .collect();
        Row {
            kind: self.kind,
            wrapped: self.wrapped,
            runs,
            annotations: self.annotations.clone(),
            images: self.images.clone(),
        }
    }

    /// Writes `cell` at `x` (and its spacer at `x + 1` when wide), blanking the
    /// other half of any wide character it overwrites.
    pub fn put(&mut self, x: usize, cell: Cell) {
        let wide = cell.width == 2;
        self.split_wide_at(x);
        if wide {
            self.split_wide_at(x + 1);
            self.cells[x + 1] = Cell {
                text: Text::Many(String::new()),
                width: 0,
                attrs: cell.attrs.clone(),
            };
        }
        self.cells[x] = cell;
    }

    /// Writes ASCII `text` (0x20..=0x7e) at `x..x + text.len()` with `attrs`, blanking the
    /// other half of any wide character it overwrites, as `put` does per cell.
    pub fn put_ascii(&mut self, x: usize, text: &[u8], attrs: &Attrs) {
        self.split_wide_at(x);
        self.split_wide_at(x + text.len() - 1);
        for (cell, &b) in self.cells[x..x + text.len()].iter_mut().zip(text) {
            cell.text = Text::One(b as char);
            cell.width = 1;
            cell.attrs.clone_from(attrs);
        }
    }

    /// Blanks the other half when `x` is one half of a wide character.
    fn split_wide_at(&mut self, x: usize) {
        match self.cells[x].width {
            0 if x > 0 && self.cells[x - 1].width == 2 => {
                self.cells[x - 1] = Cell::blank(Color::Default)
            }
            2 if x + 1 < self.cells.len() && self.cells[x + 1].width == 0 => {
                self.cells[x + 1] = Cell::blank(Color::Default)
            }
            _ => {}
        }
    }

    /// Blanks any half of a wide character that lost its other half.
    pub fn fix_wide(&mut self) {
        let len = self.cells.len();
        for i in 0..len {
            let orphan = match self.cells[i].width {
                2 => i + 1 >= len || self.cells[i + 1].width != 0,
                0 => i == 0 || self.cells[i - 1].width != 2,
                _ => false,
            };
            if orphan {
                self.cells[i] = Cell::blank(Color::Default);
            }
        }
    }

    /// Blanks `[from, to)` and drops the annotations anchored there. Blanking
    /// the whole line makes it blank again, as far as `first_at` goes.
    pub fn erase(&mut self, from: usize, to: usize, bg: Color) {
        let to = to.min(self.cells.len());
        if from >= to {
            return;
        }
        for cell in &mut self.cells[from..to] {
            *cell = Cell::blank(bg);
        }
        self.annotations
            .retain(|a| (a.col as usize) < from || (a.col as usize) >= to);
        if from == 0 && to == self.cells.len() {
            self.first_at = None;
        }
        self.fix_wide();
    }

    /// Inserts `n` blanks at `at`, shifting `[at, end)` right; cells pushed past `end` are lost.
    pub fn insert_blanks(&mut self, at: usize, n: usize, end: usize, bg: Color) {
        if at >= end {
            return;
        }
        let n = n.min(end - at);
        self.cells[at..end].rotate_right(n);
        for cell in &mut self.cells[at..at + n] {
            *cell = Cell::blank(bg);
        }
        self.annotations.retain_mut(|a| {
            let col = a.col as usize;
            if col < at || col >= end {
                return true;
            }
            a.col = (col + n) as u16;
            col + n < end
        });
        self.fix_wide();
    }

    /// Deletes `n` cells at `at`, shifting `[at + n, end)` left and blanking the gap at `end`.
    pub fn delete_cells(&mut self, at: usize, n: usize, end: usize, bg: Color) {
        if at >= end {
            return;
        }
        let n = n.min(end - at);
        self.cells[at..end].rotate_left(n);
        for cell in &mut self.cells[end - n..end] {
            *cell = Cell::blank(bg);
        }
        self.annotations.retain_mut(|a| {
            let col = a.col as usize;
            if col < at || col >= end {
                return true;
            }
            if col < at + n {
                return false;
            }
            a.col = (col - n) as u16;
            true
        });
        self.fix_wide();
    }

    /// Cuts or pads to `cols` cells, without reflow.
    pub fn set_cols(&mut self, cols: u16) {
        self.cells
            .resize(cols as usize, Cell::blank(Color::Default));
        self.annotations.retain(|a| a.col < cols);
        self.fix_wide();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Grid {
    pub lines: Vec<Line>,
}

impl Grid {
    pub fn new(cols: u16, rows: u16) -> Grid {
        Grid {
            lines: vec![Line::new(cols, Color::Default); rows as usize],
        }
    }

    fn cols(&self) -> usize {
        self.lines.first().map_or(0, |l| l.cells.len())
    }

    pub fn is_blank(&self) -> bool {
        self.lines.iter().all(Line::is_blank)
    }

    /// Scrolls `[top, bottom) x [left, right)` up by `n`, blanking the gap at the bottom.
    pub fn scroll_up(
        &mut self,
        top: usize,
        bottom: usize,
        left: usize,
        right: usize,
        n: usize,
        bg: Color,
    ) {
        let n = n.min(bottom.saturating_sub(top));
        if n == 0 {
            return;
        }
        let cols = self.cols();
        if left == 0 && right == cols {
            self.lines[top..bottom].rotate_left(n);
            for line in &mut self.lines[bottom - n..bottom] {
                line.reset(cols as u16, bg);
            }
            return;
        }
        for y in top..bottom {
            if y + n < bottom {
                let (a, b) = self.lines.split_at_mut(y + n);
                a[y].cells[left..right].clone_from_slice(&b[0].cells[left..right]);
            } else {
                self.lines[y].cells[left..right].fill(Cell::blank(bg));
            }
            self.lines[y].fix_wide();
        }
    }

    /// Scrolls `[top, bottom) x [left, right)` down by `n`, inserting blanks at the top.
    pub fn scroll_down(
        &mut self,
        top: usize,
        bottom: usize,
        left: usize,
        right: usize,
        n: usize,
        bg: Color,
    ) {
        let n = n.min(bottom.saturating_sub(top));
        if n == 0 {
            return;
        }
        let cols = self.cols();
        if left == 0 && right == cols {
            self.lines[top..bottom].rotate_right(n);
            for line in &mut self.lines[top..top + n] {
                line.reset(cols as u16, bg);
            }
            return;
        }
        for y in (top..bottom).rev() {
            if y >= top + n {
                let (a, b) = self.lines.split_at_mut(y);
                b[0].cells[left..right].clone_from_slice(&a[y - n].cells[left..right]);
            } else {
                self.lines[y].cells[left..right].fill(Cell::blank(bg));
            }
            self.lines[y].fix_wide();
        }
    }
}
