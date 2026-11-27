//! The window's mouse as gmerkt input, or as scrolling back.

use gmerkt::{Input, MouseButton, MouseKind};
use iced::{Point, keyboard, mouse};
use iced_gmerkt::{History, Terminal};

use crate::shell::CELL_HEIGHT;

/// What the mouse did.
pub enum Mouse {
    /// Events for the program, which reports the mouse.
    Input(Vec<Input>),
    /// Lines to scroll back (negative: forward) through the log.
    Scroll(i64),
    None,
}

/// The pointer's state across events.
#[derive(Default)]
pub struct Pointer {
    pub modifiers: keyboard::Modifiers,
    position: Point,
    held: Option<MouseButton>,
    /// Wheel accumulator, in lines.
    scroll: f32,
}

impl Pointer {
    pub fn mouse<H: History>(&mut self, view: &Terminal<H>, event: mouse::Event) -> Mouse {
        let tracking = view.mouse_tracking();
        let mods = iced_gmerkt::modifiers(self.modifiers);
        let (kind, button) = match event {
            mouse::Event::CursorMoved { position } => {
                self.position = position;
                (MouseKind::Motion, self.held)
            }
            mouse::Event::ButtonPressed(b) => {
                self.held = iced_gmerkt::button(b);
                (MouseKind::Press, self.held)
            }
            mouse::Event::ButtonReleased(b) => {
                self.held = None;
                (MouseKind::Release, iced_gmerkt::button(b))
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
}
