//! The window's shortcut modifier; keys without it go to the program.

use iced::keyboard::Modifiers;

/// Cmd on macOS, Ctrl+Shift elsewhere.
pub fn shortcut(m: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.logo()
    } else {
        m.control() && m.shift()
    }
}
