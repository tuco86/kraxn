//! A program's progress as ConEmu's OSC 9;4 reports it, which reaches every
//! view in the live bytes.

/// What the last OSC 9;4 said; percentages are at most 100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Normal(u8),
    Error(u8),
    Indeterminate,
    Paused(u8),
}

const START: &[u8] = b"\x1b]9;4;";

/// The last progress update in `bytes`: `Some(None)` cleared it, `None`
/// means there was none. The engine passes whole sequences only.
pub(crate) fn last(bytes: &[u8]) -> Option<Option<Progress>> {
    let mut found = None;
    let mut rest = bytes;
    while let Some(at) = rest.windows(START.len()).position(|w| w == START) {
        let body = &rest[at + START.len()..];
        let Some(end) = body.iter().position(|&b| b == 0x07 || b == 0x1b) else {
            break;
        };
        let mut fields = body[..end].split(|&b| b == b';');
        let state = fields.next().unwrap_or_default();
        let percent = fields
            .next()
            .and_then(|p| std::str::from_utf8(p).ok())
            .and_then(|p| p.parse::<u64>().ok())
            .map_or(0, |p| p.min(100) as u8);
        match state {
            b"0" => found = Some(None),
            b"1" => found = Some(Some(Progress::Normal(percent))),
            b"2" => found = Some(Some(Progress::Error(percent))),
            b"3" => found = Some(Some(Progress::Indeterminate)),
            b"4" => found = Some(Some(Progress::Paused(percent))),
            _ => {}
        }
        rest = &body[end..];
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_update_counts() {
        assert_eq!(
            last(b"a\x1b]9;4;1;42\x1b\\b\x1b]9;4;2;7\x07"),
            Some(Some(Progress::Error(7)))
        );
        assert_eq!(last(b"\x1b]9;4;0\x07"), Some(None));
        assert_eq!(last(b"x"), None);
    }
}
