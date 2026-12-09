//! An iced widget for a kraxn session, drawn by a wgpu pipeline: the live
//! screen in an alacritty_terminal `Term` without scrollback, history paged
//! from a [`History`] (a `Reader`, or rows asked of a server), and images
//! drawn from kraxn's own image records (`Target::NATIVE`).
//!
//! A [`Terminal`] holds a session as its host feeds it: a restore, live
//! bytes, sizes, rows that arrived. [`Terminal::view`] is the widget. It
//! draws the terminal as one primitive in the host's font and reports what
//! the user does as an [`Action`]: kraxn input for the recorder, scrolling,
//! the size the pane wants, copying, links and the lease. It selects text
//! with the mouse, labels what may be worth copying (quick select) and shows
//! a program's OSC 9;4 progress as a bar. [`Terminal::finished`] shows a log
//! that ended: its history alone, following its last row.

mod cache;
mod font;
mod geometry;
mod hints;
mod images;
mod input;
mod pager;
mod pipeline;
mod progress;
mod render;
mod select;
mod style;
mod widget;

use std::cell::RefCell;
use std::ops::Range;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::Hyperlink;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, Processor};
use kraxn::{Dimensions, Target, TerminalInfo};

pub use font::cell_size;
pub use hints::Hint;
pub use input::{button, key_event, modifiers};
pub use pager::{History, PAGE};
pub use progress::Progress;
pub use render::Palette;
pub use style::{Catalog, Style, StyleFn, default};
pub use widget::{Action, Screen};

use hints::Hints;
use images::Images;
use pager::{LineRef, Pager, ViewLine};
use render::Frozen;
use select::{SelectKind, Selection};

/// A session's live screen and its history, as its host feeds them.
pub struct Terminal<H: History> {
    term: Term<VoidListener>,
    parser: Processor,
    images: Images,
    pager: Pager<H>,
    info: TerminalInfo,
    dims: Dimensions,
    /// Survives scrolling; a change of the live lines it covers, a restore,
    /// a resize or a moved history start clear it. The view's: the widget
    /// sets it through the shared borrow it draws with.
    selection: RefCell<Option<Selection>>,
    /// Quick select's labels, and the lines they label as they were when it
    /// began: output goes on, and no label moves off its text.
    quick: RefCell<Option<QuickSelect>>,
    /// The last OSC 9;4 in the live bytes since the restore.
    progress: Option<Progress>,
}

struct QuickSelect {
    hints: Hints,
    lines: Vec<Frozen>,
}

/// A Term brought to a restore's screen, `bytes` for `dims`. It keeps no
/// scrollback: the pager reads that from the log.
fn restored(bytes: &[u8], dims: Dimensions) -> (Term<VoidListener>, Processor, Images) {
    let size = TermSize::new(dims.cols.into(), dims.rows.into());
    let config = Config {
        scrolling_history: 0,
        ..Config::default()
    };
    let mut term = Term::new(config, &size, VoidListener);
    let mut parser = Processor::default();
    let mut images = Images::default();
    images.feed(&mut term, &mut parser, bytes);
    (term, parser, images)
}

impl<H: History> Terminal<H> {
    /// A view of a restore's screen (`Restore::bytes` for `dims`); history
    /// comes from `history` for `target`. `info` is what the session was
    /// told about this terminal: the cell size a resize is measured
    /// against, and the colours a style without a palette draws with.
    pub fn new(
        bytes: &[u8],
        dims: Dimensions,
        history: H,
        target: Target,
        info: TerminalInfo,
    ) -> Self {
        let (term, parser, images) = restored(bytes, dims);
        Self {
            term,
            parser,
            images,
            pager: Pager::new(history, target, false),
            info,
            dims,
            selection: RefCell::new(None),
            quick: RefCell::new(None),
            progress: None,
        }
    }

    /// A view of a log that ended, whose history holds `rows`: no live
    /// screen and no cursor, `dims.rows` lines that follow the last row,
    /// laid out `dims.cols` wide. Scrolling, jumps, `refresh` and selecting
    /// work as for a live view; `feed` and `restore` change a screen it does
    /// not show.
    pub fn finished(
        history: H,
        rows: Range<u64>,
        dims: Dimensions,
        target: Target,
        info: TerminalInfo,
    ) -> kraxn::Result<Self> {
        let (term, parser, images) = restored(b"", dims);
        let mut terminal = Self {
            term,
            parser,
            images,
            pager: Pager::new(history, target, true),
            info,
            dims,
            selection: RefCell::new(None),
            quick: RefCell::new(None),
            progress: None,
        };
        terminal.pager.set_start(rows.start);
        terminal.prepare(rows.end)?;
        Ok(terminal)
    }

    /// Rebuilds the live screen from a restore (`dims` become the view's).
    pub fn restore(&mut self, bytes: &[u8], dims: Dimensions) {
        *self.quick.get_mut() = None;
        (self.term, self.parser, self.images) = restored(bytes, dims);
        self.dims = dims;
        self.pager.clear();
        *self.selection.get_mut() = None;
        self.progress = None;
    }

    pub fn history(&mut self) -> &mut H {
        self.pager.history()
    }

    /// Pages arrived from the history: a scroll or jump waiting for them
    /// happens now.
    pub fn refresh(&mut self, row_count: u64) -> kraxn::Result<()> {
        self.pager
            .retry(self.dims.cols, self.dims.rows.into(), row_count)?;
        self.prepare(row_count)
    }

    /// Live bytes (`Output::shared`); `row_count` is the log's after them.
    pub fn feed(&mut self, shared: &[u8], row_count: u64) -> kraxn::Result<()> {
        self.images.feed(&mut self.term, &mut self.parser, shared);
        if let Some(progress) = progress::last(shared) {
            self.progress = progress;
        }
        // A view scrolled back stays where it is; its last page may have
        // gained rows.
        self.prepare(row_count)?;
        let selection = self.selection.get_mut();
        if selection
            .as_ref()
            .is_some_and(|s| s.live_changed(&self.term))
        {
            *selection = None;
        }
        Ok(())
    }

    /// The log's first history row: `clear` erased the rows before it. A
    /// view scrolled back returns to the live screen when it moves.
    pub fn set_history_start(&mut self, start: u64) {
        if self.pager.set_start(start) {
            *self.selection.get_mut() = None;
        }
    }

    /// Lines up (negative: down) into history.
    pub fn scroll(&mut self, lines: i64, row_count: u64) -> kraxn::Result<()> {
        *self.quick.get_mut() = None;
        self.pager
            .scroll(lines, self.dims.cols, self.dims.rows.into(), row_count)?;
        self.prepare(row_count)
    }

    /// Row `row` of the log at the top.
    pub fn goto(&mut self, row: u64, row_count: u64) -> kraxn::Result<()> {
        *self.quick.get_mut() = None;
        self.pager
            .goto(row, self.dims.cols, self.dims.rows.into(), row_count)?;
        self.prepare(row_count)
    }

    /// Back to the live screen, or a finished log's last row.
    pub fn follow(&mut self) {
        self.pager.follow();
    }

    pub fn resize(&mut self, dims: Dimensions, row_count: u64) -> kraxn::Result<()> {
        *self.quick.get_mut() = None;
        self.term
            .resize(TermSize::new(dims.cols.into(), dims.rows.into()));
        self.dims = dims;
        // Pages are laid out for a width.
        self.pager.clear();
        *self.selection.get_mut() = None;
        self.prepare(row_count)
    }

    pub fn dims(&self) -> Dimensions {
        self.dims
    }

    /// What the session was told about this terminal.
    pub fn info(&self) -> &TerminalInfo {
        &self.info
    }

    /// The session was told `info`, as an [`Action::Resize`] asked.
    pub fn set_info(&mut self, info: TerminalInfo) {
        self.info = info;
    }

    /// The program's progress, as its last OSC 9;4 set it.
    pub fn progress(&self) -> Option<Progress> {
        self.progress
    }

    /// Labels what the view shows that may be worth copying; false when
    /// there is nothing. The widget takes the keys that follow while it
    /// has the keyboard.
    pub fn quick_select(&mut self) -> bool {
        let lines = self
            .pager
            .view(&self.term, &self.images, self.dims.rows.into());
        let quick = Hints::new(&lines).map(|hints| QuickSelect {
            hints,
            lines: lines.iter().map(Frozen::new).collect(),
        });
        let started = quick.is_some();
        *self.quick.get_mut() = quick;
        started
    }

    pub fn quick_selecting(&self) -> bool {
        self.quick.borrow().is_some()
    }

    /// A key typed in quick select (with its modifiers applied); anything but
    /// [`Hint::Pending`] ends it.
    pub fn quick_select_key(&self, key: &iced::keyboard::Key) -> Hint {
        let mut quick = self.quick.borrow_mut();
        let Some(select) = quick.as_mut() else {
            return Hint::Cancelled;
        };
        let hint = select.hints.key(key);
        if hint != Hint::Pending {
            *quick = None;
        }
        hint
    }

    /// The selected text; `None` without a selection.
    pub fn selection_text(&self) -> Option<String> {
        self.selection
            .borrow()
            .as_ref()?
            .text(&self.pager, &self.term)
    }

    pub fn select_clear(&mut self) {
        *self.selection.get_mut() = None;
    }

    /// The widget that draws this terminal and reports what the user does.
    pub fn view<'a, Message, Theme: Catalog>(&'a self) -> Screen<'a, H, Message, Theme> {
        Screen::new(self)
    }

    /// The lines shown, top to bottom.
    fn lines(&self) -> Vec<ViewLine<'_>> {
        self.pager
            .view(&self.term, &self.images, self.dims.rows.into())
    }

    /// The view line, column and shape of the cursor, while the view shows
    /// its line.
    fn cursor(&self, lines: &[ViewLine<'_>]) -> Option<(u16, u16, CursorShape)> {
        if self.pager.finished() {
            return None;
        }
        let cursor = self.term.renderable_content().cursor;
        let line = usize::try_from(cursor.point.line.0).ok()?;
        let row = lines.iter().position(|l| l.at == LineRef::Live(line))?;
        Some((row as u16, cursor.point.column.0 as u16, cursor.shape))
    }

    /// Whether the cursor blinks, as the program set it.
    fn cursor_blinks(&self) -> bool {
        !self.pager.finished() && self.term.cursor_style().blinking
    }

    /// Whether the program reports the mouse, as the live stream set it;
    /// without it the mouse is the view's, for scrolling back.
    fn mouse_tracking(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Whether the program wants motion without a button held.
    fn reports_motion(&self) -> bool {
        self.term.mode().contains(TermMode::MOUSE_MOTION)
    }

    /// Whether the program shows the alternate screen, which has no history
    /// to scroll.
    fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// The OSC 8 link of the cell at `col` on view line `row`.
    fn link_at(&self, col: usize, row: usize) -> Option<Hyperlink> {
        let lines = self.lines();
        let view = lines.get(row)?;
        if col >= view.term.columns() {
            return None;
        }
        view.term.grid()[view.line][Column(col)].hyperlink()
    }

    /// The cell at `col` on view line `row`, the last line when it is below
    /// them.
    fn point(&self, col: usize, row: usize) -> Option<select::Point> {
        let lines = self.lines();
        let last = lines.len().checked_sub(1)?;
        Some(select::Point {
            at: lines[row.min(last)].at,
            col,
        })
    }

    /// Starts a selection of `kind` at the cell at `col` on view line `row`.
    fn select_start(&self, col: usize, row: usize, kind: SelectKind) {
        let selection = self
            .point(col, row)
            .map(|at| Selection::new(kind, at, &self.pager, &self.term));
        *self.selection.borrow_mut() = selection;
    }

    /// Moves the selection's end to the cell at `col` on view line `row`.
    fn select_head(&self, col: usize, row: usize) {
        let Some(at) = self.point(col, row) else {
            return;
        };
        if let Some(selection) = self.selection.borrow_mut().as_mut() {
            selection.set_head(at, &self.pager, &self.term);
        }
    }

    /// The button that selected is up: a click without a drag selects
    /// nothing.
    fn select_finish(&self) {
        let mut selection = self.selection.borrow_mut();
        if selection.as_ref().is_some_and(Selection::is_click) {
            *selection = None;
        }
    }

    /// Ends quick select without a choice.
    fn quick_select_end(&self) -> bool {
        self.quick.borrow_mut().take().is_some()
    }

    fn prepare(&mut self, row_count: u64) -> kraxn::Result<()> {
        let hold = self.selection.get_mut().as_ref().and_then(Selection::pages);
        self.pager
            .prepare(self.dims.cols, self.dims.rows.into(), row_count, hold)
    }
}
