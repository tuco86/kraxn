//! An iced view of a kraxn session: the live screen in an alacritty_terminal
//! `Term` without scrollback, history paged from a [`History`] (a `Reader`,
//! or rows asked of a server), and images drawn from kraxn's own image
//! records (`Target::NATIVE`). It also turns iced's
//! keyboard and mouse events into kraxn input, which the recorder encodes
//! for the PTY, selects text with the mouse and labels what may be worth
//! copying (quick select). A program's OSC 9;4 progress shows as a bar.

mod hints;
mod images;
mod input;
mod pager;
mod progress;
mod render;
mod select;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use iced::widget::canvas;
use iced::{Element, Fill, Point};
use kraxn::{Dimensions, MouseButton, MouseEvent, MouseKind, Target, TerminalInfo};

pub use hints::Hint;
pub use input::{button, key_event, modifiers};
pub use pager::{History, PAGE};
pub use progress::Progress;
pub use select::SelectKind;

use hints::Hints;
use images::Images;
use pager::Pager;
use select::Selection;

/// The live screen of a session and its history, drawn on a canvas.
pub struct Terminal<H: History> {
    term: Term<VoidListener>,
    parser: Processor,
    images: Images,
    pager: Pager<H>,
    info: TerminalInfo,
    dims: Dimensions,
    cache: canvas::Cache,
    /// Survives scrolling; a change of the live lines it covers, a restore,
    /// a resize or a moved history start clear it.
    selection: Option<Selection>,
    /// Quick select's labels. While they are shown the screen stays as it
    /// was: output updates the Terms, not what is drawn.
    hints: Option<Hints>,
    /// The last OSC 9;4 in the live bytes since the restore.
    progress: Option<Progress>,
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
    /// comes from `history` for `target`.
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
            pager: Pager::new(history, target),
            info,
            dims,
            cache: canvas::Cache::new(),
            selection: None,
            hints: None,
            progress: None,
        }
    }

    /// Rebuilds the live screen from a restore (`dims` become the view's).
    pub fn restore(&mut self, bytes: &[u8], dims: Dimensions) {
        self.hints = None;
        (self.term, self.parser, self.images) = restored(bytes, dims);
        self.dims = dims;
        self.pager.clear();
        self.selection = None;
        self.progress = None;
        self.cache.clear();
    }

    pub fn history(&mut self) -> &mut H {
        self.pager.history()
    }

    /// Pages arrived from the history: a scroll or jump waiting for them
    /// happens now.
    pub fn refresh(&mut self, row_count: u64) -> kraxn::Result<()> {
        self.pager.retry(self.dims.cols, row_count)?;
        self.prepare(row_count)?;
        self.redraw();
        Ok(())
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
        self.redraw();
        if self
            .selection
            .as_ref()
            .is_some_and(|s| s.live_changed(&self.term))
        {
            self.selection = None;
        }
        Ok(())
    }

    /// The log's first history row: `clear` erased the rows before it. A
    /// view scrolled back returns to the live screen when it moves.
    pub fn set_history_start(&mut self, start: u64) {
        if self.pager.set_start(start) {
            self.selection = None;
        }
    }

    /// Lines up (negative: down) into history.
    pub fn scroll(&mut self, lines: i64, row_count: u64) -> kraxn::Result<()> {
        self.hints = None;
        self.pager.scroll(lines, self.dims.cols, row_count)?;
        self.prepare(row_count)?;
        self.cache.clear();
        Ok(())
    }

    /// Row `row` of the log at the top.
    pub fn goto(&mut self, row: u64, row_count: u64) -> kraxn::Result<()> {
        self.hints = None;
        self.pager.goto(row, self.dims.cols, row_count)?;
        self.prepare(row_count)?;
        self.cache.clear();
        Ok(())
    }

    /// Back to the live screen.
    pub fn follow(&mut self) {
        self.pager.follow();
        self.cache.clear();
    }

    pub fn resize(&mut self, dims: Dimensions, row_count: u64) -> kraxn::Result<()> {
        self.hints = None;
        self.term
            .resize(TermSize::new(dims.cols.into(), dims.rows.into()));
        self.dims = dims;
        // Pages are laid out for a width.
        self.pager.clear();
        self.selection = None;
        self.prepare(row_count)?;
        self.cache.clear();
        Ok(())
    }

    pub fn dims(&self) -> Dimensions {
        self.dims
    }

    /// The program's progress, as its last OSC 9;4 set it.
    pub fn progress(&self) -> Option<Progress> {
        self.progress
    }

    /// Labels what the view shows that may be worth copying; false when
    /// there is nothing.
    pub fn quick_select(&mut self) -> bool {
        let lines = self
            .pager
            .view(&self.term, &self.images, self.dims.rows.into());
        self.hints = Hints::new(&lines);
        self.hints.is_some()
    }

    pub fn quick_selecting(&self) -> bool {
        self.hints.is_some()
    }

    /// A key pressed in quick select; anything but [`Hint::Pending`] ends
    /// it.
    pub fn quick_select_key(&mut self, key: &iced::keyboard::Key) -> Hint {
        let Some(hints) = &mut self.hints else {
            return Hint::Cancelled;
        };
        let hint = hints.key(key);
        if hint != Hint::Pending {
            self.hints = None;
            self.cache.clear();
        }
        hint
    }

    /// Drops the drawn cells, unless quick select holds them.
    fn redraw(&mut self) {
        if self.hints.is_none() {
            self.cache.clear();
        }
    }

    /// Whether the program reports the mouse, as the live stream set it;
    /// without it the mouse is the view's, for scrolling back.
    pub fn mouse_tracking(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// A mouse event at `position`, relative to the view's top left.
    pub fn mouse_event(
        &self,
        kind: MouseKind,
        button: Option<MouseButton>,
        position: Point,
        modifiers: kraxn::Modifiers,
    ) -> MouseEvent {
        let (x, y) = (position.x.max(0.0) as u32, position.y.max(0.0) as u32);
        MouseEvent::new(kind, button, self.cell(position), (x, y), modifiers)
    }

    /// The URI of the OSC 8 link at `position`, relative to the view's top
    /// left.
    pub fn hyperlink_at(&self, position: Point) -> Option<String> {
        let (col, row) = self.cell(position);
        let lines = self
            .pager
            .view(&self.term, &self.images, self.dims.rows.into());
        let view = lines.get(usize::from(row))?;
        let cell = &view.term.grid()[view.line][Column(usize::from(col))];
        cell.hyperlink().map(|link| link.uri().to_owned())
    }

    /// Starts a selection of `kind` at the cell at `position`, relative to
    /// the view's top left.
    pub fn select_start(&mut self, position: Point, kind: SelectKind) {
        let at = self.point(position);
        self.selection = Some(Selection::new(kind, at, &self.pager, &self.term));
    }

    /// Moves the selection's end to the cell at `position`; above or below
    /// the view it scrolls a line first.
    pub fn select_drag(&mut self, position: Point, row_count: u64) -> kraxn::Result<()> {
        if self.selection.is_none() {
            return Ok(());
        }
        let height = f32::from(self.dims.rows) * f32::from(self.info.cell_height);
        if position.y < 0.0 {
            self.scroll(1, row_count)?;
        } else if position.y >= height {
            self.scroll(-1, row_count)?;
        }
        let at = self.point(position);
        if let Some(selection) = &mut self.selection {
            selection.set_head(at, &self.pager, &self.term);
        }
        Ok(())
    }

    /// The button that selected is up: a click without a drag selects
    /// nothing.
    pub fn select_finish(&mut self) {
        if self.selection.as_ref().is_some_and(Selection::is_click) {
            self.selection = None;
        }
    }

    pub fn select_clear(&mut self) {
        self.selection = None;
    }

    pub fn selection_text(&self) -> Option<String> {
        self.selection.as_ref()?.text(&self.pager, &self.term)
    }

    /// Column and row of the cell at `position`, clamped into the view.
    fn cell(&self, position: Point) -> (u16, u16) {
        let (x, y) = (position.x.max(0.0) as u32, position.y.max(0.0) as u32);
        let cell = |pixels: u32, size: u16, count: u16| {
            (pixels / u32::from(size.max(1))).min(u32::from(count.saturating_sub(1))) as u16
        };
        (
            cell(x, self.info.cell_width, self.dims.cols),
            cell(y, self.info.cell_height, self.dims.rows),
        )
    }

    /// The cell at `position`, clamped into the view, by the line that
    /// holds it.
    fn point(&self, position: Point) -> select::Point {
        let (col, row) = self.cell(position);
        let lines = self
            .pager
            .view(&self.term, &self.images, self.dims.rows.into());
        select::Point {
            at: lines[usize::from(row)].at,
            col: usize::from(col),
        }
    }

    pub fn view<'a, Message: 'a>(&'a self) -> Element<'a, Message> {
        let lines = self
            .pager
            .view(&self.term, &self.images, self.dims.rows.into());
        let selection = match &self.selection {
            Some(selection) => lines
                .iter()
                .enumerate()
                .filter_map(|(y, line)| {
                    let (first, last) = selection.columns(line.at, line.term.columns())?;
                    Some((y, first, last))
                })
                .collect(),
            None => Vec::new(),
        };
        canvas(render::Screen {
            lines,
            live: &self.term,
            info: &self.info,
            cache: &self.cache,
            overlay: render::Overlay {
                hover_links: self.hints.is_none(),
                selection,
                hints: self.hints.as_ref(),
                progress: self.progress,
            },
        })
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn prepare(&mut self, row_count: u64) -> kraxn::Result<()> {
        let hold = self.selection.as_ref().and_then(Selection::pages);
        self.pager
            .prepare(self.dims.cols, self.dims.rows.into(), row_count, hold)
    }
}
