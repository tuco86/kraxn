//! The window's mouse as kraxn input, as scrolling back, selecting text, or
//! opening links.

use std::time::{Duration, Instant};

use iced::{Point, keyboard, mouse};
use iced_kraxn::{History, SelectKind, Terminal};
use kraxn::{Input, MouseButton, MouseKind};

use crate::shell::CELL_HEIGHT;

/// Presses this close in time and space count as one double or triple click.
const CLICK_TIME: Duration = Duration::from_millis(400);
const CLICK_DISTANCE: f32 = 4.0;

/// What the mouse did.
pub enum Mouse {
    /// Events for the program, which reports the mouse.
    Input(Vec<Input>),
    /// An OSC 8 link to open.
    Open(String),
    /// A selection was made: its text, for the primary selection.
    Selected(String),
    /// The middle button pastes the primary selection.
    PastePrimary,
    None,
}

/// The pointer's state across events.
#[derive(Default)]
pub struct Pointer {
    pub modifiers: keyboard::Modifiers,
    position: Point,
    held: Option<MouseButton>,
    /// A press opened a link: its release is not the program's.
    opened: bool,
    /// The left button is selecting text.
    dragging: bool,
    /// The last selecting press, and how many presses in a row it ends.
    last_click: Option<(Instant, Point)>,
    clicks: u8,
    /// Wheel accumulator, in lines.
    scroll: f32,
}

impl Pointer {
    /// Handles `event` on `view`, whose log holds `row_count` rows: the
    /// view scrolls and selects itself.
    pub fn mouse<H: History>(
        &mut self,
        view: &mut Terminal<H>,
        event: mouse::Event,
        row_count: u64,
    ) -> kraxn::Result<Mouse> {
        let tracking = view.mouse_tracking();
        // Shift takes the mouse back from a program that reports it.
        let selecting = !tracking || self.modifiers.shift();
        let mods = iced_kraxn::modifiers(self.modifiers);
        let (kind, button) = match event {
            mouse::Event::CursorMoved { position } => {
                self.position = position;
                if self.dragging {
                    view.select_drag(position, row_count)?;
                    return Ok(Mouse::None);
                }
                (MouseKind::Motion, self.held)
            }
            mouse::Event::ButtonPressed(b) => {
                if b == mouse::Button::Left
                    && self.link_modifier()
                    && !self.modifiers.shift()
                    && let Some(uri) = view.hyperlink_at(self.position)
                {
                    self.opened = true;
                    return Ok(Mouse::Open(uri));
                }
                if b == mouse::Button::Left && selecting {
                    let kind = match self.click() {
                        _ if self.modifiers.alt() => SelectKind::Block,
                        1 => SelectKind::Simple,
                        2 => SelectKind::Word,
                        _ => SelectKind::Line,
                    };
                    view.select_start(self.position, kind);
                    self.dragging = true;
                    return Ok(Mouse::None);
                }
                if b == mouse::Button::Middle && selecting {
                    return Ok(Mouse::PastePrimary);
                }
                self.held = iced_kraxn::button(b);
                (MouseKind::Press, self.held)
            }
            mouse::Event::ButtonReleased(b) => {
                self.held = None;
                if std::mem::take(&mut self.opened) {
                    return Ok(Mouse::None);
                }
                if b == mouse::Button::Left && std::mem::take(&mut self.dragging) {
                    view.select_finish();
                    return Ok(view.selection_text().map_or(Mouse::None, Mouse::Selected));
                }
                if b == mouse::Button::Middle && selecting {
                    return Ok(Mouse::None);
                }
                (MouseKind::Release, iced_kraxn::button(b))
            }
            mouse::Event::WheelScrolled { delta } => {
                self.scroll += match delta {
                    mouse::ScrollDelta::Lines { y, .. } => y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / f32::from(CELL_HEIGHT),
                };
                let n = self.scroll.trunc();
                self.scroll -= n;
                if n == 0.0 {
                    return Ok(Mouse::None);
                }
                if !tracking {
                    view.scroll(n as i64, row_count)?;
                    return Ok(Mouse::None);
                }
                let wheel = if n > 0.0 {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                };
                let event = view.mouse_event(MouseKind::Press, Some(wheel), self.position, mods);
                let events = (0..n.abs() as u32)
                    .map(|_| Input::Mouse(event.clone()))
                    .collect();
                return Ok(Mouse::Input(events));
            }
            _ => return Ok(Mouse::None),
        };
        if !tracking {
            return Ok(Mouse::None);
        }
        let event = view.mouse_event(kind, button, self.position, mods);
        Ok(Mouse::Input(vec![Input::Mouse(event)]))
    }

    /// Counts a selecting press: 1, 2 or 3 in a row.
    fn click(&mut self) -> u8 {
        let now = Instant::now();
        let near = |(at, p): (Instant, Point)| {
            now.duration_since(at) <= CLICK_TIME && p.distance(self.position) <= CLICK_DISTANCE
        };
        self.clicks = if self.last_click.is_some_and(near) {
            (self.clicks + 1).min(3)
        } else {
            1
        };
        self.last_click = Some((now, self.position));
        self.clicks
    }

    /// Cmd on macOS, Ctrl elsewhere.
    fn link_modifier(&self) -> bool {
        if cfg!(target_os = "macos") {
            self.modifiers.logo()
        } else {
            self.modifiers.control()
        }
    }
}
