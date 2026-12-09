//! The widget: one terminal surface drawn as one wgpu primitive, and what
//! the user does there as [`Action`]s.
//!
//! The widget reads a [`Terminal`] its host owns and changes nothing in it
//! but the selection and quick select, which are the view's own. Everything
//! else -- input for the program, scrolling, the size the pane wants, the
//! clipboard, links, the lease -- leaves as an [`Action`]. Rules this file
//! keeps:
//!
//! - Only a controlling pane sends input. A viewer may select, copy and
//!   scroll, all of which are local, and may ask for the lease with one
//!   explicit shortcut.
//! - A resize costs the program a `SIGWINCH` and a redraw, so it is asked
//!   for only when the grid or the cell in device pixels changes, and only
//!   after it stopped changing: dragging a split otherwise asks every frame.
//! - An idle terminal schedules nothing. The only timer is the cursor blink,
//!   and it only runs while the pane has the keyboard.

use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::term::cell::Hyperlink;
use iced::advanced::clipboard::Kind;
use iced::advanced::input_method::{self, InputMethod};
use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse;
use iced::advanced::renderer;
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget};
use iced::event::Event;
use iced::keyboard::{self, key::Named};
use iced::{Element, Font, Length, Point, Rectangle, Size, window};
use kraxn::{Dimensions, Input, MouseButton, MouseEvent, MouseKind, TerminalInfo};

use crate::geometry::{CellMetrics, cell_at, grid_size};
use crate::hints::Hint;
use crate::input::{self, AltSide, Chord, Platform};
use crate::pager::History;
use crate::pipeline::{Surface, TerminalPrimitive};
use crate::render::{self, Setup};
use crate::select::SelectKind;
use crate::style::{Catalog, Style, StyleFn};
use crate::{Terminal, font};

/// Text size without [`Screen::font_size`], in logical pixels.
const DEFAULT_FONT_SIZE: f32 = 14.0;
/// How long the grid has to hold still before a resize is asked for.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
/// Half a blink period.
const BLINK_INTERVAL: Duration = Duration::from_millis(500);
/// Presses on one cell this close in time count as one double or triple
/// click.
const MULTI_CLICK: Duration = Duration::from_millis(400);
/// Lines one wheel notch scrolls the view.
const WHEEL_LINES: f32 = 3.0;
/// Wheel reports one event sends a program at most: a kinetic wheel can
/// deliver a very large delta at once.
const MAX_WHEEL_REPORTS: f32 = 16.0;

/// What the user did. Everything that leaves the widget leaves as one of
/// these; the host owns the session, the clipboard and the terminal.
#[derive(Debug, Clone)]
pub enum Action {
    /// Input for the program, which the recorder encodes
    /// (`Recorder::encode_input`, or `Up::Input` over kraxn-weida). Only a
    /// controlling pane sends it. A host usually also calls
    /// [`Terminal::follow`] for a key press or a paste.
    Input(kraxn::Input),
    /// Lines up into history (negative: down), for [`Terminal::scroll`].
    Scroll(i64),
    /// The grid and the cell size in device pixels the pane wants, while it
    /// controls or sizes the terminal: [`Terminal::info`] with the new cell
    /// size. The host resizes the session (`Up::Size` over kraxn-weida) and
    /// calls [`Terminal::set_info`]; the session's dims come back to
    /// [`Terminal::resize`].
    Resize(Dimensions, TerminalInfo),
    /// The selected text or a quick select label's, for the clipboard.
    Copy(String),
    /// The user activated an OSC 8 link; nothing is opened here.
    OpenLink(String),
    /// A press landed in the pane while it did not have the keyboard.
    Focused(bool),
    /// The user asked for the lease.
    TakeControl,
    /// The user gave the lease up.
    ReleaseControl,
}

/// The widget that draws a [`Terminal`]: [`Terminal::view`].
pub struct Screen<'a, H: History, Message, Theme = iced::Theme>
where
    Theme: Catalog,
{
    terminal: &'a Terminal<H>,
    on_action: Option<Box<dyn Fn(Action) -> Message + 'a>>,
    font: Font,
    font_size: f32,
    /// Logical pixels between the grid and the left and right edges.
    padding: f32,
    /// Device pixels per logical pixel of the window this surface is drawn in.
    scale_factor: f32,
    focused: bool,
    controlling: bool,
    sizing: bool,
    /// Keys the host keeps even while this pane has the keyboard.
    reserved: Option<fn(&keyboard::Key, keyboard::Modifiers) -> bool>,
    class: Theme::Class<'a>,
}

impl<'a, H: History, Message, Theme: Catalog> Screen<'a, H, Message, Theme> {
    pub(crate) fn new(terminal: &'a Terminal<H>) -> Self {
        Screen {
            terminal,
            on_action: None,
            font: Font::MONOSPACE,
            font_size: DEFAULT_FONT_SIZE,
            padding: 0.0,
            scale_factor: 1.0,
            focused: false,
            controlling: false,
            sizing: false,
            reserved: None,
            class: Theme::default(),
        }
    }

    /// Where actions go; without it the pane only draws.
    pub fn on_action(mut self, f: impl Fn(Action) -> Message + 'a) -> Self {
        self.on_action = Some(Box::new(f));
        self
    }

    /// The font cells are drawn in, the host's: the crate ships none. A
    /// family with no face loaded draws in `Font::MONOSPACE`, the default.
    pub fn font(mut self, font: Font) -> Self {
        self.font = font;
        self
    }

    pub fn font_size(mut self, font_size: f32) -> Self {
        self.font_size = font_size;
        self
    }

    /// Keeps the grid `padding` logical pixels off the left and right edges.
    /// The strips show the terminal's background; the grid gets what is left.
    pub fn padding(mut self, padding: f32) -> Self {
        self.padding = if padding.is_finite() {
            padding.max(0.0)
        } else {
            0.0
        };
        self
    }

    /// The scale factor of the window this surface is drawn in. Cells are
    /// drawn in whole device pixels; the grid is counted, and the pointer
    /// mapped, with the cell rounded at this scale, so a wrong value shows as
    /// columns drawn past the edge or clicks landing a few columns off.
    pub fn scale_factor(mut self, scale_factor: f32) -> Self {
        self.scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        self
    }

    /// Whether this pane has the keyboard. The host tracks focus, not the
    /// widget: a terminal must not take it from a command palette.
    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    /// Whether this pane holds the lease. Only then do keys, mouse reports,
    /// pastes and resizes leave it (resizes also with [`Screen::sizing`]).
    pub fn controlling(mut self, controlling: bool) -> Self {
        self.controlling = controlling;
        self
    }

    /// Whether this pane sizes the terminal without controlling it: a log
    /// nobody types into follows the pane it is shown in, a viewer of a live
    /// session leaves its size to the controller.
    pub fn sizing(mut self, sizing: bool) -> Self {
        self.sizing = sizing;
        self
    }

    /// Keys that stay the host's while this pane has the keyboard: they
    /// neither reach the program nor are captured, so a shortcut such as the
    /// command palette's works from inside a shell too.
    pub fn reserved(mut self, reserved: fn(&keyboard::Key, keyboard::Modifiers) -> bool) -> Self {
        self.reserved = Some(reserved);
        self
    }

    /// The style as a function of the theme.
    pub fn style(mut self, style: impl Fn(&Theme) -> Style + 'a) -> Self
    where
        Theme::Class<'a>: From<StyleFn<'a, Theme>>,
    {
        self.class = (Box::new(style) as StyleFn<'a, Theme>).into();
        self
    }

    /// The style class of this surface.
    pub fn class(mut self, class: impl Into<Theme::Class<'a>>) -> Self {
        self.class = class.into();
        self
    }
}

/// The grid a pane wants and its cell in device pixels.
type Wanted = (Dimensions, (u16, u16));

/// Everything the widget remembers between events.
struct State {
    /// The GPU state of this surface is kept under its id.
    surface: Surface,
    /// The size asked for and not seen applied yet, so it is asked for once
    /// while the answer is on its way.
    sent: Option<Wanted>,
    /// A size waiting out the debounce.
    pending: Option<(Wanted, Instant)>,
    modifiers: keyboard::Modifiers,
    alt: AltSide,
    /// Keys whose press went to the program, so that exactly those get a
    /// release: not a chord's, not a scroll's, not one pressed before this
    /// pane had the keyboard.
    keys_down: Vec<keyboard::key::Physical>,
    /// The button whose press went to the program.
    held: Option<MouseButton>,
    /// The cell of the last motion reported.
    reported: Option<(u16, u16)>,
    /// A press opened a link: its release is the user's.
    opened: bool,
    /// The left button is selecting text.
    selecting: bool,
    /// The last selecting press: when, where, and how many in a row.
    last_click: Option<(Instant, (u16, u16), u8)>,
    /// The OSC 8 link under the pointer.
    hovered: Option<Hyperlink>,
    /// Wheel notches or lines not sent yet.
    wheel: f32,
    blink_on: bool,
    blink_at: Option<Instant>,
    /// What the input method composes.
    preedit: Option<String>,
}

impl State {
    fn new() -> State {
        State {
            surface: Surface::new(),
            sent: None,
            pending: None,
            modifiers: keyboard::Modifiers::empty(),
            alt: AltSide::default(),
            keys_down: Vec::new(),
            held: None,
            reported: None,
            opened: false,
            selecting: false,
            last_click: None,
            hovered: None,
            wheel: 0.0,
            blink_on: true,
            blink_at: None,
            preedit: None,
        }
    }
}

impl<H, Message, Theme, Renderer> Widget<Message, Theme, Renderer> for Screen<'_, H, Message, Theme>
where
    H: History,
    Theme: Catalog,
    Renderer: iced_wgpu::primitive::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::new())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Fill,
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, Length::Fill, Length::Fill)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let content = self.content(bounds);
        let style = theme.style(&self.class);
        let (font, metrics) = self.metrics();
        let preedit = state
            .preedit
            .as_deref()
            .filter(|text| !text.is_empty() && self.focused);
        let frame = render::frame(
            self.terminal,
            &Setup {
                font,
                font_size: self.font_size,
                metrics,
                style: &style,
                hovered: state.hovered.as_ref(),
                preedit,
                cursor: state.blink_on.then_some(self.focused),
            },
        );
        if content != bounds {
            // Quads render before primitives within a layer, so this only
            // shows in the padding the primitive leaves uncovered.
            let [r, g, b] = frame.palette.background;
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    ..renderer::Quad::default()
                },
                iced::Color::from_rgb8(r, g, b),
            );
        }
        renderer.draw_primitive(
            content,
            TerminalPrimitive {
                id: state.surface.id(),
                frame: Arc::new(frame),
            },
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if !cursor.is_over(layout.bounds()) {
            return mouse::Interaction::None;
        }
        let state = tree.state.downcast_ref::<State>();
        if state.hovered.is_some() && link_modifier(state.modifiers) {
            mouse::Interaction::Pointer
        } else if self.reports(state) {
            mouse::Interaction::Idle
        } else {
            mouse::Interaction::Text
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        match event {
            Event::Keyboard(event) => self.on_keyboard(state, event, clipboard, shell),
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                if let Some(at) = self.local(cursor, bounds) {
                    self.on_press(state, *button, at, clipboard, shell);
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(button)) => {
                self.on_release(state, *button, cursor, bounds, clipboard, shell);
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                self.on_move(state, cursor, bounds, shell);
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                if let Some(at) = self.local(cursor, bounds) {
                    self.on_wheel(state, *delta, at, shell);
                }
            }
            Event::InputMethod(input_method::Event::Preedit(content, _)) => {
                if self.focused {
                    state.preedit = Some(content.clone());
                    shell.request_redraw();
                }
            }
            Event::InputMethod(input_method::Event::Commit(text)) => {
                if self.focused {
                    state.preedit = None;
                    if self.controlling
                        && let Some(key) = input::typed(text)
                    {
                        self.publish(shell, Action::Input(Input::Key(key)));
                    }
                    shell.request_redraw();
                }
            }
            Event::InputMethod(input_method::Event::Closed) => {
                if state.preedit.take().is_some() {
                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                self.on_redraw(state, *now, bounds, shell);
            }
            _ => {}
        }
    }
}

impl<H: History, Message, Theme: Catalog> Screen<'_, H, Message, Theme> {
    fn publish(&self, shell: &mut Shell<'_, Message>, action: Action) {
        if let Some(on_action) = &self.on_action {
            shell.publish(on_action(action));
        }
    }

    /// The font cells are drawn in, and the cell as the pipeline draws it.
    fn metrics(&self) -> (Font, CellMetrics) {
        let (font, metrics) = font::measure(self.font, self.font_size);
        (font, metrics.snapped(self.scale_factor))
    }

    /// The part of `bounds` the grid occupies: `bounds` less the padding,
    /// which never takes more than the whole width.
    fn content(&self, bounds: Rectangle) -> Rectangle {
        let inset = self.padding.min(bounds.width / 2.0);
        Rectangle {
            x: bounds.x + inset,
            width: bounds.width - 2.0 * inset,
            ..bounds
        }
    }

    /// The pointer relative to the grid's top left, while it is over the
    /// widget.
    fn local(&self, cursor: mouse::Cursor, bounds: Rectangle) -> Option<Point> {
        cursor
            .position_in(bounds)
            .and(self.relative(cursor, bounds))
    }

    /// The pointer relative to the grid's top left, wherever it is: a drag
    /// goes on outside the widget.
    fn relative(&self, cursor: mouse::Cursor, bounds: Rectangle) -> Option<Point> {
        let content = self.content(bounds);
        cursor
            .position()
            .map(|p| Point::new(p.x - content.x, p.y - content.y))
    }

    /// The cell at `at`, clamped into the terminal's grid.
    fn cell(&self, at: Point) -> (u16, u16) {
        let (_, metrics) = self.metrics();
        cell_at(at, metrics, self.terminal.dims())
    }

    /// Whether the mouse goes to the program: it reports the mouse, this
    /// pane controls it, and Shift does not take the mouse back.
    fn reports(&self, state: &State) -> bool {
        self.controlling && !state.modifiers.shift() && self.terminal.mouse_tracking()
    }

    /// Reports a mouse event at `at` to the program.
    fn report(
        &self,
        state: &State,
        kind: MouseKind,
        button: Option<MouseButton>,
        at: Point,
        shell: &mut Shell<'_, Message>,
    ) {
        let cell = self.cell(at);
        let pixel = |v: f32| (v.max(0.0) * self.scale_factor) as u32;
        let modifiers = input::modifiers(state.modifiers);
        let event = MouseEvent::new(kind, button, cell, (pixel(at.x), pixel(at.y)), modifiers);
        self.publish(shell, Action::Input(Input::Mouse(event)));
    }

    // ------------------------------------------------------------ keys ---

    fn on_keyboard(
        &self,
        state: &mut State,
        event: &keyboard::Event,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        match event {
            keyboard::Event::ModifiersChanged(modifiers) => {
                state.modifiers = *modifiers;
                // A release that never arrived, because the window lost focus
                // while Alt was down, must not leave a side stuck.
                if !modifiers.alt() {
                    state.alt = AltSide::default();
                }
            }
            keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                modifiers,
                ..
            } => {
                state.modifiers = *modifiers;
                if let keyboard::Key::Named(Named::Alt) = modified_key {
                    state.alt.set(*location, true);
                }
                // The key the host's shortcut matches: the one before
                // modifiers were applied.
                let reserved = self
                    .reserved
                    .is_some_and(|reserved| reserved(key, *modifiers));
                if self.focused && !reserved && self.on_key(state, event, clipboard, shell) {
                    // A repeat keeps its entry.
                    if !state.keys_down.contains(physical_key) {
                        state.keys_down.push(*physical_key);
                    }
                }
            }
            keyboard::Event::KeyReleased {
                key,
                physical_key,
                location,
                ..
            } => {
                if let keyboard::Key::Named(Named::Alt) = key {
                    state.alt.set(*location, false);
                }
                let Some(index) = state.keys_down.iter().position(|k| k == physical_key) else {
                    return;
                };
                state.keys_down.swap_remove(index);
                // A pane that lost the keyboard or the lease in between drops
                // the release.
                if self.focused
                    && self.controlling
                    && let Some(release) = input::key_event(event)
                {
                    self.publish(shell, Action::Input(Input::Key(release)));
                    shell.capture_event();
                }
            }
        }
    }

    /// A key press while the pane has the keyboard. Whether it went to the
    /// program, whose release is then owed.
    fn on_key(
        &self,
        state: &mut State,
        event: &keyboard::Event,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) -> bool {
        let keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            modifiers,
            ..
        } = event
        else {
            return false;
        };
        if self.terminal.quick_selecting() {
            match self.terminal.quick_select_key(modified_key) {
                Hint::Copy(text) => self.publish(shell, Action::Copy(text)),
                Hint::Paste(text) if self.controlling => {
                    self.publish(shell, Action::Input(Input::Paste(text)));
                }
                _ => {}
            }
            shell.capture_event();
            shell.request_redraw();
            return false;
        }
        // The host's own shortcuts must not fire while a shell has the
        // keyboard, so every key a focused terminal understands is captured;
        // `reserved` keys stay the host's.
        if let Some(chord) = input::chord(key, *physical_key, *modifiers, Platform::CURRENT)
            && let Some(action) = self.chord(chord, clipboard)
        {
            self.publish(shell, action);
            shell.capture_event();
            shell.request_redraw();
            return false;
        }
        // Command belongs to the application on macOS and never reaches the
        // program.
        if Platform::CURRENT == Platform::Mac && modifiers.logo() {
            return false;
        }
        if modifiers.shift() {
            let page = i64::from(self.terminal.dims().rows);
            let lines = match key {
                keyboard::Key::Named(Named::PageUp) => Some(page),
                keyboard::Key::Named(Named::PageDown) => Some(-page),
                _ => None,
            };
            if let Some(lines) = lines {
                self.publish(shell, Action::Scroll(lines));
                shell.capture_event();
                return false;
            }
        }
        // A viewer's keys are dropped, neither queued nor sent.
        if !self.controlling {
            shell.capture_event();
            return false;
        }
        let Some(press) = input::press(event, state.alt, Platform::CURRENT) else {
            return false;
        };
        self.publish(shell, Action::Input(Input::Key(press)));
        shell.capture_event();
        true
    }

    /// What a widget shortcut does; `None` leaves the key to the program.
    fn chord(&self, chord: Chord, clipboard: &mut dyn Clipboard) -> Option<Action> {
        match chord {
            Chord::Copy => self.terminal.selection_text().map(Action::Copy),
            Chord::Paste => {
                if !self.controlling {
                    return None;
                }
                let text = clipboard.read(Kind::Standard)?;
                (!text.is_empty()).then_some(Action::Input(Input::Paste(text)))
            }
            Chord::TakeControl => Some(Action::TakeControl),
            Chord::Release => Some(Action::ReleaseControl),
        }
    }

    // ----------------------------------------------------------- mouse ---

    fn on_press(
        &self,
        state: &mut State,
        button: mouse::Button,
        at: Point,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        if !self.focused {
            self.publish(shell, Action::Focused(true));
        }
        if self.terminal.quick_select_end() {
            shell.request_redraw();
        }
        let (col, row) = self.cell(at);
        let modifiers = state.modifiers;

        // A link-modifier click on a link is the user's, not the program's,
        // even while the program reads the mouse. It is only reported:
        // nothing here opens anything.
        if button == mouse::Button::Left
            && link_modifier(modifiers)
            && !modifiers.shift()
            && let Some(link) = self.terminal.link_at(col.into(), row.into())
        {
            state.opened = true;
            self.publish(shell, Action::OpenLink(link.uri().to_owned()));
            shell.capture_event();
            return;
        }

        if self.reports(state) {
            if let Some(button) = input::button(button) {
                state.held = Some(button);
                state.reported = Some((col, row));
                self.report(state, MouseKind::Press, Some(button), at, shell);
            }
            shell.capture_event();
            return;
        }

        match button {
            mouse::Button::Left => {
                let now = Instant::now();
                let clicks = match state.last_click {
                    Some((when, cell, count))
                        if cell == (col, row) && now.duration_since(when) < MULTI_CLICK =>
                    {
                        count % 3 + 1
                    }
                    _ => 1,
                };
                state.last_click = Some((now, (col, row), clicks));
                let kind = match clicks {
                    _ if modifiers.alt() => SelectKind::Block,
                    2 => SelectKind::Word,
                    3 => SelectKind::Line,
                    _ => SelectKind::Simple,
                };
                self.terminal.select_start(col.into(), row.into(), kind);
                state.selecting = true;
                shell.capture_event();
                shell.request_redraw();
            }
            // The middle button pastes the primary selection.
            mouse::Button::Middle => {
                if self.controlling
                    && let Some(text) = clipboard.read(Kind::Primary)
                    && !text.is_empty()
                {
                    self.publish(shell, Action::Input(Input::Paste(text)));
                }
                shell.capture_event();
            }
            _ => {}
        }
    }

    fn on_move(
        &self,
        state: &mut State,
        cursor: mouse::Cursor,
        bounds: Rectangle,
        shell: &mut Shell<'_, Message>,
    ) {
        let over = self.local(cursor, bounds);
        let Some(at) = self.relative(cursor, bounds) else {
            return;
        };
        let (col, row) = self.cell(at);

        let hovered = over
            .filter(|_| !self.terminal.quick_selecting())
            .and_then(|_| self.terminal.link_at(col.into(), row.into()));
        if hovered != state.hovered {
            state.hovered = hovered;
            shell.request_redraw();
        }

        if state.selecting {
            // Dragged above or below the pane, the view scrolls a line.
            let (_, metrics) = self.metrics();
            let height = f32::from(self.terminal.dims().rows) * metrics.height;
            if at.y < 0.0 {
                self.publish(shell, Action::Scroll(1));
            } else if at.y >= height {
                self.publish(shell, Action::Scroll(-1));
            }
            self.terminal.select_head(col.into(), row.into());
            shell.request_redraw();
            return;
        }

        let wanted = state.held.is_some() || (over.is_some() && self.terminal.reports_motion());
        if self.reports(state) && wanted && state.reported != Some((col, row)) {
            state.reported = Some((col, row));
            self.report(state, MouseKind::Motion, state.held, at, shell);
        }
    }

    fn on_release(
        &self,
        state: &mut State,
        button: mouse::Button,
        cursor: mouse::Cursor,
        bounds: Rectangle,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let held = state.held.take();
        if std::mem::take(&mut state.opened) {
            return;
        }
        if button == mouse::Button::Left && std::mem::take(&mut state.selecting) {
            self.terminal.select_finish();
            if let Some(text) = self.terminal.selection_text() {
                clipboard.write(Kind::Primary, text);
            }
            shell.request_redraw();
            return;
        }
        // The program saw the press, so it gets the release, wherever it is.
        if held.is_some()
            && self.controlling
            && let Some(at) = self.relative(cursor, bounds)
        {
            self.report(state, MouseKind::Release, input::button(button), at, shell);
        }
    }

    fn on_wheel(
        &self,
        state: &mut State,
        delta: mouse::ScrollDelta,
        at: Point,
        shell: &mut Shell<'_, Message>,
    ) {
        let (_, metrics) = self.metrics();
        let (notches, lines) = match delta {
            mouse::ScrollDelta::Lines { y, .. } => (y, y * WHEEL_LINES),
            mouse::ScrollDelta::Pixels { y, .. } => {
                let lines = y / metrics.height.max(1.0);
                (lines, lines)
            }
        };
        if !lines.is_finite() || lines == 0.0 {
            return;
        }
        shell.capture_event();
        // The alternate screen has no history to scroll: a wheel there goes
        // to the program like a reported one, and the recorder turns it into
        // cursor keys when the program does not read the mouse (xterm's
        // alternate scroll), which is how `less` and `man` scroll.
        let terminal = self.terminal;
        if self.controlling
            && !state.modifiers.shift()
            && (terminal.mouse_tracking() || terminal.alt_screen())
        {
            state.wheel += notches;
            let whole = state.wheel.trunc();
            state.wheel -= whole;
            let button = if whole > 0.0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            for _ in 0..whole.abs().min(MAX_WHEEL_REPORTS) as u32 {
                self.report(state, MouseKind::Press, Some(button), at, shell);
            }
            return;
        }
        state.wheel += lines;
        let whole = state.wheel.trunc();
        state.wheel -= whole;
        if whole != 0.0 {
            self.publish(shell, Action::Scroll(whole as i64));
        }
    }

    // ----------------------------------------------------------- frame ---

    fn on_redraw(
        &self,
        state: &mut State,
        now: Instant,
        bounds: Rectangle,
        shell: &mut Shell<'_, Message>,
    ) {
        self.resize(state, now, bounds, shell);
        self.blink(state, now, shell);

        if self.focused && self.controlling {
            let (_, metrics) = self.metrics();
            let content = self.content(bounds);
            let (col, row) = self
                .terminal
                .cursor(&self.terminal.lines())
                .map_or((0, 0), |(row, col, _)| (col, row));
            let cursor = Rectangle {
                x: content.x + f32::from(col) * metrics.width,
                y: content.y + f32::from(row) * metrics.height,
                width: metrics.width,
                height: metrics.height,
            };
            shell.request_input_method(&InputMethod::Enabled {
                cursor,
                purpose: input_method::Purpose::Terminal,
                preedit: state.preedit.as_ref().map(|content| input_method::Preedit {
                    content: content.clone(),
                    selection: None,
                    text_size: Some(self.font_size.into()),
                }),
            });
        }
    }

    /// Asks for a resize once the grid stopped moving. A drag over a split
    /// changes the pane every frame; the program only wants the answer. The
    /// size is the grid and the cell in device pixels, so a scale or font
    /// change that keeps the grid still tells the recorder how large images
    /// are to be placed.
    ///
    /// Whether one is owed is decided against the terminal's size and info,
    /// not against what this widget remembers asking: iced keeps widget state
    /// by position in the tree, so a pane that moves can inherit the memory
    /// of another terminal and would otherwise never ask.
    fn resize(
        &self,
        state: &mut State,
        now: Instant,
        bounds: Rectangle,
        shell: &mut Shell<'_, Message>,
    ) {
        if !self.controlling && !self.sizing {
            state.pending = None;
            return;
        }
        let (_, metrics) = self.metrics();
        let wanted = (
            grid_size(self.content(bounds).size(), metrics),
            metrics.device_pixels(self.scale_factor),
        );
        let info = self.terminal.info();
        let current = (self.terminal.dims(), (info.cell_width, info.cell_height));
        if wanted == current {
            state.sent = None;
            state.pending = None;
            return;
        }
        // Asked for and not answered yet.
        if state.sent == Some(wanted) {
            state.pending = None;
            return;
        }
        match state.pending {
            Some((pending, at)) if pending == wanted => {
                if now >= at {
                    state.sent = Some(wanted);
                    state.pending = None;
                    let (dims, (cell_width, cell_height)) = wanted;
                    let mut info = info.clone();
                    info.cell_width = cell_width;
                    info.cell_height = cell_height;
                    self.publish(shell, Action::Resize(dims, info));
                } else {
                    shell.request_redraw_at(window::RedrawRequest::At(at));
                }
            }
            _ => {
                let at = now + RESIZE_DEBOUNCE;
                state.pending = Some((wanted, at));
                shell.request_redraw_at(window::RedrawRequest::At(at));
            }
        }
    }

    /// The only animation in the widget, and only while this pane has the
    /// keyboard and the program asked for a blinking cursor.
    fn blink(&self, state: &mut State, now: Instant, shell: &mut Shell<'_, Message>) {
        if !self.focused || !self.terminal.cursor_blinks() {
            state.blink_on = true;
            state.blink_at = None;
            return;
        }
        match state.blink_at {
            Some(at) if now >= at => {
                state.blink_on = !state.blink_on;
                let next = now + BLINK_INTERVAL;
                state.blink_at = Some(next);
                shell.request_redraw();
                shell.request_redraw_at(window::RedrawRequest::At(next));
            }
            Some(at) => shell.request_redraw_at(window::RedrawRequest::At(at)),
            None => {
                let next = now + BLINK_INTERVAL;
                state.blink_at = Some(next);
                shell.request_redraw_at(window::RedrawRequest::At(next));
            }
        }
    }
}

/// The modifier that opens a link with a click: Cmd on macOS, Ctrl
/// elsewhere.
fn link_modifier(modifiers: keyboard::Modifiers) -> bool {
    if Platform::CURRENT == Platform::Mac {
        modifiers.logo()
    } else {
        modifiers.control()
    }
}

impl<'a, H, Message, Theme, Renderer> From<Screen<'a, H, Message, Theme>>
    for Element<'a, Message, Theme, Renderer>
where
    H: History + 'a,
    Message: 'a,
    Theme: Catalog + 'a,
    Renderer: iced_wgpu::primitive::Renderer + 'a,
{
    fn from(screen: Screen<'a, H, Message, Theme>) -> Self {
        Element::new(screen)
    }
}
