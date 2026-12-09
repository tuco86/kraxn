//! iced's keyboard and mouse events as kraxn input, and the shortcuts that
//! are the widget's own.

use iced::keyboard::{self, Location, key::Named, key::Physical};
use iced::mouse;
use kraxn::{Key, KeyEvent, KeyKind, Modifiers, MouseButton};

/// The kraxn key event of an iced key press or release; `None` for other
/// events and for keys kraxn has no name for.
pub fn key_event(event: &keyboard::Event) -> Option<KeyEvent> {
    let (key, modified, physical, location, modifiers, text, kind) = match event {
        keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            location,
            modifiers,
            text,
            repeat,
        } => (
            key,
            modified_key,
            *physical_key,
            *location,
            *modifiers,
            text.as_deref(),
            if *repeat {
                KeyKind::Repeat
            } else {
                KeyKind::Press
            },
        ),
        keyboard::Event::KeyReleased {
            key,
            modified_key,
            physical_key,
            location,
            modifiers,
        } => (
            key,
            modified_key,
            *physical_key,
            *location,
            *modifiers,
            None,
            KeyKind::Release,
        ),
        keyboard::Event::ModifiersChanged(_) => return None,
    };
    let kraxn_key = match key.as_ref() {
        keyboard::Key::Character(s) => {
            let c = s.chars().next()?;
            if location == Location::Numpad {
                keypad(c)
            } else {
                Key::Char(c)
            }
        }
        keyboard::Key::Named(named) => named_key(named, location)?,
        keyboard::Key::Unidentified => return None,
    };
    let mut event = KeyEvent::new(kraxn_key, self::modifiers(modifiers));
    event.kind = kind;
    event.text = text.map(str::to_owned);
    if modifiers.shift()
        && let keyboard::Key::Character(s) = modified.as_ref()
    {
        event.shifted = s.chars().next();
    }
    event.base = key.to_latin(physical);
    Some(event)
}

/// kraxn's modifiers of iced's; iced knows no hyper, meta or locks.
pub fn modifiers(m: keyboard::Modifiers) -> Modifiers {
    let mut out = Modifiers::NONE;
    for (on, bit) in [
        (m.shift(), Modifiers::SHIFT),
        (m.alt(), Modifiers::ALT),
        (m.control(), Modifiers::CTRL),
        (m.logo(), Modifiers::SUPER),
    ] {
        if on {
            out = out | bit;
        }
    }
    out
}

/// kraxn's button of an iced mouse button; `None` for buttons beyond five.
pub fn button(button: mouse::Button) -> Option<MouseButton> {
    match button {
        mouse::Button::Left => Some(MouseButton::Left),
        mouse::Button::Middle => Some(MouseButton::Middle),
        mouse::Button::Right => Some(MouseButton::Right),
        mouse::Button::Back => Some(MouseButton::Back),
        mouse::Button::Forward => Some(MouseButton::Forward),
        mouse::Button::Other(_) => None,
    }
}

/// The platform whose keyboard conventions apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Mac,
    Other,
}

impl Platform {
    pub(crate) const CURRENT: Platform = if cfg!(target_os = "macos") {
        Platform::Mac
    } else {
        Platform::Other
    };
}

/// Which Alt (Option) keys are down, tracked from their own presses and
/// releases.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AltSide {
    pub left: bool,
    pub right: bool,
}

impl AltSide {
    pub(crate) fn set(&mut self, location: Location, down: bool) {
        if location == Location::Right {
            self.right = down;
        } else {
            self.left = down;
        }
    }
}

/// The shortcuts that are the widget's, not the program's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chord {
    Copy,
    Paste,
    TakeControl,
    Release,
}

/// The widget shortcut a press is, if any: Ctrl+Shift+C, V, T and Escape on
/// every platform, and on macOS also Cmd+C, V, T and Escape (with or without
/// Shift), since Command belongs to the application there and never to the
/// program. Letters count by their place in the US layout, so the chords
/// work in every layout.
pub(crate) fn chord(
    key: &keyboard::Key,
    physical: Physical,
    m: keyboard::Modifiers,
    platform: Platform,
) -> Option<Chord> {
    let held =
        (m.control() && m.shift()) || (platform == Platform::Mac && m.logo() && !m.control());
    if !held {
        return None;
    }
    if let keyboard::Key::Named(Named::Escape) = key.as_ref() {
        return Some(Chord::Release);
    }
    match key.to_latin(physical)?.to_ascii_lowercase() {
        'c' => Some(Chord::Copy),
        'v' => Some(Chord::Paste),
        't' => Some(Chord::TakeControl),
        _ => None,
    }
}

/// The key event a press sends the program. On macOS the right Option
/// composes, as AltGr does elsewhere: right Option+L on a German layout types
/// `@`, without Alt; the left Option is Meta, as the left Alt elsewhere. A
/// press kraxn has no key for still types what the platform says it typed.
pub(crate) fn press(event: &keyboard::Event, alt: AltSide, platform: Platform) -> Option<KeyEvent> {
    let keyboard::Event::KeyPressed {
        modified_key,
        modifiers,
        text,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    if platform == Platform::Mac
        && modifiers.alt()
        && alt.right
        && !alt.left
        && let keyboard::Key::Character(composed) = modified_key.as_ref()
        && let Some(c) = single(composed)
    {
        let mods = self::modifiers(modifiers.difference(keyboard::Modifiers::ALT));
        let mut key = KeyEvent::new(Key::Char(c), mods);
        key.text = Some(composed.to_owned());
        if *repeat {
            key.kind = KeyKind::Repeat;
        }
        return Some(key);
    }
    key_event(event).or_else(|| typed(text.as_deref()?))
}

/// Text an input method or a layout produced, as a key that types it.
pub(crate) fn typed(text: &str) -> Option<KeyEvent> {
    let c = text.chars().next()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    let mut key = KeyEvent::new(Key::Char(c), Modifiers::NONE);
    key.text = Some(text.to_owned());
    Some(key)
}

/// The one char of `text`, or `None` for an empty or longer text.
fn single(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let first = chars.next()?;
    chars.next().is_none().then_some(first)
}

fn keypad(c: char) -> Key {
    match c {
        '0'..='9' => Key::KpDigit(c as u8 - b'0'),
        '.' => Key::KpDecimal,
        '/' => Key::KpDivide,
        '*' => Key::KpMultiply,
        '-' => Key::KpSubtract,
        '+' => Key::KpAdd,
        '=' => Key::KpEqual,
        ',' => Key::KpSeparator,
        _ => Key::Char(c),
    }
}

fn named_key(named: Named, location: Location) -> Option<Key> {
    let pad = location == Location::Numpad;
    let right = location == Location::Right;
    let side = |left: Key, right_key: Key| if right { right_key } else { left };
    Some(match named {
        Named::Enter if pad => Key::KpEnter,
        Named::Enter => Key::Enter,
        Named::Tab => Key::Tab,
        Named::Space => Key::Char(' '),
        Named::Backspace => Key::Backspace,
        Named::Escape => Key::Escape,
        Named::ArrowLeft if pad => Key::KpLeft,
        Named::ArrowRight if pad => Key::KpRight,
        Named::ArrowUp if pad => Key::KpUp,
        Named::ArrowDown if pad => Key::KpDown,
        Named::PageUp if pad => Key::KpPageUp,
        Named::PageDown if pad => Key::KpPageDown,
        Named::Home if pad => Key::KpHome,
        Named::End if pad => Key::KpEnd,
        Named::Insert if pad => Key::KpInsert,
        Named::Delete if pad => Key::KpDelete,
        Named::Clear if pad => Key::KpBegin,
        Named::ArrowLeft => Key::Left,
        Named::ArrowRight => Key::Right,
        Named::ArrowUp => Key::Up,
        Named::ArrowDown => Key::Down,
        Named::PageUp => Key::PageUp,
        Named::PageDown => Key::PageDown,
        Named::Home => Key::Home,
        Named::End => Key::End,
        Named::Insert => Key::Insert,
        Named::Delete => Key::Delete,
        Named::CapsLock => Key::CapsLock,
        Named::ScrollLock => Key::ScrollLock,
        Named::NumLock => Key::NumLock,
        Named::PrintScreen => Key::PrintScreen,
        Named::Pause => Key::Pause,
        Named::ContextMenu => Key::Menu,
        Named::F1 => Key::F(1),
        Named::F2 => Key::F(2),
        Named::F3 => Key::F(3),
        Named::F4 => Key::F(4),
        Named::F5 => Key::F(5),
        Named::F6 => Key::F(6),
        Named::F7 => Key::F(7),
        Named::F8 => Key::F(8),
        Named::F9 => Key::F(9),
        Named::F10 => Key::F(10),
        Named::F11 => Key::F(11),
        Named::F12 => Key::F(12),
        Named::F13 => Key::F(13),
        Named::F14 => Key::F(14),
        Named::F15 => Key::F(15),
        Named::F16 => Key::F(16),
        Named::F17 => Key::F(17),
        Named::F18 => Key::F(18),
        Named::F19 => Key::F(19),
        Named::F20 => Key::F(20),
        Named::F21 => Key::F(21),
        Named::F22 => Key::F(22),
        Named::F23 => Key::F(23),
        Named::F24 => Key::F(24),
        Named::F25 => Key::F(25),
        Named::F26 => Key::F(26),
        Named::F27 => Key::F(27),
        Named::F28 => Key::F(28),
        Named::F29 => Key::F(29),
        Named::F30 => Key::F(30),
        Named::F31 => Key::F(31),
        Named::F32 => Key::F(32),
        Named::F33 => Key::F(33),
        Named::F34 => Key::F(34),
        Named::F35 => Key::F(35),
        Named::MediaPlay => Key::MediaPlay,
        Named::MediaPause => Key::MediaPause,
        Named::MediaPlayPause => Key::MediaPlayPause,
        Named::MediaStop => Key::MediaStop,
        Named::MediaRecord => Key::MediaRecord,
        Named::MediaRewind => Key::MediaRewind,
        Named::MediaFastForward => Key::MediaFastForward,
        Named::MediaTrackNext => Key::MediaTrackNext,
        Named::MediaTrackPrevious => Key::MediaTrackPrevious,
        Named::AudioVolumeDown => Key::LowerVolume,
        Named::AudioVolumeUp => Key::RaiseVolume,
        Named::AudioVolumeMute => Key::MuteVolume,
        Named::Shift => side(Key::LeftShift, Key::RightShift),
        Named::Control => side(Key::LeftControl, Key::RightControl),
        Named::Alt => side(Key::LeftAlt, Key::RightAlt),
        Named::Super => side(Key::LeftSuper, Key::RightSuper),
        Named::Meta => side(Key::LeftMeta, Key::RightMeta),
        Named::Hyper => side(Key::LeftHyper, Key::RightHyper),
        Named::AltGraph => Key::IsoLevel3Shift,
        _ => return None,
    })
}
