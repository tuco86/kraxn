//! OSC 52 on the window's clipboards: `c` is the clipboard, `p` and `s`
//! the primary selection.

use iced::Task;
use kraxn::{clipboard_contents, clipboard_targets};

/// Whether `targets` name the primary selection.
fn primary(targets: &[u8]) -> bool {
    targets.iter().any(|t| matches!(t, b'p' | b's'))
}

/// Whether `targets` name the clipboard: explicitly, or by naming neither
/// selection (empty is the default).
fn clipboard(targets: &[u8]) -> bool {
    targets.contains(&b'c') || !primary(targets)
}

/// Puts what the OSC 52 write `sequence` holds where it says.
pub fn write<M: Send + 'static>(sequence: &[u8]) -> Task<M> {
    let Some(data) = clipboard_contents(sequence) else {
        return Task::none();
    };
    let text = String::from_utf8_lossy(&data).into_owned();
    let targets = clipboard_targets(sequence);
    let mut tasks = Vec::new();
    if clipboard(targets) {
        tasks.push(iced::clipboard::write(text.clone()));
    }
    if primary(targets) {
        tasks.push(iced::clipboard::write_primary(text));
    }
    Task::batch(tasks)
}

/// Reads the selection the OSC 52 read `query` asks for.
pub fn read(query: &[u8]) -> Task<Option<String>> {
    let targets = clipboard_targets(query);
    if primary(targets) && !targets.contains(&b'c') {
        iced::clipboard::read_primary()
    } else {
        iced::clipboard::read()
    }
}
