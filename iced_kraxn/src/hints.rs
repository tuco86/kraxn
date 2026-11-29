//! Quick select: labels on what the view shows that one may want to copy
//! (links, paths, hashes, addresses, numbers), wezterm's patterns. Typing a
//! label copies its text, typing it in upper case pastes it.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::{Flags, Hyperlink};
use iced::keyboard::{Key, key::Named};
use regex::Regex;

use crate::pager::ViewLine;
use crate::select::push_cell;

/// What a key did in quick select.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hint {
    /// A label is partly typed, or the key meant nothing.
    Pending,
    /// A lower-case label: the text to copy.
    Copy(String),
    /// An upper-case label: the text to paste into the program.
    Paste(String),
    Cancelled,
}

const ALPHABET: &[u8] = b"asdfqwerzxcvjklmiuopghtybn";

/// wezterm's quick select patterns; a capture group 1 is the match.
const PATTERNS: &[&str] = &[
    r"\[[^\]]*\]\(([^)\s]+)\)",
    r#"\b(?:https?|ftp|file|ssh|git)://[^\s<>"'\x60]+"#,
    r"--- a/(\S+)",
    r"\+\+\+ b/(\S+)",
    r"sha256:([0-9a-f]{64})",
    r"(?:[.\w\-@~]+)?(?:/+[.\w\-@]+)+",
    r"#[0-9a-fA-F]{6}\b",
    r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
    r"\b[0-9a-f]{7,40}\b",
    r"\b\d{1,3}(?:\.\d{1,3}){3}(?::\d{1,5})?\b",
    r"[a-f0-9:]+:+[a-f0-9:]+[%\w\d]+",
    r"\b0x[0-9a-fA-F]+\b",
    r"\b[0-9]{4,}\b",
];

/// The URL pattern, whose end is trimmed of punctuation.
const URL: usize = 1;

static REGEXES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    PATTERNS
        .iter()
        .map(|p| Regex::new(p).expect("quick select pattern"))
        .collect()
});

/// One match on the view.
struct Match {
    text: String,
    label: String,
    /// View line and column of every cell, the first one first.
    cells: Vec<(usize, usize)>,
}

pub(crate) struct Hints {
    matches: Vec<Match>,
    typed: String,
    paste: bool,
}

/// A run of view lines the terminal wrapped into one: its text, and per
/// char its byte offset, view line and column.
struct Logical {
    text: String,
    cells: Vec<(usize, usize, usize)>,
}

impl Hints {
    /// The matches `lines` show; `None` without any.
    pub fn new(lines: &[ViewLine<'_>]) -> Option<Self> {
        let mut found = links(lines);
        let mut taken: HashSet<(usize, usize)> = found
            .iter()
            .flat_map(|(_, cells)| cells.iter().copied())
            .collect();
        let mut candidates = Vec::new();
        for logical in logical_lines(lines) {
            candidates.extend(regex_matches(&logical));
        }
        // Earlier first; at the same start the longer one.
        candidates.sort_by_key(|(text, cells)| (cells[0], std::cmp::Reverse(text.len())));
        for (text, cells) in candidates {
            if cells.iter().any(|c| taken.contains(c)) {
                continue;
            }
            taken.extend(cells.iter().copied());
            found.push((text, cells));
        }
        // Labels count from the bottom line up, left to right.
        found.sort_by_key(|(_, cells)| (std::cmp::Reverse(cells[0].0), cells[0].1));
        let mut order: Vec<&str> = Vec::new();
        for (text, _) in &found {
            if !order.contains(&text.as_str()) {
                order.push(text);
            }
        }
        let labels: HashMap<String, String> = order
            .iter()
            .take(ALPHABET.len() * ALPHABET.len())
            .enumerate()
            .map(|(i, text)| ((*text).to_owned(), label(i, order.len())))
            .collect();
        let matches: Vec<Match> = found
            .into_iter()
            .filter_map(|(text, cells)| {
                let label = labels.get(&text)?.clone();
                Some(Match { text, label, cells })
            })
            .collect();
        (!matches.is_empty()).then_some(Self {
            matches,
            typed: String::new(),
            paste: false,
        })
    }

    /// Takes a key: a whole label ends quick select.
    pub fn key(&mut self, key: &Key) -> Hint {
        match key.as_ref() {
            Key::Named(Named::Escape) => Hint::Cancelled,
            Key::Named(Named::Backspace) => {
                self.typed.pop();
                Hint::Pending
            }
            Key::Character(c) => {
                let Some(c) = c.chars().next() else {
                    return Hint::Pending;
                };
                if c.is_uppercase() {
                    self.paste = true;
                }
                let typed: String = self.typed.chars().chain(c.to_lowercase()).collect();
                if self.matches.iter().any(|m| m.label.starts_with(&typed)) {
                    self.typed = typed;
                }
                match self.matches.iter().find(|m| m.label == self.typed) {
                    Some(m) if self.paste => Hint::Paste(m.text.clone()),
                    Some(m) => Hint::Copy(m.text.clone()),
                    None => Hint::Pending,
                }
            }
            _ => Hint::Pending,
        }
    }

    /// The matches whose label starts with what was typed: label and
    /// cells.
    pub fn shown(&self) -> impl Iterator<Item = (&str, &[(usize, usize)])> {
        self.matches
            .iter()
            .filter(|m| m.label.starts_with(&self.typed))
            .map(|m| (m.label.as_str(), m.cells.as_slice()))
    }
}

/// Label `i` of `n`: one letter for up to 26, else two.
fn label(i: usize, n: usize) -> String {
    let k = ALPHABET.len();
    let letters = if n <= k {
        vec![ALPHABET[i]]
    } else {
        vec![ALPHABET[i / k], ALPHABET[i % k]]
    };
    String::from_utf8(letters).expect("ASCII alphabet")
}

/// OSC 8 links: runs of cells on one view line with the same link, by URI.
fn links(lines: &[ViewLine<'_>]) -> Vec<(String, Vec<(usize, usize)>)> {
    let mut found: Vec<(String, Vec<(usize, usize)>)> = Vec::new();
    for (y, view) in lines.iter().enumerate() {
        let row = &view.term.grid()[view.line];
        let mut run: Option<(Hyperlink, usize)> = None;
        for x in 0..view.term.columns() {
            let link = row[Column(x)].hyperlink();
            if matches!((&run, &link), (Some((current, _)), Some(link)) if current == link) {
                continue;
            }
            if let Some((link, start)) = run.take() {
                found.push((link.uri().to_owned(), (start..x).map(|x| (y, x)).collect()));
            }
            run = link.map(|link| (link, x));
        }
        if let Some((link, start)) = run {
            let end = view.term.columns();
            found.push((
                link.uri().to_owned(),
                (start..end).map(|x| (y, x)).collect(),
            ));
        }
    }
    found
}

/// The view's lines, those the terminal wrapped joined.
fn logical_lines(lines: &[ViewLine<'_>]) -> Vec<Logical> {
    let mut out: Vec<Logical> = Vec::new();
    let mut joined = false;
    for (y, view) in lines.iter().enumerate() {
        if !joined {
            out.push(Logical {
                text: String::new(),
                cells: Vec::new(),
            });
        }
        let logical = out.last_mut().expect("pushed above");
        let row = &view.term.grid()[view.line];
        let cols = view.term.columns();
        for x in 0..cols {
            let start = logical.text.len();
            push_cell(&mut logical.text, &row[Column(x)], None);
            for (offset, _) in logical.text[start..].char_indices() {
                logical.cells.push((start + offset, y, x));
            }
        }
        joined = cols > 0
            && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE)
            && lines
                .get(y + 1)
                .is_some_and(|next| std::ptr::eq(next.term, view.term));
    }
    out
}

/// The matches of every pattern in `logical`: text and cells.
fn regex_matches(logical: &Logical) -> Vec<(String, Vec<(usize, usize)>)> {
    let mut out = Vec::new();
    for (i, regex) in REGEXES.iter().enumerate() {
        for caps in regex.captures_iter(&logical.text) {
            let Some(m) = caps.get(1).or_else(|| caps.get(0)) else {
                continue;
            };
            let mut text = m.as_str();
            if i == URL {
                text = text.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
                if text.ends_with(')') && !text.contains('(') {
                    text = &text[..text.len() - 1];
                }
            }
            if text.is_empty() {
                continue;
            }
            let range = m.start()..m.start() + text.len();
            let mut cells: Vec<(usize, usize)> = logical
                .cells
                .iter()
                .filter(|(offset, ..)| range.contains(offset))
                .map(|&(_, y, x)| (y, x))
                .collect();
            cells.dedup();
            out.push((text.to_owned(), cells));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::index::Line;
    use kraxn::Dimensions;

    use super::*;
    use crate::images::Images;
    use crate::pager::LineRef;
    use crate::restored;

    /// Matches and labels of `text` on a screen `cols` wide.
    fn hints(text: &str, cols: u16) -> Vec<(String, String)> {
        let (term, ..) = restored(text.as_bytes(), Dimensions { cols, rows: 2 });
        let images = Images::default();
        let lines: Vec<ViewLine<'_>> = (0..2)
            .map(|line| ViewLine {
                term: &term,
                images: &images,
                line: Line(line),
                at: LineRef::Live(line as usize),
            })
            .collect();
        let Some(hints) = Hints::new(&lines) else {
            return Vec::new();
        };
        hints
            .matches
            .into_iter()
            .map(|m| (m.text, m.label))
            .collect()
    }

    fn pair(text: &str, label: &str) -> (String, String) {
        (text.to_owned(), label.to_owned())
    }

    #[test]
    fn a_url_drops_trailing_punctuation() {
        let found = hints("see https://example.com/a. ok", 80);
        assert_eq!(found, [pair("https://example.com/a", "a")]);
    }

    #[test]
    fn labels_run_left_to_right() {
        let found = hints("commit deadbeef1 at /usr/lib/x", 80);
        assert_eq!(found, [pair("deadbeef1", "a"), pair("/usr/lib/x", "s")]);
    }

    #[test]
    fn more_than_26_texts_get_two_letters() {
        let numbers: Vec<String> = (1000..=1026).map(|n| n.to_string()).collect();
        let found = hints(&numbers.join(" "), 200);
        assert_eq!(found.len(), 27);
        assert_eq!(found[0], pair("1000", "aa"));
        assert_eq!(found[26], pair("1026", "sa"));
    }

    #[test]
    fn a_repeated_text_shares_its_label() {
        let found = hints("1234 5678 1234", 80);
        assert_eq!(
            found,
            [pair("1234", "a"), pair("5678", "s"), pair("1234", "a")]
        );
    }
}
