//! The scrollback, read from the log: the live Term keeps none. Rows come
//! from a [`History`] in pages of [`PAGE`], each fed through a Term of its
//! own (images included), so scrolling back is endless and reads only the
//! pages it shows. A history that answers later (over a network) holds a
//! scroll or jump until the pages it needs arrived.

use std::collections::BTreeMap;
use std::ops::Range;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::Line;
use alacritty_terminal::term::Config;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::vte::ansi::Processor;
use kraxn::{Reader, Store, Target};

use crate::images::Images;

pub const PAGE: u64 = 256;
/// Pages kept on either side of the shown ones.
const KEEP: u64 = 2;

/// Where a view's history comes from.
pub trait History {
    /// Rows `range` as `Reader::rows` gives them for `target`, or `None`
    /// while they are on their way; once they arrived the host calls
    /// `Terminal::refresh`.
    fn rows(&mut self, range: Range<u64>, target: &Target) -> kraxn::Result<Option<Vec<u8>>>;
}

impl<S: Store> History for Reader<S> {
    fn rows(&mut self, range: Range<u64>, target: &Target) -> kraxn::Result<Option<Vec<u8>>> {
        Reader::rows(self, range, target).map(Some)
    }
}

struct Page {
    /// The page holds the log's rows up to here.
    end: u64,
    term: Term<VoidListener>,
    images: Images,
    /// Lines the rows take: a row from a wider screen wraps.
    lines: usize,
}

/// One line of the view: line `line` of `term`'s grid.
pub struct ViewLine<'a> {
    pub term: &'a Term<VoidListener>,
    pub images: &'a Images,
    pub line: Line,
    pub at: LineRef,
}

/// Where a line of the view comes from, stable while the view scrolls:
/// history sorts before the live screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LineRef {
    /// Line `line` of page `page`.
    History { page: u64, line: usize },
    /// Line of the live screen.
    Live(usize),
}

impl LineRef {
    /// The line `by` lines below (negative: above) in the same Term.
    pub fn offset(self, by: i32) -> Self {
        let moved = |line: usize| line.saturating_add_signed(by as isize);
        match self {
            LineRef::History { page, line } => LineRef::History {
                page,
                line: moved(line),
            },
            LineRef::Live(line) => LineRef::Live(moved(line)),
        }
    }
}

/// A move that waits for pages.
#[derive(Clone, Copy)]
enum Held {
    Scroll(i64),
    Goto(u64),
}

pub struct Pager<H: History> {
    history: H,
    target: Target,
    pages: BTreeMap<u64, Page>,
    /// The top line when scrolled back: line `.1` of page `.0`. `None`
    /// shows the live screen.
    anchor: Option<(u64, usize)>,
    held: Option<Held>,
    /// The first row of the history: `clear` erased the rows before it.
    start: u64,
}

impl<H: History> Pager<H> {
    pub fn new(history: H, target: Target) -> Self {
        Self {
            history,
            target,
            pages: BTreeMap::new(),
            anchor: None,
            held: None,
            start: 0,
        }
    }

    pub fn history(&mut self) -> &mut H {
        &mut self.history
    }

    pub fn follow(&mut self) {
        self.anchor = None;
        self.held = None;
    }

    /// Forgets every page, for a new width.
    pub fn clear(&mut self) {
        self.pages.clear();
    }

    /// Moves the history's first row; a view scrolled back returns to the
    /// live screen. Whether it moved.
    pub fn set_start(&mut self, start: u64) -> bool {
        if start == self.start {
            return false;
        }
        self.start = start;
        self.pages.clear();
        self.anchor = None;
        true
    }

    /// Scrolls `up` lines (negative: down) over `count` rows and the live
    /// screen; reaching the live screen follows it again.
    pub fn scroll(&mut self, up: i64, cols: u16, count: u64) -> kraxn::Result<()> {
        let up = match self.held.take() {
            Some(Held::Scroll(held)) => held + up,
            _ => up,
        };
        if self.try_scroll(up, cols, count)?.is_none() {
            self.held = Some(Held::Scroll(up));
        }
        Ok(())
    }

    /// The scroll done, or `None` when a page is on its way.
    fn try_scroll(&mut self, up: i64, cols: u16, count: u64) -> kraxn::Result<Option<()>> {
        let live = count.div_ceil(PAGE);
        let (mut p, mut o) = match self.anchor {
            Some((p, o)) => (p, o as i64),
            None => (live, 0),
        };
        o -= up;
        while o < 0 {
            if p == self.start / PAGE {
                o = 0;
                break;
            }
            p -= 1;
            let Some(page) = self.page(p, cols, count)? else {
                return Ok(None);
            };
            o += page.lines as i64;
        }
        let anchor = loop {
            if p >= live {
                break None;
            }
            let Some(page) = self.page(p, cols, count)? else {
                return Ok(None);
            };
            let lines = page.lines as i64;
            if o < lines {
                break Some((p, o as usize));
            }
            o -= lines;
            p += 1;
        };
        self.anchor = anchor;
        Ok(Some(()))
    }

    /// Shows row `row` at the top, or the live screen when it is not frozen.
    pub fn goto(&mut self, row: u64, cols: u16, count: u64) -> kraxn::Result<()> {
        self.held = None;
        self.anchor = None;
        let row = row.max(self.start);
        if row < count {
            let p = row / PAGE;
            let Some(page) = self.page(p, cols, count)? else {
                self.held = Some(Held::Goto(row));
                return Ok(());
            };
            // A page the history no longer holds, as after a `clear` the
            // view has not seen yet, leaves the live screen in view.
            if let Some(last) = page.lines.checked_sub(1) {
                let line = (row - (p * PAGE).max(self.start)) as usize;
                self.anchor = Some((p, line.min(last)));
            }
        }
        Ok(())
    }

    /// Does a held move once its pages arrived.
    pub fn retry(&mut self, cols: u16, count: u64) -> kraxn::Result<()> {
        match self.held.take() {
            Some(Held::Scroll(up)) => self.scroll(up, cols, count),
            Some(Held::Goto(row)) => self.goto(row, cols, count),
            None => Ok(()),
        }
    }

    /// Loads the pages `rows` lines from the anchor show and drops the
    /// others but those in `hold`; a page that gained rows since is read
    /// again.
    pub fn prepare(
        &mut self,
        cols: u16,
        rows: usize,
        count: u64,
        hold: Option<(u64, u64)>,
    ) -> kraxn::Result<()> {
        let keep = match self.anchor {
            None => 0..0,
            Some((first, o)) => {
                let live = count.div_ceil(PAGE);
                let (mut p, mut needed) = (first, rows + o);
                while p < live && needed > 0 {
                    let Some(page) = self.page(p, cols, count)? else {
                        break;
                    };
                    needed = needed.saturating_sub(page.lines);
                    p += 1;
                }
                first.saturating_sub(KEEP)..p + KEEP
            }
        };
        self.pages
            .retain(|p, _| keep.contains(p) || hold.is_some_and(|(a, b)| (a..=b).contains(p)));
        Ok(())
    }

    /// The Term and grid line `at` names; `None` for a page not loaded.
    pub(crate) fn resolve<'a>(
        &'a self,
        at: LineRef,
        live: &'a Term<VoidListener>,
    ) -> Option<(&'a Term<VoidListener>, Line)> {
        match at {
            LineRef::History { page, line } => {
                let page = self.pages.get(&page)?;
                (line < page.lines).then(|| {
                    let history = page.term.grid().history_size() as i32;
                    (&page.term, Line(line as i32 - history))
                })
            }
            LineRef::Live(line) => {
                (line < live.screen_lines()).then_some((live, Line(line as i32)))
            }
        }
    }

    /// Every line from `from` to `to`, both included, that the loaded pages
    /// and the live screen hold, in order.
    pub(crate) fn walk(
        &self,
        from: LineRef,
        to: LineRef,
        live: &Term<VoidListener>,
    ) -> Vec<LineRef> {
        let pages = self
            .pages
            .iter()
            .flat_map(|(&page, p)| (0..p.lines).map(move |line| LineRef::History { page, line }));
        let screen = (0..live.screen_lines()).map(LineRef::Live);
        pages
            .chain(screen)
            .filter(|at| (from..=to).contains(at))
            .collect()
    }

    /// The `rows` lines shown: pages from the anchor, then the live screen.
    /// A page still on its way ends the history shown.
    pub fn view<'a>(
        &'a self,
        live: &'a Term<VoidListener>,
        live_images: &'a Images,
        rows: usize,
    ) -> Vec<ViewLine<'a>> {
        let mut out = Vec::with_capacity(rows);
        if let Some((first, o)) = self.anchor {
            let mut o = o;
            let mut p = first;
            while let Some(page) = self.pages.get(&p) {
                let history = page.term.grid().history_size() as i32;
                while o < page.lines && out.len() < rows {
                    out.push(ViewLine {
                        term: &page.term,
                        images: &page.images,
                        line: Line(o as i32 - history),
                        at: LineRef::History { page: p, line: o },
                    });
                    o += 1;
                }
                o = 0;
                p += 1;
            }
        }
        let mut line = 0;
        while out.len() < rows {
            out.push(ViewLine {
                term: live,
                images: live_images,
                line: Line(line),
                at: LineRef::Live(line as usize),
            });
            line += 1;
        }
        out
    }

    /// Page `p`, read again when the log gained rows it should hold; `None`
    /// while it is on its way.
    fn page(&mut self, p: u64, cols: u16, count: u64) -> kraxn::Result<Option<&Page>> {
        let end = ((p + 1) * PAGE).min(count);
        if self.pages.get(&p).is_none_or(|page| page.end < end) {
            let Some(bytes) = self.history.rows(p * PAGE..end, &self.target)? else {
                return Ok(None);
            };
            self.pages.insert(p, load(&bytes, end, cols));
        }
        Ok(self.pages.get(&p))
    }
}

/// A page of rows up to `end`, as `bytes` draw them.
fn load(bytes: &[u8], end: u64, cols: u16) -> Page {
    // Tall enough that no image placed on a row is cut at the bottom.
    let size = TermSize::new(cols.into(), PAGE as usize + 2);
    let config = Config {
        scrolling_history: 4 * PAGE as usize,
        ..Config::default()
    };
    let mut term = Term::new(config, &size, VoidListener);
    let mut images = Images::default();
    images.feed(&mut term, &mut Processor::default(), bytes);
    let grid = term.grid();
    let cursor = &grid.cursor;
    // After the last row's CRLF the cursor is on the line below; a
    // wrapped last row leaves it on its own line.
    let open = cursor.point.column.0 > 0 || cursor.input_needs_wrap;
    let lines = grid.history_size() + cursor.point.line.0 as usize + usize::from(open);
    Page {
        end,
        term,
        images,
        lines,
    }
}
