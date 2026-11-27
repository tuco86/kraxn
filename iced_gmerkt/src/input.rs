//! iced's keyboard and mouse events as gmerkt input.

use gmerkt::{Key, KeyEvent, KeyKind, Modifiers, MouseButton};
use iced::keyboard::{self, Location, key::Named};
use iced::mouse;

/// The gmerkt key event of an iced key press or release; `None` for other
/// events and for keys gmerkt has no name for.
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
    let gmerkt_key = match key.as_ref() {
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
    let mut event = KeyEvent::new(gmerkt_key, self::modifiers(modifiers));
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

/// gmerkt's modifiers of iced's; iced knows no hyper, meta or locks.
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

/// gmerkt's button of an iced mouse button; `None` for buttons beyond five.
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
