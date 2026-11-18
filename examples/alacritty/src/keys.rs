//! The window's shortcut modifier and the bytes a key press sends to the PTY.

use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};

/// Cmd on macOS, Ctrl+Shift elsewhere.
pub fn shortcut(m: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.logo()
    } else {
        m.control() && m.shift()
    }
}

/// The bytes for a key press, xterm style. Modifiers on named keys are not
/// encoded, except Shift+Tab. Ctrl+character is taken from `key`, not from
/// `text`; Alt gets no handling of its own, the composed character is in
/// `text`.
pub fn encode(key: &Key, m: Modifiers, text: Option<&str>, app_cursor: bool) -> Option<Vec<u8>> {
    let cursor = |c: u8| {
        if app_cursor {
            vec![0x1b, b'O', c]
        } else {
            vec![0x1b, b'[', c]
        }
    };
    let bytes = match key.as_ref() {
        Key::Named(Named::Enter) => b"\r".to_vec(),
        Key::Named(Named::Backspace) => b"\x7f".to_vec(),
        Key::Named(Named::Tab) if m.shift() => b"\x1b[Z".to_vec(),
        Key::Named(Named::Tab) => b"\t".to_vec(),
        Key::Named(Named::Escape) => b"\x1b".to_vec(),
        Key::Named(Named::ArrowUp) => cursor(b'A'),
        Key::Named(Named::ArrowDown) => cursor(b'B'),
        Key::Named(Named::ArrowRight) => cursor(b'C'),
        Key::Named(Named::ArrowLeft) => cursor(b'D'),
        Key::Named(Named::Home) => cursor(b'H'),
        Key::Named(Named::End) => cursor(b'F'),
        Key::Named(Named::Insert) => b"\x1b[2~".to_vec(),
        Key::Named(Named::Delete) => b"\x1b[3~".to_vec(),
        Key::Named(Named::PageUp) => b"\x1b[5~".to_vec(),
        Key::Named(Named::PageDown) => b"\x1b[6~".to_vec(),
        Key::Named(Named::F1) => b"\x1bOP".to_vec(),
        Key::Named(Named::F2) => b"\x1bOQ".to_vec(),
        Key::Named(Named::F3) => b"\x1bOR".to_vec(),
        Key::Named(Named::F4) => b"\x1bOS".to_vec(),
        Key::Named(Named::F5) => b"\x1b[15~".to_vec(),
        Key::Named(Named::F6) => b"\x1b[17~".to_vec(),
        Key::Named(Named::F7) => b"\x1b[18~".to_vec(),
        Key::Named(Named::F8) => b"\x1b[19~".to_vec(),
        Key::Named(Named::F9) => b"\x1b[20~".to_vec(),
        Key::Named(Named::F10) => b"\x1b[21~".to_vec(),
        Key::Named(Named::F11) => b"\x1b[23~".to_vec(),
        Key::Named(Named::F12) => b"\x1b[24~".to_vec(),
        Key::Named(Named::Space) if m.control() => vec![0],
        Key::Character(c) if m.control() && c.len() == 1 => match c.as_bytes()[0] {
            b @ (b'a'..=b'z' | b'A'..=b'Z') => vec![b & 0x1f],
            b'@' => vec![0x00],
            b'[' => vec![0x1b],
            b'\\' => vec![0x1c],
            b']' => vec![0x1d],
            b'^' => vec![0x1e],
            b'_' => vec![0x1f],
            b'?' => vec![0x7f],
            _ => return plain(text),
        },
        _ => return plain(text),
    };
    Some(bytes)
}

fn plain(text: Option<&str>) -> Option<Vec<u8>> {
    text.filter(|t| !t.is_empty())
        .map(|t| t.as_bytes().to_vec())
}
