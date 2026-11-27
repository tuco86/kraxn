//! The scrollback, read from the store: the live Term keeps none. Rows come
//! from `Reader::rows` in pages of [`PAGE`], each fed through a Term of its
//! own (images included), so scrolling back is endless and reads only the
//! pages it shows.

use std::collections::BTreeMap;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::Line;
use alacritty_terminal::term::Config;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::vte::ansi::Processor;
use gmerkt::{Reader, Store, Target};

use crate::images::Images;

pub const PAGE: u64 = 256;
/// Pages kept on either side of the shown ones.
const KEEP: u64 = 2;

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
    pub live: bool,
}

pub struct Pager<S: Store> {
    reader: Reader<S>,
    target: Target,
    pages: BTreeMap<u64, Page>,
    /// The top line when scrolled back: line `.1` of page `.0`. `None`
    /// shows the live screen.
    anchor: Option<(u64, usize)>,
}

impl<S: Store> Pager<S> {
    pub fn new(reader: Reader<S>, target: Target) -> Self {
        Self {
            reader,
            target,
            pages: BTreeMap::new(),
            anchor: None,
        }
    }

    pub fn follow(&mut self) {
        self.anchor = None;
    }

    /// Forgets every page, for a new width.
    pub fn clear(&mut self) {
        self.pages.clear();
    }

    /// Scrolls `up` lines (negative: down) over `count` rows and the live
    /// screen; reaching the live screen follows it again.
    pub fn scroll(&mut self, up: i64, cols: u16, count: u64) -> gmerkt::Result<()> {
        let live = count.div_ceil(PAGE);
        let (mut p, mut o) = match self.anchor {
            Some((p, o)) => (p, o as i64),
            None => (live, 0),
        };
        o -= up;
        while o < 0 {
            if p == 0 {
                o = 0;
                break;
            }
            p -= 1;
            o += self.page(p, cols, count)?.lines as i64;
        }
        self.anchor = loop {
            if p >= live {
                break None;
            }
            let lines = self.page(p, cols, count)?.lines as i64;
            if o < lines {
                break Some((p, o as usize));
            }
            o -= lines;
            p += 1;
        };
        Ok(())
    }

    /// Shows row `row` at the top, or the live screen when it is not frozen.
    pub fn goto(&mut self, row: u64, cols: u16, count: u64) -> gmerkt::Result<()> {
        self.anchor = None;
        if row < count {
            let p = row / PAGE;
            let lines = self.page(p, cols, count)?.lines;
            self.anchor = Some((p, ((row % PAGE) as usize).min(lines - 1)));
        }
        Ok(())
    }

    /// Loads the pages `rows` lines from the anchor show and drops the
    /// others; a page that gained rows since is read again.
    pub fn prepare(&mut self, cols: u16, rows: usize, count: u64) -> gmerkt::Result<()> {
        let Some((first, o)) = self.anchor else {
            self.pages.clear();
            return Ok(());
        };
        let live = count.div_ceil(PAGE);
        let (mut p, mut needed) = (first, rows + o);
        while p < live && needed > 0 {
            needed = needed.saturating_sub(self.page(p, cols, count)?.lines);
            p += 1;
        }
        let keep = first.saturating_sub(KEEP)..p + KEEP;
        self.pages.retain(|p, _| keep.contains(p));
        Ok(())
    }

    /// The `rows` lines shown: pages from the anchor, then the live screen.
    pub fn view<'a>(
        &'a self,
        live: &'a Term<VoidListener>,
        live_images: &'a Images,
        rows: usize,
    ) -> Vec<ViewLine<'a>> {
        let mut out = Vec::with_capacity(rows);
        if let Some((first, o)) = self.anchor {
            let mut o = o;
            for (_, page) in self.pages.range(first..) {
                let history = page.term.grid().history_size() as i32;
                while o < page.lines && out.len() < rows {
                    out.push(ViewLine {
                        term: &page.term,
                        images: &page.images,
                        line: Line(o as i32 - history),
                        live: false,
                    });
                    o += 1;
                }
                o = 0;
            }
        }
        let mut line = 0;
        while out.len() < rows {
            out.push(ViewLine {
                term: live,
                images: live_images,
                line: Line(line),
                live: true,
            });
            line += 1;
        }
        out
    }

    /// Page `p`, read again when the log gained rows it should hold.
    fn page(&mut self, p: u64, cols: u16, count: u64) -> gmerkt::Result<&Page> {
        let end = ((p + 1) * PAGE).min(count);
        if self.pages.get(&p).is_none_or(|page| page.end < end) {
            let page = self.load(p * PAGE..end, cols)?;
            self.pages.insert(p, page);
        }
        Ok(&self.pages[&p])
    }

    fn load(&self, rows: std::ops::Range<u64>, cols: u16) -> gmerkt::Result<Page> {
        let bytes = self.reader.rows(rows.clone(), &self.target)?;
        // Tall enough that no image placed on a row is cut at the bottom.
        let size = TermSize::new(cols.into(), PAGE as usize + 2);
        let config = Config {
            scrolling_history: 4 * PAGE as usize,
            ..Config::default()
        };
        let mut term = Term::new(config, &size, VoidListener);
        let mut images = Images::default();
        images.feed(&mut term, &mut Processor::default(), &bytes);
        let grid = term.grid();
        let cursor = &grid.cursor;
        // After the last row's CRLF the cursor is on the line below; a
        // wrapped last row leaves it on its own line.
        let open = cursor.point.column.0 > 0 || cursor.input_needs_wrap;
        let lines = grid.history_size() + cursor.point.line.0 as usize + usize::from(open);
        Ok(Page {
            end: rows.end,
            term,
            images,
            lines,
        })
    }
}
