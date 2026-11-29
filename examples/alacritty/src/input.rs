//! The window's mouse as kraxn input, as scrolling back, or as opening links.

use iced::{Point, keyboard, mouse};
use iced_kraxn::{History, Terminal};
use kraxn::{Input, MouseButton, MouseKind};

use crate::shell::CELL_HEIGHT;

/// What the mouse did.
pub enum Mouse {
    /// Events for the program, which reports the mouse.
    Input(Vec<Input>),
    /// Lines to scroll back (negative: forward) through the log.
    Scroll(i64),
    /// An OSC 8 link to open.
    Open(String),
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
    /// Wheel accumulator, in lines.
    scroll: f32,
}

impl Pointer {
    pub fn mouse<H: History>(&mut self, view: &Terminal<H>, event: mouse::Event) -> Mouse {
        let tracking = view.mouse_tracking();
        let mods = iced_kraxn::modifiers(self.modifiers);
        let (kind, button) = match event {
            mouse::Event::CursorMoved { position } => {
                self.position = position;
                (MouseKind::Motion, self.held)
            }
            mouse::Event::ButtonPressed(b) => {
                if b == mouse::Button::Left
                    && self.link_modifier()
                    && !self.modifiers.shift()
                    && let Some(uri) = view.hyperlink_at(self.position)
                {
                    self.opened = true;
                    return Mouse::Open(uri);
                }
                self.held = iced_kraxn::button(b);
                (MouseKind::Press, self.held)
            }
            mouse::Event::ButtonReleased(b) => {
                self.held = None;
                if std::mem::take(&mut self.opened) {
                    return Mouse::None;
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
                    return Mouse::None;
                }
                if !tracking {
                    return Mouse::Scroll(n as i64);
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
                return Mouse::Input(events);
            }
            _ => return Mouse::None,
        };
        if !tracking {
            return Mouse::None;
        }
        let event = view.mouse_event(kind, button, self.position, mods);
        Mouse::Input(vec![Input::Mouse(event)])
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
