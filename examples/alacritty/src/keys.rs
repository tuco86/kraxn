//! The window's own shortcuts; the terminal widget leaves them alone, and
//! keys without them go to the program.

use iced::keyboard::{Key, Modifiers, key::Named};

/// Cmd on macOS, Ctrl+Shift elsewhere.
pub fn shortcut(m: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.logo()
    } else {
        m.control() && m.shift()
    }
}

/// The window's shortcuts: R restores, Shift+Space labels what may be worth
/// copying, Home shows the log's first row.
pub fn reserved(key: &Key, m: Modifiers) -> bool {
    shortcut(m)
        && match key.as_ref() {
            Key::Character(c) => c.eq_ignore_ascii_case("r"),
            Key::Named(Named::Home) => true,
            Key::Named(Named::Space) => m.shift(),
            _ => false,
        }
}
