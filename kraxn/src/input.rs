//! What participants send, as events, and the bytes the program in the PTY
//! expects for them under the modes the engine holds: cursor key mode, the
//! kitty keyboard flags, mouse tracking and its encoding, bracketed paste and
//! focus reporting. Keys follow the kitty keyboard protocol; without its
//! flags they get kitty's legacy encoding, which is xterm's.

use std::io::Write as _;
use std::ops::BitOr;

use serde::{Deserialize, Serialize};

use crate::image::{base64_decode, base64_encode};
use crate::term::State;

/// The modifiers held, and the locks on, during an event, as bits of the
/// kitty keyboard protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Modifiers(pub u8);

impl Modifiers {
    pub const NONE: Modifiers = Modifiers(0);
    pub const SHIFT: Modifiers = Modifiers(1);
    pub const ALT: Modifiers = Modifiers(2);
    pub const CTRL: Modifiers = Modifiers(4);
    /// The Windows or command key.
    pub const SUPER: Modifiers = Modifiers(8);
    pub const HYPER: Modifiers = Modifiers(16);
    pub const META: Modifiers = Modifiers(32);
    pub const CAPS_LOCK: Modifiers = Modifiers(64);
    pub const NUM_LOCK: Modifiers = Modifiers(128);

    pub fn contains(self, other: Modifiers) -> bool {
        self.0 & other.0 == other.0
    }

    fn without_locks(self) -> Modifiers {
        Modifiers(self.0 & !(Modifiers::CAPS_LOCK.0 | Modifiers::NUM_LOCK.0))
    }

    /// Any of super, hyper and meta: modifiers legacy encodings lack.
    fn extra(self) -> bool {
        self.0 & (Modifiers::SUPER.0 | Modifiers::HYPER.0 | Modifiers::META.0) != 0
    }
}

impl BitOr for Modifiers {
    type Output = Modifiers;

    fn bitor(self, other: Modifiers) -> Modifiers {
        Modifiers(self.0 | other.0)
    }
}

/// A key, as the kitty keyboard protocol names it. New variants may come in
/// minor versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Key {
    /// A key that types a character: the character without shift, `a` for
    /// `A` and `1` for `!`.
    Char(char),
    Escape,
    Enter,
    Tab,
    Backspace,
    Insert,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    /// F1 to F35.
    F(u8),
    /// Keypad 0 to 9.
    KpDigit(u8),
    KpDecimal,
    KpDivide,
    KpMultiply,
    KpSubtract,
    KpAdd,
    KpEnter,
    KpEqual,
    KpSeparator,
    KpLeft,
    KpRight,
    KpUp,
    KpDown,
    KpPageUp,
    KpPageDown,
    KpHome,
    KpEnd,
    KpInsert,
    KpDelete,
    KpBegin,
    MediaPlay,
    MediaPause,
    MediaPlayPause,
    MediaReverse,
    MediaStop,
    MediaFastForward,
    MediaRewind,
    MediaTrackNext,
    MediaTrackPrevious,
    MediaRecord,
    LowerVolume,
    RaiseVolume,
    MuteVolume,
    LeftShift,
    LeftControl,
    LeftAlt,
    LeftSuper,
    LeftHyper,
    LeftMeta,
    RightShift,
    RightControl,
    RightAlt,
    RightSuper,
    RightHyper,
    RightMeta,
    IsoLevel3Shift,
    IsoLevel5Shift,
}

impl Key {
    /// The number and final byte of its kitty escape code: `(n, b'u')`,
    /// `(n, b'~')` or `(1, letter)`; `None` for an F key out of range.
    fn csi(self) -> Option<(u32, u8)> {
        use Key::*;
        let u = |n: u32| Some((n, b'u'));
        let tilde = |n: u32| Some((n, b'~'));
        let letter = |l: u8| Some((1, l));
        match self {
            Char(c) => u(c as u32),
            Escape => u(27),
            Enter => u(13),
            Tab => u(9),
            Backspace => u(127),
            Insert => tilde(2),
            Delete => tilde(3),
            Left => letter(b'D'),
            Right => letter(b'C'),
            Up => letter(b'A'),
            Down => letter(b'B'),
            PageUp => tilde(5),
            PageDown => tilde(6),
            Home => letter(b'H'),
            End => letter(b'F'),
            CapsLock => u(57358),
            ScrollLock => u(57359),
            NumLock => u(57360),
            PrintScreen => u(57361),
            Pause => u(57362),
            Menu => u(57363),
            F(1) => letter(b'P'),
            F(2) => letter(b'Q'),
            F(3) => tilde(13),
            F(4) => letter(b'S'),
            F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
            F(n @ 13..=35) => u(57376 + u32::from(n - 13)),
            F(_) => None,
            KpDigit(d @ 0..=9) => u(57399 + u32::from(d)),
            KpDigit(_) => None,
            KpDecimal => u(57409),
            KpDivide => u(57410),
            KpMultiply => u(57411),
            KpSubtract => u(57412),
            KpAdd => u(57413),
            KpEnter => u(57414),
            KpEqual => u(57415),
            KpSeparator => u(57416),
            KpLeft => u(57417),
            KpRight => u(57418),
            KpUp => u(57419),
            KpDown => u(57420),
            KpPageUp => u(57421),
            KpPageDown => u(57422),
            KpHome => u(57423),
            KpEnd => u(57424),
            KpInsert => u(57425),
            KpDelete => u(57426),
            KpBegin => letter(b'E'),
            MediaPlay => u(57428),
            MediaPause => u(57429),
            MediaPlayPause => u(57430),
            MediaReverse => u(57431),
            MediaStop => u(57432),
            MediaFastForward => u(57433),
            MediaRewind => u(57434),
            MediaTrackNext => u(57435),
            MediaTrackPrevious => u(57436),
            MediaRecord => u(57437),
            LowerVolume => u(57438),
            RaiseVolume => u(57439),
            MuteVolume => u(57440),
            LeftShift => u(57441),
            LeftControl => u(57442),
            LeftAlt => u(57443),
            LeftSuper => u(57444),
            LeftHyper => u(57445),
            LeftMeta => u(57446),
            RightShift => u(57447),
            RightControl => u(57448),
            RightAlt => u(57449),
            RightSuper => u(57450),
            RightHyper => u(57451),
            RightMeta => u(57452),
            IsoLevel3Shift => u(57453),
            IsoLevel5Shift => u(57454),
        }
    }

    /// Modifier and lock keys: reported only when every key is.
    fn is_modifier(self) -> bool {
        use Key::*;
        matches!(
            self,
            CapsLock
                | ScrollLock
                | NumLock
                | LeftShift
                | LeftControl
                | LeftAlt
                | LeftSuper
                | LeftHyper
                | LeftMeta
                | RightShift
                | RightControl
                | RightAlt
                | RightSuper
                | RightHyper
                | RightMeta
                | IsoLevel3Shift
                | IsoLevel5Shift
        )
    }

    /// The key a legacy encoding reports for a keypad key.
    fn unkeypad(self) -> Key {
        use Key::*;
        match self {
            KpDigit(d @ 0..=9) => Char(char::from(b'0' + d)),
            KpDecimal => Char('.'),
            KpDivide => Char('/'),
            KpMultiply => Char('*'),
            KpSubtract => Char('-'),
            KpAdd => Char('+'),
            KpEnter => Enter,
            KpEqual => Char('='),
            KpSeparator => Char(','),
            KpLeft => Left,
            KpRight => Right,
            KpUp => Up,
            KpDown => Down,
            KpPageUp => PageUp,
            KpPageDown => PageDown,
            KpHome => Home,
            KpEnd => End,
            KpInsert => Insert,
            KpDelete => Delete,
            other => other,
        }
    }
}

/// Press, repeat or release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyKind {
    #[default]
    Press,
    Repeat,
    Release,
}

/// A key event as the kitty keyboard protocol models it. New fields may come
/// in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct KeyEvent {
    pub key: Key,
    pub modifiers: Modifiers,
    pub kind: KeyKind,
    /// What the key types with its modifiers in the active layout, if
    /// anything; control characters count as nothing.
    pub text: Option<String>,
    /// The key with shift in the active layout, `A` for `a`, for alternate
    /// key reports.
    pub shifted: Option<char>,
    /// The key at the same place in the US layout, for alternate key reports.
    pub base: Option<char>,
}

impl KeyEvent {
    /// A press of `key` that types nothing.
    pub fn new(key: Key, modifiers: Modifiers) -> KeyEvent {
        KeyEvent {
            key,
            modifiers,
            kind: KeyKind::Press,
            text: None,
            shifted: None,
            base: None,
        }
    }
}

/// A mouse button; the wheel's directions count as buttons that are only
/// pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseKind {
    Press,
    Release,
    Motion,
}

/// A mouse event at a cell, 0-based, and at a pixel of the screen. New fields
/// may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MouseEvent {
    pub kind: MouseKind,
    /// The button pressed or released, or held during a motion.
    pub button: Option<MouseButton>,
    pub col: u16,
    pub row: u16,
    pub x: u32,
    pub y: u32,
    pub modifiers: Modifiers,
}

impl MouseEvent {
    pub fn new(
        kind: MouseKind,
        button: Option<MouseButton>,
        (col, row): (u16, u16),
        (x, y): (u32, u32),
        modifiers: Modifiers,
    ) -> MouseEvent {
        MouseEvent {
            kind,
            button,
            col,
            row,
            x,
            y,
            modifiers,
        }
    }
}

/// What a participant sends. New variants may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    /// The participant's window gained or lost the focus.
    Focus(bool),
}

/// Appends the bytes the program expects for `input` under `state`'s modes;
/// nothing when its modes give the input no encoding.
pub(crate) fn encode(state: &State, input: &Input, out: &mut Vec<u8>) {
    match input {
        Input::Key(event) => key(state, event, out),
        Input::Mouse(event) => mouse(state, event, out),
        Input::Paste(text) => paste(state, text, out),
        Input::Focus(focused) => {
            if state.mode(1004) {
                out.extend_from_slice(if *focused { b"\x1b[I" } else { b"\x1b[O" });
            }
        }
    }
}

/// The kitty keyboard flags of the active screen.
fn kitty_flags(state: &State) -> u16 {
    state.kitty[state.alt_active as usize]
        .last()
        .copied()
        .unwrap_or(0)
}

fn key(state: &State, event: &KeyEvent, out: &mut Vec<u8>) {
    let flags = kitty_flags(state);
    let all = flags & 8 != 0;
    let disambiguate = flags & 1 != 0 || all;
    let events = flags & 2 != 0;
    let kind = match event.kind {
        KeyKind::Repeat if !events => KeyKind::Press,
        kind => kind,
    };
    if (kind == KeyKind::Release && !events) || (event.key.is_modifier() && !all) {
        return;
    }
    let text = event
        .text
        .as_deref()
        .filter(|t| !t.is_empty() && !t.chars().any(char::is_control));
    if !disambiguate {
        legacy(state, event, text, out);
        return;
    }
    let mods = event.modifiers;
    if !all {
        // Enter, Tab and Backspace keep their bytes, so that `reset` can be
        // typed after a program that left the flags on; they have no release.
        let plain = mods.without_locks() == Modifiers::NONE;
        let etb = match event.key {
            Key::Enter => Some(b'\r'),
            Key::Tab => Some(b'\t'),
            Key::Backspace => Some(0x7f),
            _ => None,
        };
        if let (Some(byte), true) = (etb, plain) {
            if kind != KeyKind::Release {
                out.push(byte);
            }
            return;
        }
        // Text without modifiers but shift stays text, and has no release.
        if let Some(t) = text
            && mods.without_locks().0 & !Modifiers::SHIFT.0 == 0
        {
            if kind != KeyKind::Release {
                out.extend_from_slice(t.as_bytes());
            }
            return;
        }
    }
    // Lock modifiers are left out for keys that type, unless every key is
    // reported.
    let mods = if matches!(event.key, Key::Char(_)) && !all {
        mods.without_locks()
    } else {
        mods
    };
    let alternates = (flags & 4 != 0).then_some((event.shifted, event.base));
    let text = text.filter(|_| all && flags & 16 != 0);
    csi(
        event.key,
        mods,
        events.then_some(kind),
        alternates,
        text,
        out,
    );
}

/// A kitty escape code: `CSI code[:shifted[:base]] ; mods[:kind] ; text u`, or
/// the `~` and letter forms of functional keys.
fn csi(
    key: Key,
    mods: Modifiers,
    kind: Option<KeyKind>,
    alternates: Option<(Option<char>, Option<char>)>,
    text: Option<&str>,
    out: &mut Vec<u8>,
) {
    let Some((mut number, last)) = key.csi() else {
        return;
    };
    if let Key::Char(c) = key {
        // The code is always of the key without shift.
        number = lower(c) as u32;
    }
    let kind = match kind {
        Some(KeyKind::Repeat) => Some(2),
        Some(KeyKind::Release) => Some(3),
        _ => None,
    };
    let m = 1 + u32::from(mods.0);
    let params = m != 1 || kind.is_some() || text.is_some();
    out.extend_from_slice(b"\x1b[");
    if last != b'u' && number == 1 && !params {
        out.push(last);
        return;
    }
    write!(out, "{number}").expect("a Vec takes every write");
    if last == b'u'
        && let Some((shifted, base)) = alternates
    {
        let shifted = shifted.filter(|_| mods.contains(Modifiers::SHIFT));
        let base = base.filter(|&b| b as u32 != number);
        match (shifted, base) {
            (Some(s), Some(b)) => write!(out, ":{}:{}", s as u32, b as u32),
            (Some(s), None) => write!(out, ":{}", s as u32),
            (None, Some(b)) => write!(out, "::{}", b as u32),
            (None, None) => Ok(()),
        }
        .expect("a Vec takes every write");
    }
    if params {
        out.push(b';');
        if m != 1 || kind.is_some() {
            write!(out, "{m}").expect("a Vec takes every write");
        }
        if let Some(kind) = kind {
            write!(out, ":{kind}").expect("a Vec takes every write");
        }
    }
    if let Some(text) = text.filter(|_| last == b'u') {
        out.push(b';');
        for (k, c) in text.chars().enumerate() {
            if k > 0 {
                out.push(b':');
            }
            write!(out, "{}", c as u32).expect("a Vec takes every write");
        }
    }
    out.push(last);
}

fn lower(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// The keys legacy encodings map with ctrl, alt and shift.
fn legacy_text_key(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || "`-=[]\\;',./".contains(c)
}

/// The US layout's shifted character.
fn us_shifted(c: char) -> char {
    const PAIRS: &[(char, char)] = &[
        ('`', '~'),
        ('1', '!'),
        ('2', '@'),
        ('3', '#'),
        ('4', '$'),
        ('5', '%'),
        ('6', '^'),
        ('7', '&'),
        ('8', '*'),
        ('9', '('),
        ('0', ')'),
        ('-', '_'),
        ('=', '+'),
        ('[', '{'),
        (']', '}'),
        ('\\', '|'),
        (';', ':'),
        ('\'', '"'),
        (',', '<'),
        ('.', '>'),
        ('/', '?'),
    ];
    PAIRS
        .iter()
        .find(|(k, _)| *k == c)
        .map_or(c.to_ascii_uppercase(), |&(_, s)| s)
}

/// The byte ctrl makes of an ASCII key; keys it leaves alone keep theirs.
fn ctrl_byte(c: char) -> u8 {
    match c {
        ' ' | '2' | '@' => 0,
        'a'..='z' => c as u8 - b'a' + 1,
        '3' | '[' => 27,
        '4' | '\\' => 28,
        '5' | ']' => 29,
        '6' | '^' | '~' => 30,
        '7' | '/' | '_' => 31,
        '8' | '?' => 127,
        _ => c as u8,
    }
}

/// Kitty's legacy encoding: xterm's bytes, and kitty escape codes for what
/// they cannot express. Only presses are reported.
fn legacy(state: &State, event: &KeyEvent, text: Option<&str>, out: &mut Vec<u8>) {
    let m = event.modifiers.without_locks();
    let (shift, alt, ctrl) = (
        m.contains(Modifiers::SHIFT),
        m.contains(Modifiers::ALT),
        m.contains(Modifiers::CTRL),
    );
    // Combinations the C0 and text tables cover.
    let covered = !m.extra() && !(shift && alt && ctrl);
    let esc = |out: &mut Vec<u8>| {
        if alt {
            out.push(0x1b);
        }
    };
    let key = event.key.unkeypad();
    match key {
        Key::Enter if covered => {
            esc(out);
            out.extend_from_slice(if state.ansi_newline { b"\r\n" } else { b"\r" });
        }
        Key::Escape if covered => {
            esc(out);
            out.push(0x1b);
        }
        Key::Backspace if covered => {
            esc(out);
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        Key::Tab if covered => {
            esc(out);
            out.extend_from_slice(if shift { b"\x1b[Z" } else { b"\t" });
        }
        Key::Char(' ') if covered => {
            esc(out);
            out.push(if ctrl { 0 } else { b' ' });
        }
        // What the layout types, caps lock included, for keys without
        // modifiers but shift.
        Key::Char(_) if m.0 & !Modifiers::SHIFT.0 == 0 && text.is_some() => {
            out.extend_from_slice(text.unwrap_or_default().as_bytes());
        }
        Key::Char(c) if covered && !(ctrl && shift) && legacy_text_key(lower(c)) => {
            let c = lower(c);
            esc(out);
            if ctrl {
                out.push(ctrl_byte(c));
            } else if shift {
                let typed = text.and_then(|t| t.chars().next()).filter(|_| !alt);
                let shifted = event.shifted.or(typed).unwrap_or_else(|| us_shifted(c));
                let mut buf = [0; 4];
                out.extend_from_slice(shifted.encode_utf8(&mut buf).as_bytes());
            } else {
                out.push(c as u8);
            }
        }
        Key::Char(_) if m.0 & !Modifiers::SHIFT.0 == 0 => {
            if let Some(t) = text {
                out.extend_from_slice(t.as_bytes());
            }
        }
        Key::Up | Key::Down | Key::Left | Key::Right | Key::Home | Key::End
            if m == Modifiers::NONE && state.mode(1) =>
        {
            let (_, letter) = key.csi().expect("a cursor key has a code");
            out.extend_from_slice(&[0x1b, b'O', letter]);
        }
        Key::F(n @ 1..=4) if m == Modifiers::NONE => {
            out.extend_from_slice(&[0x1b, b'O', b"PQRS"[usize::from(n - 1)]]);
        }
        Key::Menu => {
            out.extend_from_slice(b"\x1b[29");
            if m != Modifiers::NONE {
                write!(out, ";{}", 1 + u32::from(m.0)).expect("a Vec takes every write");
            }
            out.push(b'~');
        }
        _ => csi(key, m, None, None, None, out),
    }
}

/// The tracking mode in effect: 1003 any motion, 1002 motion with a button,
/// 1000 presses and releases, 9 presses only.
fn tracking(state: &State) -> Option<u16> {
    [1003, 1002, 1000, 9].into_iter().find(|&m| state.mode(m))
}

fn mouse(state: &State, event: &MouseEvent, out: &mut Vec<u8>) {
    use MouseButton::*;
    let wheel = matches!(
        event.button,
        Some(WheelUp | WheelDown | WheelLeft | WheelRight)
    );
    let Some(tracking) = tracking(state) else {
        // Alternate scroll: the wheel moves the cursor in full-screen programs.
        if state.alt_active && state.mode(1007) && event.kind == MouseKind::Press {
            let letter = match event.button {
                Some(WheelUp) => b'A',
                Some(WheelDown) => b'B',
                _ => return,
            };
            let intro = if state.mode(1) { b'O' } else { b'[' };
            out.extend_from_slice(&[0x1b, intro, letter]);
        }
        return;
    };
    match event.kind {
        MouseKind::Press => {}
        MouseKind::Release if tracking != 9 && !wheel => {}
        MouseKind::Motion if tracking == 1003 || (tracking == 1002 && event.button.is_some()) => {}
        _ => return,
    }
    let mut code: u32 = match event.button {
        None => 3,
        Some(Left) => 0,
        Some(Middle) => 1,
        Some(Right) => 2,
        Some(WheelUp) => 64,
        Some(WheelDown) => 65,
        Some(WheelLeft) => 66,
        Some(WheelRight) => 67,
        Some(Back) => 128,
        Some(Forward) => 129,
    };
    if event.kind == MouseKind::Motion {
        code += 32;
    }
    let mut mods = 0;
    if tracking != 9 {
        let m = event.modifiers;
        if m.contains(Modifiers::SHIFT) {
            mods += 4;
        }
        if m.contains(Modifiers::ALT) || m.contains(Modifiers::META) {
            mods += 8;
        }
        if m.contains(Modifiers::CTRL) {
            mods += 16;
        }
    }
    let (col, row) = (u32::from(event.col) + 1, u32::from(event.row) + 1);
    if state.mode(1016) || state.mode(1006) {
        let (x, y) = if state.mode(1016) {
            (event.x + 1, event.y + 1)
        } else {
            (col, row)
        };
        let last = if event.kind == MouseKind::Release {
            'm'
        } else {
            'M'
        };
        write!(out, "\x1b[<{};{x};{y}{last}", code + mods).expect("a Vec takes every write");
        return;
    }
    // The older encodings report which button went up as 3.
    if event.kind == MouseKind::Release {
        code = 3;
    }
    let code = code + mods + 32;
    if state.mode(1015) {
        write!(out, "\x1b[{code};{col};{row}M").expect("a Vec takes every write");
    } else if state.mode(1005) {
        let values = [code, col + 32, row + 32];
        // Two UTF-8 bytes reach 2047.
        if values.iter().all(|&v| v < 2048) {
            out.extend_from_slice(b"\x1b[M");
            for v in values {
                let c = char::from_u32(v).expect("below 2048 is a character");
                let mut buf = [0; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    } else if let (Ok(c), Ok(x), Ok(y)) = (
        u8::try_from(code),
        u8::try_from(col + 32),
        u8::try_from(row + 32),
    ) {
        out.extend_from_slice(&[0x1b, b'[', b'M', c, x, y]);
    }
}

fn paste(state: &State, text: &str, out: &mut Vec<u8>) {
    if state.mode(2004) {
        out.extend_from_slice(b"\x1b[200~");
        // No ESC: one pasted end marker, even assembled around a removed
        // one, would let the rest of the text out of the brackets.
        let mut buf = [0; 4];
        for c in text.chars().filter(|&c| c != '\x1b') {
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
        out.extend_from_slice(b"\x1b[201~");
    } else {
        out.extend_from_slice(text.replace("\r\n", "\r").replace('\n', "\r").as_bytes());
    }
}

/// Whether the program reports the mouse; without it, a host uses the mouse
/// itself, for selection and scrolling back.
pub(crate) fn mouse_tracking(state: &State) -> bool {
    tracking(state).is_some()
}

/// The answer to the OSC 52 clipboard read `query` (the bytes of
/// `Signal::ClipboardRead`) with `contents`. Without a participant in
/// control, a host answers with empty contents.
pub fn clipboard_reply(query: &[u8], contents: &[u8]) -> Vec<u8> {
    let mut out = b"\x1b]52;".to_vec();
    out.extend_from_slice(clipboard_targets(query));
    out.push(b';');
    out.extend_from_slice(base64_encode(contents).as_bytes());
    out.extend_from_slice(if query.ends_with(b"\x07") {
        b"\x07"
    } else {
        b"\x1b\\"
    });
    out
}

/// The selections an OSC 52 sequence names (`c`, `p`, `s`, ...; empty
/// means the default), from the bytes of `Signal::ClipboardRead` or
/// `Signal::ClipboardWrite`.
pub fn clipboard_targets(sequence: &[u8]) -> &[u8] {
    let body = sequence
        .strip_prefix(b"\x1b]52;")
        .or_else(|| sequence.strip_prefix(b"\x9d52;"))
        .unwrap_or_default();
    body.split(|&b| b == b';').next().unwrap_or_default()
}

/// The data an OSC 52 write (`Signal::ClipboardWrite`) puts on the
/// clipboard; `None` when it is not base64.
pub fn clipboard_contents(sequence: &[u8]) -> Option<Vec<u8>> {
    let mut fields = sequence.splitn(3, |&b| b == b';');
    let data = fields.nth(2)?;
    let data = data
        .strip_suffix(b"\x07")
        .or_else(|| data.strip_suffix(b"\x1b\\"))
        .or_else(|| data.strip_suffix(b"\x9c"))
        .unwrap_or(data);
    base64_decode(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::NoImageSource;
    use crate::term::tests::dims;
    use crate::term::{Output, Term};

    /// The state after a program sent `setup`.
    fn state(setup: &[u8]) -> State {
        let mut term = Term::new(dims(80, 24));
        term.feed(
            setup,
            &mut NoImageSource,
            &mut Output::default(),
            &mut |_| {},
        );
        term.state().clone()
    }

    fn encoded(state: &State, input: Input) -> Vec<u8> {
        let mut out = Vec::new();
        encode(state, &input, &mut out);
        out
    }

    const S: Modifiers = Modifiers::SHIFT;
    const A: Modifiers = Modifiers::ALT;
    const C: Modifiers = Modifiers::CTRL;
    const N: Modifiers = Modifiers::NONE;

    fn press(key: Key, mods: Modifiers, text: Option<&str>) -> Input {
        let mut event = KeyEvent::new(key, mods);
        event.text = text.map(str::to_owned);
        Input::Key(event)
    }

    fn with_kind(input: Input, kind: KeyKind) -> Input {
        let Input::Key(mut event) = input else {
            unreachable!()
        };
        event.kind = kind;
        Input::Key(event)
    }

    #[test]
    fn legacy_keys_follow_kittys_tables() {
        let s = state(b"");
        let key =
            |key: Key, mods: Modifiers, text: Option<&str>| encoded(&s, press(key, mods, text));
        // The example table of legacy text keys.
        let rows: [(char, &str, [&[u8]; 7]); 3] = [
            (
                'i',
                "I",
                [
                    b"i",
                    b"I",
                    b"\x1bi",
                    b"\t",
                    b"\x1bI",
                    b"\x1b\t",
                    b"\x1b[105;6u",
                ],
            ),
            (
                '3',
                "#",
                [
                    b"3",
                    b"#",
                    b"\x1b3",
                    b"\x1b",
                    b"\x1b#",
                    b"\x1b\x1b",
                    b"\x1b[51;6u",
                ],
            ),
            (
                ';',
                ":",
                [
                    b";",
                    b":",
                    b"\x1b;",
                    b";",
                    b"\x1b:",
                    b"\x1b;",
                    b"\x1b[59;6u",
                ],
            ),
        ];
        for (c, shifted, expected) in rows {
            let plain = c.to_string();
            let got = [
                key(Key::Char(c), N, Some(plain.as_str())),
                key(Key::Char(c), S, Some(shifted)),
                key(Key::Char(c), A, None),
                key(Key::Char(c), C, None),
                key(Key::Char(c), S | A, None),
                key(Key::Char(c), A | C, None),
                key(Key::Char(c), C | S, None),
            ];
            assert_eq!(
                got.map(|g| String::from_utf8(g).unwrap()),
                expected.map(|e| String::from_utf8(e.to_vec()).unwrap()),
                "{c}"
            );
        }
        // The C0 table.
        assert_eq!(key(Key::Backspace, C, None), b"\x08");
        assert_eq!(key(Key::Backspace, A | C, None), b"\x1b\x08");
        assert_eq!(key(Key::Tab, S, None), b"\x1b[Z");
        assert_eq!(key(Key::Tab, A | S, None), b"\x1b\x1b[Z");
        assert_eq!(key(Key::Char(' '), C, None), b"\0");
        assert_eq!(key(Key::Escape, A, None), b"\x1b\x1b");
        assert_eq!(key(Key::Enter, C | S | A, None), b"\x1b[13;8u");
        // Functional keys.
        assert_eq!(key(Key::Up, N, None), b"\x1b[A");
        assert_eq!(key(Key::Up, S, None), b"\x1b[1;2A");
        assert_eq!(key(Key::F(1), N, None), b"\x1bOP");
        assert_eq!(key(Key::F(1), C, None), b"\x1b[1;5P");
        assert_eq!(key(Key::F(3), S, None), b"\x1b[13;2~");
        assert_eq!(key(Key::F(5), N, None), b"\x1b[15~");
        assert_eq!(key(Key::Delete, N, None), b"\x1b[3~");
        assert_eq!(key(Key::Menu, N, None), b"\x1b[29~");
        assert_eq!(key(Key::F(13), N, None), b"\x1b[57376u");
        assert_eq!(key(Key::Char('a'), Modifiers::SUPER, None), b"\x1b[97;9u");
        assert_eq!(key(Key::Char('a'), Modifiers::CAPS_LOCK, Some("A")), b"A");
        // Keypad keys are their plain twins; locks are not encoded.
        assert_eq!(key(Key::KpDigit(5), Modifiers::NUM_LOCK, Some("5")), b"5");
        assert_eq!(key(Key::KpEnter, N, None), b"\r");
        assert_eq!(key(Key::LeftShift, S, None), b"");
        assert_eq!(
            encoded(
                &s,
                with_kind(press(Key::Char('a'), N, Some("a")), KeyKind::Release)
            ),
            b""
        );
        assert_eq!(
            encoded(
                &s,
                with_kind(press(Key::Char('a'), N, Some("a")), KeyKind::Repeat)
            ),
            b"a"
        );
    }

    #[test]
    fn cursor_key_mode_and_newline_mode_change_legacy_keys() {
        let s = state(b"\x1b[?1h\x1b[20h");
        let key = |key, mods| encoded(&s, press(key, mods, None));
        assert_eq!(key(Key::Up, N), b"\x1bOA");
        assert_eq!(key(Key::Home, N), b"\x1bOH");
        assert_eq!(key(Key::Up, C), b"\x1b[1;5A");
        assert_eq!(key(Key::Enter, N), b"\r\n");
    }

    #[test]
    fn disambiguated_keys_are_kitty_escape_codes() {
        let s = state(b"\x1b[?1h\x1b[>1u");
        let key =
            |key: Key, mods: Modifiers, text: Option<&str>| encoded(&s, press(key, mods, text));
        assert_eq!(key(Key::Escape, N, None), b"\x1b[27u");
        assert_eq!(key(Key::Char('c'), C, None), b"\x1b[99;5u");
        assert_eq!(key(Key::Char('a'), A, Some("a")), b"\x1b[97;3u");
        assert_eq!(key(Key::Char('a'), S, Some("A")), b"A");
        assert_eq!(
            key(Key::Char('a'), C | Modifiers::CAPS_LOCK, None),
            b"\x1b[97;5u"
        );
        assert_eq!(key(Key::Enter, N, None), b"\r");
        assert_eq!(key(Key::Enter, S, None), b"\x1b[13;2u");
        assert_eq!(key(Key::F(1), N, None), b"\x1b[P");
        assert_eq!(
            key(Key::Up, N, None),
            b"\x1b[A",
            "cursor key mode no longer applies"
        );
        assert_eq!(key(Key::Up, Modifiers::NUM_LOCK, None), b"\x1b[1;129A");
        assert_eq!(key(Key::KpEnter, N, None), b"\x1b[57414u");
        assert_eq!(key(Key::KpDigit(1), Modifiers::NUM_LOCK, Some("1")), b"1");
        // The alternate screen has its own flags.
        let alt = state(b"\x1b[>1u\x1b[?1049h");
        assert_eq!(encoded(&alt, press(Key::Escape, N, None)), b"\x1b");
    }

    #[test]
    fn event_types_alternates_and_text_follow_their_flags() {
        let events = state(b"\x1b[>3u");
        let release = |s: &State, key: Key, text: Option<&str>| {
            encoded(s, with_kind(press(key, N, text), KeyKind::Release))
        };
        assert_eq!(
            release(&events, Key::Enter, None),
            b"",
            "no release for Enter"
        );
        assert_eq!(
            release(&events, Key::Char('a'), Some("a")),
            b"",
            "text has none"
        );
        assert_eq!(release(&events, Key::Up, None), b"\x1b[1;1:3A");
        assert_eq!(
            encoded(
                &events,
                with_kind(press(Key::F(5), C, None), KeyKind::Repeat)
            ),
            b"\x1b[15;5:2~"
        );

        let all = state(b"\x1b[>11u");
        assert_eq!(
            encoded(&all, press(Key::Char('a'), N, Some("a"))),
            b"\x1b[97u"
        );
        assert_eq!(release(&all, Key::Char('a'), Some("a")), b"\x1b[97;1:3u");
        assert_eq!(release(&all, Key::Enter, None), b"\x1b[13;1:3u");
        assert_eq!(
            encoded(&all, press(Key::LeftShift, S, None)),
            b"\x1b[57441;2u"
        );

        let text = state(b"\x1b[>24u");
        assert_eq!(
            encoded(&text, press(Key::Char('a'), S, Some("A"))),
            b"\x1b[97;2;65u"
        );

        let alternates = state(b"\x1b[>12u");
        let mut event = KeyEvent::new(Key::Char('a'), S);
        (event.text, event.shifted, event.base) = (Some("A".into()), Some('A'), Some('a'));
        assert_eq!(encoded(&alternates, Input::Key(event)), b"\x1b[97:65;2u");
        let mut event = KeyEvent::new(Key::Char('\u{441}'), C);
        event.base = Some('c');
        assert_eq!(encoded(&alternates, Input::Key(event)), b"\x1b[1089::99;5u");
    }

    fn click(kind: MouseKind, button: Option<MouseButton>, mods: Modifiers) -> Input {
        Input::Mouse(MouseEvent::new(kind, button, (4, 2), (40, 30), mods))
    }

    #[test]
    fn the_mouse_is_reported_as_the_program_asked() {
        let left = Some(MouseButton::Left);
        let none = state(b"");
        assert_eq!(encoded(&none, click(MouseKind::Press, left, N)), b"");

        let sgr = state(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            encoded(&sgr, click(MouseKind::Press, left, N)),
            b"\x1b[<0;5;3M"
        );
        assert_eq!(
            encoded(&sgr, click(MouseKind::Release, left, N)),
            b"\x1b[<0;5;3m"
        );
        assert_eq!(encoded(&sgr, click(MouseKind::Motion, left, N)), b"");
        let wheel = click(MouseKind::Press, Some(MouseButton::WheelUp), C);
        assert_eq!(encoded(&sgr, wheel), b"\x1b[<80;5;3M");

        let drag = state(b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(
            encoded(&drag, click(MouseKind::Motion, left, N)),
            b"\x1b[<32;5;3M"
        );
        assert_eq!(encoded(&drag, click(MouseKind::Motion, None, N)), b"");
        let any = state(b"\x1b[?1003h\x1b[?1006h");
        assert_eq!(
            encoded(&any, click(MouseKind::Motion, None, S)),
            b"\x1b[<39;5;3M"
        );
        let pixels = state(b"\x1b[?1000h\x1b[?1016h");
        assert_eq!(
            encoded(&pixels, click(MouseKind::Press, left, N)),
            b"\x1b[<0;41;31M"
        );

        let x10 = state(b"\x1b[?1000h");
        assert_eq!(
            encoded(&x10, click(MouseKind::Press, left, S)),
            b"\x1b[M$%#"
        );
        assert_eq!(
            encoded(&x10, click(MouseKind::Release, left, N)),
            b"\x1b[M#%#"
        );
        let far = Input::Mouse(MouseEvent::new(MouseKind::Press, left, (300, 2), (0, 0), N));
        assert_eq!(encoded(&x10, far.clone()), b"", "out of the byte range");
        let urxvt = state(b"\x1b[?1000h\x1b[?1015h");
        assert_eq!(encoded(&urxvt, far), b"\x1b[32;301;3M");

        let scroll = state(b"\x1b[?1049h\x1b[?1007h");
        let up = click(MouseKind::Press, Some(MouseButton::WheelUp), N);
        assert_eq!(encoded(&scroll, up.clone()), b"\x1b[A");
        assert_eq!(
            encoded(&state(b"\x1b[?1049h\x1b[?1007h\x1b[?1h"), up),
            b"\x1bOA"
        );
    }

    #[test]
    fn pastes_focus_and_clipboard_answers() {
        let plain = state(b"");
        let paste = |s: &State, text: &str| encoded(s, Input::Paste(text.into()));
        assert_eq!(paste(&plain, "a\nb\r\nc"), b"a\rb\rc");
        let bracketed = state(b"\x1b[?2004h");
        assert_eq!(
            paste(&bracketed, "x\x1b[201~y\n"),
            b"\x1b[200~x[201~y\n\x1b[201~"
        );
        // Removing the inner marker alone would assemble the outer one.
        assert_eq!(
            paste(&bracketed, "a\x1b[20\x1b[201~1~b"),
            b"\x1b[200~a[20[201~1~b\x1b[201~"
        );
        assert_eq!(encoded(&plain, Input::Focus(true)), b"");
        let focus = state(b"\x1b[?1004h");
        assert_eq!(encoded(&focus, Input::Focus(true)), b"\x1b[I");
        assert_eq!(encoded(&focus, Input::Focus(false)), b"\x1b[O");
        assert_eq!(
            clipboard_reply(b"\x1b]52;c;?\x07", b"hi"),
            b"\x1b]52;c;aGk=\x07"
        );
        assert_eq!(
            clipboard_reply(b"\x1b]52;;?\x1b\\", b""),
            b"\x1b]52;;\x1b\\"
        );
        let write = b"\x1b]52;cp;aGk=\x07";
        assert_eq!(clipboard_targets(write), b"cp");
        assert_eq!(clipboard_contents(write), Some(b"hi".to_vec()));
        assert_eq!(clipboard_contents(b"\x1b]52;c;!!\x1b\\"), None);
    }
}
