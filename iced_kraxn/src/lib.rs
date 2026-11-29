//! An iced view of a kraxn session: the live screen in an alacritty_terminal
//! `Term` without scrollback, history paged from a [`History`] (a `Reader`,
//! or rows asked of a server), and images drawn from kraxn's own image
//! records (`Target::NATIVE`). It also turns iced's
//! keyboard and mouse events into kraxn input, which the recorder encodes
//! for the PTY.

mod images;
mod input;
mod pager;
mod render;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use iced::widget::canvas;
use iced::{Element, Fill, Point};
use kraxn::{Dimensions, MouseButton, MouseEvent, MouseKind, Target, TerminalInfo};

pub use input::{button, key_event, modifiers};
pub use pager::{History, PAGE};

use images::Images;
use pager::Pager;

/// The live screen of a session and its history, drawn on a canvas.
pub struct Terminal<H: History> {
    term: Term<VoidListener>,
    parser: Processor,
    images: Images,
    pager: Pager<H>,
    info: TerminalInfo,
    dims: Dimensions,
    cache: canvas::Cache,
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
        }
    }

    /// Rebuilds the live screen from a restore (`dims` become the view's).
    pub fn restore(&mut self, bytes: &[u8], dims: Dimensions) {
        (self.term, self.parser, self.images) = restored(bytes, dims);
        self.dims = dims;
        self.pager.clear();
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
        self.cache.clear();
        Ok(())
    }

    /// Live bytes (`Output::shared`); `row_count` is the log's after them.
    pub fn feed(&mut self, shared: &[u8], row_count: u64) -> kraxn::Result<()> {
        self.images.feed(&mut self.term, &mut self.parser, shared);
        // A view scrolled back stays where it is; its last page may have
        // gained rows.
        self.prepare(row_count)?;
        self.cache.clear();
        Ok(())
    }

    /// The log's first history row: `clear` erased the rows before it. A
    /// view scrolled back returns to the live screen when it moves.
    pub fn set_history_start(&mut self, start: u64) {
        self.pager.set_start(start);
    }

    /// Lines up (negative: down) into history.
    pub fn scroll(&mut self, lines: i64, row_count: u64) -> kraxn::Result<()> {
        self.pager.scroll(lines, self.dims.cols, row_count)?;
        self.prepare(row_count)?;
        self.cache.clear();
        Ok(())
    }

    /// Row `row` of the log at the top.
    pub fn goto(&mut self, row: u64, row_count: u64) -> kraxn::Result<()> {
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
        self.term
            .resize(TermSize::new(dims.cols.into(), dims.rows.into()));
        self.dims = dims;
        // Pages are laid out for a width.
        self.pager.clear();
        self.prepare(row_count)?;
        self.cache.clear();
        Ok(())
    }

    pub fn dims(&self) -> Dimensions {
        self.dims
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

    pub fn view<'a, Message: 'a>(&'a self) -> Element<'a, Message> {
        canvas(render::Screen {
            lines: self
                .pager
                .view(&self.term, &self.images, self.dims.rows.into()),
            live: &self.term,
            info: &self.info,
            cache: &self.cache,
            overlay: render::Overlay { hover_links: true },
        })
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn prepare(&mut self, row_count: u64) -> kraxn::Result<()> {
        self.pager
            .prepare(self.dims.cols, self.dims.rows.into(), row_count)
    }
}
