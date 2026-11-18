//! Deterministic VT streams for the property tests.

use std::io::Write;

use crate::term::Dimensions;

/// xorshift64.
pub(crate) struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    pub fn range(&mut self, from: u64, to: u64) -> u64 {
        from + self.below(to - from + 1)
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

const WORDS: [&str; 10] = [
    "alpha",
    "beta",
    "gamma",
    "lorem",
    "ipsum",
    "x",
    "hello",
    "zeughaus",
    "gmerkt",
    "0123456789",
];

/// About `len` bytes of the vocabulary below, for a screen of `dims`. REP is
/// left out: the character it repeats is not part of the restorable state.
pub(crate) fn stream(rng: &mut Rng, len: usize, dims: Dimensions) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 256);
    while out.len() < len {
        token(rng, dims, &mut out);
    }
    out
}

fn token(rng: &mut Rng, dims: Dimensions, out: &mut Vec<u8>) {
    let (rows, cols) = (dims.rows as u64, dims.cols as u64);
    let n = rng.below(256);
    let c = rng.below(256);
    let (r, g, b) = (rng.below(256), rng.below(256), rng.below(256));
    let w = &mut *out;
    let _ = match rng.below(40) {
        0..=7 => write!(w, "{} ", rng.pick(&WORDS)),
        8..=10 => write!(w, "\r\n"),
        11 => write!(w, "\r"),
        12 => write!(w, "\x08"),
        13 => write!(w, "\t"),
        14 => {
            let k = rng.range(40, 200);
            (0..k).for_each(|i| w.push(b'a' + (i % 26) as u8));
            Ok(())
        }
        15 | 16 => {
            let sgr = [
                "\x1b[0m".to_owned(),
                "\x1b[1m".to_owned(),
                "\x1b[2;3m".to_owned(),
                "\x1b[4m".to_owned(),
                format!("\x1b[4:{}m", n % 6),
                "\x1b[21m".to_owned(),
                "\x1b[5;7m".to_owned(),
                "\x1b[6;8m".to_owned(),
                "\x1b[9;53m".to_owned(),
                "\x1b[22;23;24;25;27;28;29;55m".to_owned(),
                format!("\x1b[{}m", 30 + n % 8),
                format!("\x1b[{}m", 90 + n % 8),
                format!("\x1b[{}m", 40 + n % 8),
                format!("\x1b[{}m", 100 + n % 8),
                format!("\x1b[38;5;{c}m"),
                format!("\x1b[38:5:{c}m"),
                format!("\x1b[48;2;{r};{g};{b}m"),
                format!("\x1b[48:2::{r}:{g}:{b}m"),
                format!("\x1b[38:2:{r}:{g}:{b}m"),
                format!("\x1b[58;2;{r};{g};{b}m"),
                format!("\x1b[58:5:{c}m"),
                "\x1b[59m".to_owned(),
                "\x1b[39;49m".to_owned(),
            ];
            write!(w, "{}", rng.pick(&sgr))
        }
        17 => match n % 3 {
            0 => write!(w, "\x1b]8;id=l{c};https://e.x/{c}\x1b\\"),
            1 => write!(w, "\x1b]8;;https://e.x/a;b\x07"),
            _ => write!(w, "\x1b]8;;\x1b\\"),
        },
        18 => write!(w, "{}", rng.pick(&["日本", "🙂", "e\u{301}"])),
        19 => write!(
            w,
            "\x1b[{};{}H",
            rng.range(1, rows + 2),
            rng.range(1, cols + 2)
        ),
        20 => write!(w, "\x1b[{}J", rng.pick(&[0, 1, 2, 3])),
        21 => write!(w, "\x1b[{}K", rng.pick(&[0, 1, 2])),
        22 => match n % 3 {
            0 => write!(w, "\x1b[r"),
            _ => {
                let top = rng.range(1, rows);
                write!(w, "\x1b[{};{}r", top, rng.range(top, rows))
            }
        },
        23 => match n % 3 {
            0 => write!(w, "\x1b[?69l"),
            _ => {
                let left = rng.range(1, cols);
                write!(w, "\x1b[?69h\x1b[{};{}s", left, rng.range(left, cols))
            }
        },
        24 => write!(
            w,
            "{}",
            rng.pick(&[
                "\x1b[?6h", "\x1b[?6l", "\x1b[?7h", "\x1b[?7l", "\x1b[4h", "\x1b[4l", "\x1b[20h",
                "\x1b[20l",
            ])
        ),
        25 => write!(w, "{}", rng.pick(&["\x1bH", "\x1b[0g", "\x1b[3g"])),
        26 => write!(
            w,
            "{}",
            rng.pick(&[
                "\x1b(0", "\x1b(B", "\x1b)0", "\x1b)B", "\x0e", "\x0f", "\x1b(A", "qqx#",
            ])
        ),
        27 => write!(w, "{}", rng.pick(&["\x1b7", "\x1b8"])),
        28 => write!(
            w,
            "\x1b[?{}{}",
            rng.pick(&[1049, 47, 1, 2004, 1000, 1006, 2026, 7727]),
            rng.pick(&["h", "l"])
        ),
        29 => write!(w, "{}", rng.pick(&["\x1b[?2004s", "\x1b[?2004r"])),
        30 => write!(w, "{}", rng.pick(&["\x1b[>5u", "\x1b[<u", "\x1b[>4;2m"])),
        31 => {
            let osc = [
                format!("\x1b]0;title {c}\x07"),
                format!("\x1b]1;icon {c}\x1b\\"),
                format!("\x1b]2;window;{c}\x1b\\"),
                format!("\x1b]7;file://host/dir/{c}\x1b\\"),
                format!("\x1b]1337;SetUserVar=v{}=aGk{c}\x07", n % 4),
                "\x1b]4;1;rgb:ff/00/00\x1b\\".to_owned(),
                "\x1b]10;#123456\x07".to_owned(),
                "\x1b]104\x07".to_owned(),
            ];
            write!(w, "{}", rng.pick(&osc))
        }
        32 => write!(w, "\x1b[{}S", n % 4),
        33 => write!(w, "\x1b[{}T", n % 4),
        34 => write!(w, "{}", rng.pick(&["\x1bD", "\x1bM"])),
        35 => {
            let k = rng.below(11);
            w.extend_from_slice(b"\x1b#6");
            (0..k).for_each(|i| w.push(b'A' + i as u8));
            write!(w, "\r\n")
        }
        36 => write!(w, "\x1b_Ga=T,f=100,i={c};AAAA\x1b\\"),
        37 => write!(w, "\x1b]133;A\x1b\\"),
        38 => write!(
            w,
            "{}",
            rng.pick(&[
                "\x07",
                "\x1b]52;c;aGk=\x07",
                "\x1b[6n",
                "\x1b]9;done\x1b\\",
                "\x1b]4;1;?\x07"
            ])
        ),
        _ => write!(w, "{}{}", rng.pick(&WORDS), rng.pick(&WORDS)),
    };
}
