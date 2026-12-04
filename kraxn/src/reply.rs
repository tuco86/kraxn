//! Answers to terminal queries, computed from the engine's model.

use std::fmt::Write;

use crate::encode::{Target, sgr_params};
use crate::term::State;

pub(crate) const DA1: &[u8] = b"\x1b[?62;4;22;52c";
pub(crate) const DA2: &[u8] = b"\x1b[>1;277;0c";
pub(crate) const DA3: &[u8] = b"\x1bP!|00000000\x1b\\";

/// DEC private modes DECRQM reports as set or reset; any other is unknown.
const KNOWN_MODES: [u16; 23] = [
    1, 5, 6, 7, 12, 25, 45, 47, 69, 80, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016, 1047, 1048,
    1049, 2004, 2026,
];

/// The cursor position as CPR reports it: relative to the margins under origin mode.
fn position(s: &State) -> (u32, u32) {
    if s.mode(6) {
        let left = if s.lr_mode() { s.left } else { 0 };
        (
            s.y.saturating_sub(s.top) as u32 + 1,
            s.x.saturating_sub(left) as u32 + 1,
        )
    } else {
        (s.y as u32 + 1, s.x as u32 + 1)
    }
}

/// DSR: `CSI n` or `CSI ? n`.
pub(crate) fn dsr(s: &State, private: bool, n: i64) -> Vec<u8> {
    let (r, c) = position(s);
    match (private, n) {
        (false, 5) => b"\x1b[0n".to_vec(),
        (false, 6) => format!("\x1b[{r};{c}R").into_bytes(),
        (true, 6) => format!("\x1b[?{r};{c};1R").into_bytes(),
        (true, 996) => {
            let [red, green, blue] = s.terminal.background.map(u32::from);
            let dark = (299 * red + 587 * green + 114 * blue) / 1000 < 128;
            format!("\x1b[?997;{}n", if dark { 1 } else { 2 }).into_bytes()
        }
        _ => Vec::new(),
    }
}

/// DECRQM for a DEC private mode.
pub(crate) fn decrqm_dec(s: &State, n: i64) -> Vec<u8> {
    let state = match u16::try_from(n) {
        Ok(47 | 1047 | 1049) => 2 - s.alt_active as u8,
        Ok(1048) => 2,
        Ok(m) if KNOWN_MODES.contains(&m) => 2 - s.mode(m) as u8,
        _ => 0,
    };
    format!("\x1b[?{n};{state}$y").into_bytes()
}

/// DECRQM for an ANSI mode.
pub(crate) fn decrqm_ansi(s: &State, n: i64) -> Vec<u8> {
    let state = match n {
        4 => 2 - s.ansi_insert as u8,
        20 => 2 - s.ansi_newline as u8,
        _ => 0,
    };
    format!("\x1b[{n};{state}$y").into_bytes()
}

pub(crate) fn xtversion() -> Vec<u8> {
    format!("\x1bP>|kraxn {}\x1b\\", crate::VERSION).into_bytes()
}

/// The kitty keyboard flags on top of the active screen's stack.
pub(crate) fn kitty_flags(s: &State) -> Vec<u8> {
    let flags = s.kitty[s.alt_active as usize].last().copied().unwrap_or(0);
    format!("\x1b[?{flags}u").into_bytes()
}

/// XTWINOPS reports; empty for every other operation.
pub(crate) fn window(s: &State, op: i64) -> Vec<u8> {
    let (cw, ch) = (s.terminal.cell_width as u32, s.terminal.cell_height as u32);
    let (cols, rows) = (s.cols as u32, s.rows as u32);
    match op {
        14 => format!("\x1b[4;{};{}t", rows * ch, cols * cw),
        16 => format!("\x1b[6;{ch};{cw}t"),
        18 => format!("\x1b[8;{rows};{cols}t"),
        19 => format!("\x1b[9;{rows};{cols}t"),
        _ => String::new(),
    }
    .into_bytes()
}

/// iTerm2's `OSC 1337 ; ReportCellSize=height;width` in points, ended by
/// `term`. Without a scale factor the points are the cell's pixels.
pub(crate) fn iterm_cell_size(s: &State, term: &[u8]) -> Vec<u8> {
    let (cw, ch) = (s.terminal.cell_width, s.terminal.cell_height);
    let mut out = format!("\x1b]1337;ReportCellSize={ch}.0;{cw}.0").into_bytes();
    out.extend_from_slice(term);
    out
}

/// XTSMGRAPHICS `CSI ? Pi ; Pa S`.
pub(crate) fn graphics(s: &State, item: i64, action: i64) -> Vec<u8> {
    let (cw, ch) = (s.terminal.cell_width as u32, s.terminal.cell_height as u32);
    match (item, action) {
        (1, 1 | 4) => "\x1b[?1;0;256S".to_owned(),
        (2, 1 | 4) => format!("\x1b[?2;0;{};{}S", s.cols as u32 * cw, s.rows as u32 * ch),
        _ => format!("\x1b[?{item};3;0S"),
    }
    .into_bytes()
}

/// DECRQSS for the setting named by `data`.
pub(crate) fn decrqss(s: &State, data: &[u8]) -> Vec<u8> {
    let value = match data {
        b"m" => format!("{}m", sgr_params(&s.pen, &Target::FULL).join(";")),
        b"r" => format!("{};{}r", s.top + 1, s.bottom),
        b"s" => format!("{};{}s", s.left + 1, s.right),
        b" q" => format!("{} q", s.cursor_shape),
        b"\"p" => "62;1\"p".to_owned(),
        b"\"q" => "0\"q".to_owned(),
        _ => return b"\x1bP0$r\x1b\\".to_vec(),
    };
    format!("\x1bP1$r{value}\x1b\\").into_bytes()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    })
}

fn unhex(hex: &[u8]) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    hex.chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

/// Names one XTGETTCAP answers; the rest of a longer query goes unanswered.
const TERMCAP_NAMES: usize = 64;
/// The longest name XTGETTCAP echoes, decoded.
const TERMCAP_NAME: usize = 64;

/// XTGETTCAP for the `;`-separated hex names in `data`. A name is echoed
/// only as valid hex this engine writes itself, so a reply never carries
/// bytes of the query to the PTY.
pub(crate) fn xtgettcap(data: &[u8]) -> Vec<u8> {
    let mut out = String::new();
    for name in data.split(|&b| b == b';').take(TERMCAP_NAMES) {
        let Some(name) = unhex(name).filter(|n| n.len() <= TERMCAP_NAME) else {
            out.push_str("\x1bP0+r\x1b\\");
            continue;
        };
        let value = match &name[..] {
            b"TN" => Some("xterm-256color"),
            b"Co" | b"colors" => Some("256"),
            b"RGB" => Some("8/8/8"),
            _ => None,
        };
        let name = hex(&name);
        let _ = match value {
            Some(v) => write!(out, "\x1bP1+r{name}={}\x1b\\", hex(v.as_bytes())),
            None => write!(out, "\x1bP0+r{name}\x1b\\"),
        };
    }
    out.into_bytes()
}

/// A colour spec as X11 parses it: `rgb:h/h/h` with 1 to 4 hex digits per
/// channel, or `#` with 1 to 4 digits per channel keeping the high 8 bits.
pub(crate) fn parse_color(spec: &str) -> Option<[u8; 3]> {
    let digits = |s: &str| (1..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(rest) = spec.strip_prefix("rgb:") {
        let parts: Vec<&str> = rest.split('/').collect();
        let [r, g, b] = parts[..] else { return None };
        let scale = |s: &str| -> Option<u8> {
            if !digits(s) {
                return None;
            }
            let v = u32::from_str_radix(s, 16).ok()?;
            let max = (1u32 << (4 * s.len())) - 1;
            Some((v * 255 / max) as u8)
        };
        return Some([scale(r)?, scale(g)?, scale(b)?]);
    }
    let hex = spec.strip_prefix('#')?;
    if hex.is_empty() || !hex.len().is_multiple_of(3) || hex.len() > 12 {
        return None;
    }
    let n = hex.len() / 3;
    let channel = |k: usize| -> Option<u8> {
        let s = &hex[k * n..(k + 1) * n];
        if !digits(s) {
            return None;
        }
        let v = u32::from_str_radix(s, 16).ok()?;
        Some(match n {
            1 => v << 4,
            m => v >> (4 * (m - 2)),
        } as u8)
    };
    Some([channel(0)?, channel(1)?, channel(2)?])
}

/// Palette entry `i` before any OSC 4: the terminal's 16 colours, the
/// 6x6x6 cube and the grey ramp.
fn default_palette(s: &State, i: u8) -> [u8; 3] {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match i {
        0..=15 => s.terminal.palette[i as usize],
        16..=231 => {
            let k = (i - 16) as usize;
            [LEVELS[k / 36], LEVELS[k / 6 % 6], LEVELS[k % 6]]
        }
        _ => {
            let v = 8 + 10 * (i - 232);
            [v, v, v]
        }
    }
}

pub(crate) fn palette_color(s: &State, i: u8) -> [u8; 3] {
    s.palette
        .get(&i)
        .and_then(|spec| parse_color(spec))
        .unwrap_or_else(|| default_palette(s, i))
}

/// OSC 10..=19: the stored spec, else the terminal's colour for 10, 11 and 12.
pub(crate) fn dynamic_color(s: &State, n: u8) -> Option<[u8; 3]> {
    let fallback = match n {
        10 => Some(s.terminal.foreground),
        11 => Some(s.terminal.background),
        12 => Some(s.terminal.cursor),
        _ => None,
    };
    match s.dynamic.get(&n) {
        Some(spec) => parse_color(spec).or(fallback),
        None => fallback,
    }
}

/// `OSC code;rgb:rrrr/gggg/bbbb` with 16-bit channels, ended by `term`.
pub(crate) fn osc_color(code: &str, [r, g, b]: [u8; 3], term: &[u8]) -> Vec<u8> {
    let c = |v: u8| v as u32 * 257;
    let mut out = format!("\x1b]{code};rgb:{:04x}/{:04x}/{:04x}", c(r), c(g), c(b)).into_bytes();
    out.extend_from_slice(term);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_specs_scale_to_8_bits() {
        assert_eq!(parse_color("rgb:f/8/0"), Some([255, 136, 0]));
        assert_eq!(parse_color("rgb:ffff/0000/8080"), Some([255, 0, 128]));
        assert_eq!(parse_color("#f80"), Some([0xf0, 0x80, 0]));
        assert_eq!(parse_color("#123456"), Some([0x12, 0x34, 0x56]));
        assert_eq!(parse_color("#123456789"), Some([0x12, 0x45, 0x78]));
        assert_eq!(parse_color("#1234abcd5678"), Some([0x12, 0xab, 0x56]));
        assert_eq!(parse_color("red"), None);
        assert_eq!(parse_color("rgb:1/2"), None);
    }
}
