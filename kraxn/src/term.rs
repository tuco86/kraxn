//! The VT engine: a screen without scrollback that freezes the rows leaving it.
//!
//! Semantics follow xterm's ctlseqs; wezterm's terminal state decides edge
//! cases. Queries are answered from the model and never reach a terminal;
//! side effects come out as signals. Sequences not handled here pass through
//! as shared bytes and are absent after a restore.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;
use vtparse::{CsiParam, VTActor, VTParser};

use crate::cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, Intensity, LineKind, Placement, Underline,
};
use crate::grid::{Cell, Grid, Line, Text};
use crate::image::{ImageHash, ImageSource, Images, MAX_RGBA};
use crate::notify::Pending;
use crate::reply;

/// The longest sequence the engine collects: the base64 of the largest
/// image. A longer one is dropped from the byte past the limit up to its
/// terminator, as unknown sequences are.
pub(crate) const MAX_SEQUENCE: usize = MAX_RGBA.div_ceil(3) * 4;

/// Titles XTWINOPS 22 keeps, as xterm; a push past it drops the oldest.
const TITLE_STACK: usize = 10;

/// Kitty keyboard flags kept per screen; a push past it drops the oldest.
const KEYBOARD_STACK: usize = 128;

/// OSC 133 marks kept per line; a mark past it drops the oldest.
const ANNOTATIONS_PER_LINE: usize = 64;

/// User variables kept. Past it a new name is not stored, though its
/// signal still goes out; known names still update.
const USER_VARS: usize = 1024;

/// The longest text an OSC that sets state may carry, in bytes: titles,
/// working directory, hyperlinks, colours, user variables. A longer one is
/// dropped whole, from the state and from every terminal.
pub(crate) const MAX_TEXT: usize = 4096;

/// A screen size in cells, from 1 to `Dimensions::MAX` on each side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Dimensions {
    pub cols: u16,
    pub rows: u16,
}

impl Dimensions {
    /// The largest screen: a screen's cells are held twice, primary and
    /// alternate, so a peer that names a size must not name any.
    pub const MAX: Dimensions = Dimensions {
        cols: 1024,
        rows: 512,
    };

    /// Whether both sides lie within 1 and `MAX`.
    pub fn is_valid(self) -> bool {
        (1..=Self::MAX.cols).contains(&self.cols) && (1..=Self::MAX.rows).contains(&self.rows)
    }
}

/// What the host knows about the terminals it shows: cell size in pixels and
/// colours. Queries for them are answered from here. New fields may come in
/// minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TerminalInfo {
    /// Pixels; at least 1.
    pub cell_width: u16,
    /// Pixels; at least 1.
    pub cell_height: u16,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
    /// ANSI colours 0..=15.
    pub palette: [[u8; 3]; 16],
}

impl Default for TerminalInfo {
    /// A 10x20 cell, xterm's palette, light grey on black.
    fn default() -> TerminalInfo {
        TerminalInfo {
            cell_width: 10,
            cell_height: 20,
            foreground: [229, 229, 229],
            background: [0, 0, 0],
            cursor: [229, 229, 229],
            palette: [
                [0, 0, 0],
                [205, 0, 0],
                [0, 205, 0],
                [205, 205, 0],
                [0, 0, 238],
                [205, 0, 205],
                [0, 205, 205],
                [229, 229, 229],
                [127, 127, 127],
                [255, 0, 0],
                [0, 255, 0],
                [255, 255, 0],
                [92, 92, 255],
                [255, 0, 255],
                [0, 255, 255],
                [255, 255, 255],
            ],
        }
    }
}

/// What the engine makes of bytes. A change to anything the engine derives
/// from PTY output (screen, rows, placements, replies, signals, `shared`)
/// bumps it: a replica replays the recorder's raw log and refuses keyframes
/// of another version, whose replay could differ from the recorder's.
pub(crate) const ENGINE_VERSION: u32 = 5;

/// What one call of PTY output produced. New fields may come in minor
/// versions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Output {
    /// Goes to every attached terminal.
    pub shared: Vec<u8>,
    /// Answers to queries; goes to the PTY.
    pub reply: Vec<u8>,
    pub signals: Vec<Signal>,
}

impl Output {
    /// Empties every field, keeping their allocations.
    pub fn clear(&mut self) {
        self.shared.clear();
        self.reply.clear();
        self.signals.clear();
    }
}

/// What the program said about itself that names its session: titles,
/// working directory and user variables, as the screen holds them. New
/// fields may come in minor versions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    pub title: String,
    pub icon: String,
    /// OSC 7, as received.
    pub cwd: Option<String>,
    /// OSC 1337 SetUserVar: name to value as received (base64).
    pub user_vars: BTreeMap<String, String>,
}

/// A side effect for the host, which may show no terminal at all. New
/// variants may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Signal {
    /// The new titles after OSC 0, 1, 2 or a title pop.
    Title { window: String, icon: String },
    /// OSC 7, as received.
    Cwd(String),
    /// OSC 1337 SetUserVar; `value` as received (base64).
    UserVar { name: String, value: String },
    /// OSC 9;4, also in `shared`.
    Progress { bytes: Vec<u8> },
    /// BEL, not in `shared`.
    Bell,
    /// OSC 9, OSC 777 `notify` and OSC 99, decoded; not in `shared`.
    /// `title` is never empty.
    Notification { title: String, body: String },
    /// OSC 52 with data, not in `shared`.
    ClipboardWrite { bytes: Vec<u8> },
    /// OSC 52 with `?`, not in `shared`. The host forwards it to the terminal
    /// the user is at; that terminal's answer goes to the PTY. Forwarding it
    /// lets the program read the user's clipboard: gate it per session or
    /// ask the user, as terminals do.
    ClipboardRead { bytes: Vec<u8> },
    /// A new placement, as the end of the output call left it. `line` is the
    /// screen line of its lowest row still on the screen `alternate` names,
    /// and `row` is that row: 0 unless rows scrolled off the top. A
    /// placement that left its screen within the same call is not reported,
    /// and neither is its removal. The image's WebP bytes come from
    /// `Reader::image`.
    ImagePlaced {
        placement: Placement,
        line: u16,
        row: u16,
        alternate: bool,
    },
    /// A placement left the screens: deleted, replaced, or overwritten by text.
    ImageRemoved { placement: u64 },
    /// From a replica only: its screen started anew from a keyframe that
    /// does not continue the output it replayed, as when it caught up past
    /// compaction. Live output before it is missing: viewers restore again.
    Restarted,
}

/// A signal that carries the raw bytes of its sequence, known only once the sequence ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Raw {
    Progress,
    ClipboardWrite,
    ClipboardRead,
}

impl Raw {
    fn signal(self, bytes: Vec<u8>) -> Signal {
        match self {
            Raw::Progress => Signal::Progress { bytes },
            Raw::ClipboardWrite => Signal::ClipboardWrite { bytes },
            Raw::ClipboardRead => Signal::ClipboardRead { bytes },
        }
    }
}

pub(crate) enum Effect<'a> {
    /// A transfer produced an image this engine has not reported yet, as
    /// lossless WebP.
    Image(ImageHash, &'a [u8]),
    /// A new placement; it comes before any row that shows it.
    Placement(&'a Placement),
    /// The image source answered a read with these bytes, or failed (`None`).
    Resolved(Option<Vec<u8>>),
    /// A line left the primary screen; `at` is the input index after the
    /// byte that froze it, 0 for a resize or the end.
    Frozen { line: &'a Line, at: usize },
    /// The parser is in its ground state after input index `.0` (exclusive).
    Ground(usize, &'a State),
    /// ED 3 erased the scrollback. `placements_from` is the lowest
    /// placement id with a mark on either screen, else the next one.
    HistoryErased { placements_from: u64 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Charset {
    #[default]
    Ascii,
    Uk,
    DecSpecial,
}

/// What DECSC saves, per screen. The default is what DECRC restores when nothing was saved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    pub x: u16,
    pub y: u16,
    pub pending_wrap: bool,
    pub pen: Attrs,
    pub origin: bool,
    pub g0: Charset,
    pub g1: Charset,
    pub shift_out: bool,
}

/// Everything a keyframe needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub cols: u16,
    pub rows: u16,
    pub primary: Grid,
    pub alternate: Grid,
    pub alt_active: bool,
    pub x: u16,
    pub y: u16,
    pub pending_wrap: bool,
    pub cursor_shape: u8,
    pub pen: Attrs,
    pub g0: Charset,
    pub g1: Charset,
    pub shift_out: bool,
    /// Scroll region rows `[top, bottom)` and columns `[left, right)`.
    pub top: u16,
    pub bottom: u16,
    pub left: u16,
    pub right: u16,
    pub tabs: Vec<bool>,
    /// DECSC per screen: `[primary, alternate]`.
    pub saved: [Saved; 2],
    /// Every DEC private mode ever set or reset, by number. The screen
    /// switches (47, 1047, 1048, 1049) live in `alt_active` and `saved`.
    pub modes: BTreeMap<u16, bool>,
    pub ansi_insert: bool,
    pub ansi_newline: bool,
    pub app_keypad: bool,
    pub saved_modes: BTreeMap<u16, bool>,
    /// Kitty keyboard flag stack per screen.
    pub kitty: [Vec<u16>; 2],
    pub modify_other_keys: Option<u8>,
    pub window_title: String,
    pub icon_title: String,
    pub cwd: Option<String>,
    /// Name to base64 value, as received.
    pub user_vars: BTreeMap<String, String>,
    /// OSC 4 index to colour spec, as received.
    pub palette: BTreeMap<u8, String>,
    /// OSC 10..=19 to colour spec, as received.
    pub dynamic: BTreeMap<u8, String>,
    pub terminal: TerminalInfo,
    /// XTWINOPS 22 pushes `(window_title, icon_title)`, 23 pops.
    pub title_stack: Vec<(String, String)>,
    pub images: Images,
    /// The last graphic character printed, which REP repeats.
    pub last_char: Option<char>,
    /// Lines of the active screen where text was written or erased over a
    /// kitty layer: its rows there are restated before the next control or
    /// sequence, for viewers that keep images in their cells.
    pub touched_layers: BTreeSet<u16>,
    /// OSC 99 notifications whose chunks are still coming, by id.
    pub notifications: Vec<(String, Pending)>,
}

/// Modes whose effect lives outside `modes`; XTSAVE and XTRESTORE skip them.
const SCREEN_MODES: [u16; 6] = [6, 47, 69, 1047, 1048, 1049];

impl State {
    /// Titles, working directory and user variables.
    pub fn status(&self) -> Status {
        Status {
            title: self.window_title.clone(),
            icon: self.icon_title.clone(),
            cwd: self.cwd.clone(),
            user_vars: self.user_vars.clone(),
        }
    }

    pub fn new(dims: Dimensions) -> State {
        State {
            cols: dims.cols,
            rows: dims.rows,
            primary: Grid::new(dims.cols, dims.rows),
            alternate: Grid::new(dims.cols, dims.rows),
            alt_active: false,
            x: 0,
            y: 0,
            pending_wrap: false,
            cursor_shape: 0,
            pen: Attrs::default(),
            g0: Charset::Ascii,
            g1: Charset::Ascii,
            shift_out: false,
            top: 0,
            bottom: dims.rows,
            left: 0,
            right: dims.cols,
            tabs: default_tabs(dims.cols, 0, Vec::new()),
            saved: Default::default(),
            modes: BTreeMap::new(),
            ansi_insert: false,
            ansi_newline: false,
            app_keypad: false,
            saved_modes: BTreeMap::new(),
            kitty: Default::default(),
            modify_other_keys: None,
            window_title: String::new(),
            icon_title: String::new(),
            cwd: None,
            user_vars: BTreeMap::new(),
            palette: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            terminal: TerminalInfo::default(),
            title_stack: Vec::new(),
            images: Images::default(),
            last_char: None,
            touched_layers: BTreeSet::new(),
            notifications: Vec::new(),
        }
    }

    pub fn dims(&self) -> Dimensions {
        Dimensions {
            cols: self.cols,
            rows: self.rows,
        }
    }

    /// The stored value of DEC private mode `n`, else its default.
    pub fn mode(&self, n: u16) -> bool {
        self.modes.get(&n).copied().unwrap_or(matches!(n, 7 | 25))
    }

    pub fn lr_mode(&self) -> bool {
        self.mode(69)
    }

    pub fn grid(&self) -> &Grid {
        if self.alt_active {
            &self.alternate
        } else {
            &self.primary
        }
    }

    pub(crate) fn grid_mut(&mut self) -> &mut Grid {
        if self.alt_active {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    pub(crate) fn line_mut(&mut self) -> &mut Line {
        let y = self.y as usize;
        &mut self.grid_mut().lines[y]
    }

    fn screen(&self) -> usize {
        self.alt_active as usize
    }

    /// Whether every grid, tab stop, cursor and margin lies within the
    /// dimensions: what the engine indexes by without checking.
    pub(crate) fn fits(&self) -> bool {
        let (cols, rows) = (self.cols as usize, self.rows as usize);
        let grid =
            |g: &Grid| g.lines.len() == rows && g.lines.iter().all(|l| l.cells.len() == cols);
        self.cols >= 1
            && self.rows >= 1
            && grid(&self.primary)
            && grid(&self.alternate)
            && self.tabs.len() == cols
            && self.x < self.cols
            && self.y < self.rows
            && self.top < self.bottom
            && self.bottom <= self.rows
            && self.left < self.right
            && self.right <= self.cols
            && self
                .saved
                .iter()
                .all(|s| s.x < self.cols && s.y < self.rows)
    }
}

/// Stops every 8 columns from `from` on, keeping `old` below it.
pub(crate) fn default_tabs(cols: u16, from: u16, mut old: Vec<bool>) -> Vec<bool> {
    old.truncate(from as usize);
    old.extend((from..cols).map(|c| c != 0 && c % 8 == 0));
    old.truncate(cols as usize);
    old
}

/// Subparameter slots of a CSI sequence: vtparse passes at most 32
/// parameters and separators (`MAX_PARAMS`), which make at most 33 slots.
const CSI_SLOTS: usize = 33;

/// A CSI sequence split into private marker, intermediates and `;`-groups of
/// `:`-subparameters, without allocating.
struct Csi {
    private: Option<u8>,
    inter: [u8; CSI_SLOTS],
    inter_len: usize,
    values: [Option<i64>; CSI_SLOTS],
    /// Group `k` is `values[starts[k]..starts[k + 1]]`.
    starts: [u8; CSI_SLOTS + 1],
    /// The number of groups.
    len: usize,
}

impl Csi {
    fn parse(params: &[CsiParam]) -> Csi {
        let mut csi = Csi {
            private: None,
            inter: [0; CSI_SLOTS],
            inter_len: 0,
            values: [None; CSI_SLOTS],
            starts: [0; CSI_SLOTS + 1],
            len: 0,
        };
        // The open group ends at `values[slots - 1]`.
        let mut slots = 1;
        let mut any = false;
        for p in params {
            match *p {
                CsiParam::Integer(n) => {
                    csi.values[slots - 1] = Some(n);
                    any = true;
                }
                CsiParam::P(b';') => {
                    if slots < CSI_SLOTS {
                        csi.len += 1;
                        csi.starts[csi.len] = slots as u8;
                        slots += 1;
                    }
                    any = true;
                }
                CsiParam::P(b':') => {
                    if slots < CSI_SLOTS {
                        slots += 1;
                    }
                }
                CsiParam::P(b @ 0x3c..=0x3f) if !any && csi.private.is_none() => {
                    csi.private = Some(b)
                }
                CsiParam::P(b @ 0x20..=0x2f) => {
                    if csi.inter_len < CSI_SLOTS {
                        csi.inter[csi.inter_len] = b;
                        csi.inter_len += 1;
                    }
                }
                CsiParam::P(_) => {}
            }
        }
        if any {
            csi.len += 1;
            csi.starts[csi.len] = slots as u8;
        }
        csi
    }

    /// The number of `;`-groups.
    fn len(&self) -> usize {
        self.len
    }

    /// Group `k < len()` with its subparameters.
    fn group(&self, k: usize) -> &[Option<i64>] {
        &self.values[self.starts[k] as usize..self.starts[k + 1] as usize]
    }

    /// The first value of group `k`; `None` past the last group.
    fn first(&self, k: usize) -> Option<i64> {
        if k < self.len {
            self.values[self.starts[k] as usize]
        } else {
            None
        }
    }

    fn firsts(&self) -> impl Iterator<Item = Option<i64>> + '_ {
        (0..self.len).map(|k| self.values[self.starts[k] as usize])
    }

    fn inter(&self) -> &[u8] {
        &self.inter[..self.inter_len]
    }

    /// Parameter `i` as given, 0 when omitted.
    fn num(&self, i: usize) -> i64 {
        self.first(i).unwrap_or(0)
    }

    /// A count: omitted and 0 both mean 1; capped at `u16::MAX`.
    fn count(&self, i: usize) -> usize {
        self.num(i).clamp(1, u16::MAX as i64) as usize
    }
}

/// The kind of the DCS sequence in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dcs {
    /// DECRQSS.
    Status,
    /// XTGETTCAP.
    Termcap,
    /// With its parameters.
    Sixel(Vec<i64>),
    Other,
}

pub(crate) struct Engine {
    pub(crate) state: State,
    /// `None` passes the current sequence's bytes to `shared`; `Some` sends
    /// these bytes instead, nothing when empty.
    pub(crate) out_override: Option<Vec<u8>>,
    /// Bytes put into `shared` before the current sequence.
    pub(crate) inject: Vec<u8>,
    pub(crate) reply: Vec<u8>,
    pub(crate) signals: Vec<Signal>,
    /// A signal that carries the current sequence's raw bytes.
    raw: Option<Raw>,
    dcs: Dcs,
    /// Data of a DCS sequence the engine answers or decodes.
    dcs_data: Vec<u8>,
    /// Row and column the current sequence is anchored at, when it is an annotation.
    annotate: Option<(u16, u16)>,
    /// Lines that left the primary screen since the last effects went out.
    frozen: Vec<Line>,
    /// Lines whose allocations become the next blank lines.
    spare: Vec<Line>,
    /// Images this engine reported, so each is reported once.
    pub(crate) emitted: BTreeSet<ImageHash>,
    pub(crate) new_images: Vec<(ImageHash, Vec<u8>)>,
    pub(crate) new_placements: Vec<Placement>,
    /// Results of reads from the image source, oldest first.
    pub(crate) resolved: Vec<Option<Vec<u8>>>,
    /// The longest sequence collected, `MAX_SEQUENCE` but in tests.
    pub(crate) max_sequence: usize,
    /// ED 3 erased the scrollback since the last effects went out.
    history_erased: bool,
    /// The string sequence just dispatched ended at the ESC of `ESC \`.
    ended_at_esc: bool,
    /// The sequence just dispatched was a kitty graphics command.
    pub(crate) graphics: bool,
    /// The `at_micros` of the output being fed: a line notes it when it
    /// first gets a visible cell. Not part of the state.
    now: u64,
}

/// The parser's view of the engine for one input byte.
struct Actor<'a> {
    engine: &'a mut Engine,
    /// The input byte being parsed: the terminator when an OSC ends.
    byte: u8,
    source: &'a mut dyn ImageSource,
}

pub(crate) struct Term {
    parser: VTParser,
    engine: Engine,
    /// Bytes of a sequence the previous call left unfinished.
    carry: Vec<u8>,
    /// The previous call's carry while a call runs; empty between calls.
    held: Vec<u8>,
    /// The rest of a sequence past `max_sequence` is being dropped, up to
    /// its terminator.
    discarding: bool,
    /// A string sequence ended at the ESC of its `ESC \` and went out with
    /// a terminator of its own: the `ESC \` that follows goes nowhere.
    skip_st: bool,
    /// Prints runs of ASCII text and C0 controls without the parser; tests
    /// turn it off to compare with the parser path.
    bulk: bool,
}

impl Term {
    pub fn new(dims: Dimensions) -> Term {
        Term::from_state(State::new(dims))
    }

    pub fn from_state(state: State) -> Term {
        Term {
            parser: VTParser::new(),
            engine: Engine {
                state,
                out_override: None,
                inject: Vec::new(),
                reply: Vec::new(),
                signals: Vec::new(),
                raw: None,
                dcs: Dcs::Other,
                dcs_data: Vec::new(),
                annotate: None,
                frozen: Vec::new(),
                spare: Vec::new(),
                emitted: BTreeSet::new(),
                new_images: Vec::new(),
                new_placements: Vec::new(),
                resolved: Vec::new(),
                max_sequence: MAX_SEQUENCE,
                history_erased: false,
                ended_at_esc: false,
                graphics: false,
                now: 0,
            },
            carry: Vec::new(),
            held: Vec::new(),
            discarding: false,
            skip_st: false,
            bulk: true,
        }
    }

    pub fn state(&self) -> &State {
        &self.engine.state
    }

    /// The `at_micros` of the output that `feed` gets next.
    pub fn set_now(&mut self, at_micros: u64) {
        self.engine.now = at_micros;
    }

    /// Bytes of an unfinished sequence held for the next call.
    pub fn carry_len(&self) -> usize {
        self.carry.len()
    }

    /// True between sequences outside a chunked kitty upload: where a
    /// keyframe may be taken.
    pub fn at_ground(&self) -> bool {
        self.carry.is_empty() && !self.discarding && self.engine.state.images.upload.is_none()
    }

    pub fn set_terminal(&mut self, info: TerminalInfo) {
        self.engine.state.terminal = info;
    }

    /// Forgets that the images outside `keep` were reported, so the next
    /// transfer of one reports it again.
    pub fn retain_images(&mut self, keep: &BTreeSet<ImageHash>) {
        self.engine.emitted.retain(|h| keep.contains(h));
    }

    /// Forgets that the images in `gone` were reported, so the next
    /// transfer of one reports it again.
    pub fn forget_images(&mut self, gone: &BTreeSet<ImageHash>) {
        self.engine.emitted.retain(|h| !gone.contains(h));
    }

    /// Feeds PTY output; appends what terminals, the PTY and the host get to
    /// `out`. Kitty file and shared-memory transfers are read from `source`.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        source: &mut dyn ImageSource,
        out: &mut Output,
        sink: &mut dyn FnMut(Effect<'_>),
    ) {
        let first_signal = out.signals.len();
        std::mem::swap(&mut self.carry, &mut self.held);
        let prefix = &self.held;
        // The first sequence of this call began in an earlier one and owns `prefix`.
        let mut prefix_live = !prefix.is_empty();
        // Pending shared bytes: `prefix` when `run_has_prefix`, then `bytes[run_start..seq_start]`.
        let mut run_start = 0;
        let mut run_has_prefix = false;
        let mut seq_start = 0;
        let flush = |shared: &mut Vec<u8>, with_prefix: bool, tail: &[u8]| {
            if with_prefix {
                shared.extend_from_slice(prefix);
            }
            shared.extend_from_slice(tail);
        };
        let mut next = 0;
        while next < bytes.len() {
            let i = next;
            next += 1;
            let b = bytes[i];
            if self.discarding {
                match b {
                    0x1b => self.discarding = false,
                    0x07 | 0x9c => {
                        self.discarding = false;
                        (seq_start, run_start, run_has_prefix) = (i + 1, i + 1, false);
                        continue;
                    }
                    _ => {
                        (seq_start, run_start) = (i + 1, i + 1);
                        continue;
                    }
                }
            }
            if self.bulk && self.parser.is_ground() && is_bulk(b) {
                // Output between the chunks of a kitty upload ends it.
                self.engine.state.images.upload = None;
                debug_assert!(!prefix_live);
                let end = bytes[i..]
                    .iter()
                    .position(|&b| !is_bulk(b))
                    .map_or(bytes.len(), |n| i + n);
                let mut k = i;
                while k < end {
                    let used = if bytes[k] >= 0x20 {
                        let text_end = bytes[k..end]
                            .iter()
                            .position(|&b| b < 0x20)
                            .map_or(end, |n| k + n);
                        self.engine.print_ascii(&bytes[k..text_end])
                    } else {
                        self.engine.restate_layers();
                        self.engine.control(bytes[k]);
                        1
                    };
                    self.engine.emit_frozen(k + 1, sink);
                    if !self.engine.inject.is_empty() {
                        flush(&mut out.shared, run_has_prefix, &bytes[run_start..k]);
                        out.shared.append(&mut self.engine.inject);
                        run_start = k;
                        run_has_prefix = false;
                    }
                    out.signals.append(&mut self.engine.signals);
                    k += used;
                }
                seq_start = end;
                next = end;
                sink(Effect::Ground(end, &self.engine.state));
                continue;
            }
            // A control or the start of a sequence: where the stream restates
            // layers text overwrote, wherever the calls split it.
            if b < 0x20 && self.parser.is_ground() {
                self.engine.restate_layers();
            }
            let mut actor = Actor {
                engine: &mut self.engine,
                byte: b,
                source: &mut *source,
            };
            self.parser.parse_byte(b, &mut actor);
            for data in self.engine.resolved.drain(..) {
                sink(Effect::Resolved(data));
            }
            for (hash, webp) in self.engine.new_images.drain(..) {
                sink(Effect::Image(hash, &webp));
            }
            for placement in self.engine.new_placements.drain(..) {
                sink(Effect::Placement(&placement));
            }
            self.engine.emit_frozen(i + 1, sink);
            if std::mem::take(&mut self.engine.history_erased) {
                let placements_from = self
                    .engine
                    .state
                    .marked()
                    .first()
                    .copied()
                    .unwrap_or(self.engine.state.images.next_placement);
                sink(Effect::HistoryErased { placements_from });
            }
            // vtparse ends an OSC, DCS or APC at the ESC of its terminator; the
            // ESC begins what follows, the terminator or another sequence.
            let ended_at_esc = std::mem::take(&mut self.engine.ended_at_esc);
            if !self.parser.is_ground() && !ended_at_esc {
                let held = if prefix_live { prefix.len() } else { 0 };
                if i + 1 - seq_start + held > self.engine.max_sequence {
                    flush(
                        &mut out.shared,
                        run_has_prefix,
                        &bytes[run_start..seq_start],
                    );
                    self.parser = VTParser::new();
                    self.engine.abandon_sequence();
                    prefix_live = false;
                    run_has_prefix = false;
                    (seq_start, run_start) = (i + 1, i + 1);
                    self.discarding = true;
                }
                continue;
            }
            let end = if ended_at_esc { i } else { i + 1 };
            let sequence = || {
                let mut seq = Vec::new();
                if prefix_live {
                    seq.extend_from_slice(prefix);
                }
                seq.extend_from_slice(&bytes[seq_start..end]);
                if ended_at_esc {
                    seq.extend_from_slice(b"\x1b\\");
                }
                seq
            };
            if std::mem::take(&mut self.skip_st) && !ended_at_esc && sequence() == b"\x1b\\" {
                // The terminator of a sequence that went out whole.
                flush(
                    &mut out.shared,
                    run_has_prefix,
                    &bytes[run_start..seq_start],
                );
                (run_start, seq_start) = (end, end);
                (run_has_prefix, prefix_live) = (false, false);
                sink(Effect::Ground(end, &self.engine.state));
                continue;
            }
            self.skip_st = ended_at_esc;
            let e = &mut self.engine;
            if !std::mem::take(&mut e.graphics) {
                e.state.images.upload = None;
            }
            if let Some((y, col)) = e.annotate.take() {
                let bytes = sequence();
                let grid = e.state.grid_mut();
                if let Some(line) = grid.lines.get_mut(y as usize) {
                    if line.annotations.len() >= ANNOTATIONS_PER_LINE {
                        line.annotations.remove(0);
                    }
                    line.annotations.push(Annotation { col, bytes });
                }
            }
            if ended_at_esc || e.out_override.is_some() || !e.inject.is_empty() || e.raw.is_some() {
                flush(
                    &mut out.shared,
                    run_has_prefix,
                    &bytes[run_start..seq_start],
                );
                out.shared.append(&mut e.inject);
                let override_bytes = e.out_override.take();
                if let Some(raw) = e.raw.take() {
                    e.signals.push(raw.signal(sequence()));
                }
                match override_bytes {
                    Some(b) => out.shared.extend_from_slice(&b),
                    None => out.shared.extend_from_slice(&sequence()),
                }
                run_start = end;
                run_has_prefix = false;
            } else {
                run_has_prefix |= prefix_live;
            }
            out.reply.append(&mut e.reply);
            out.signals.append(&mut e.signals);
            prefix_live = false;
            seq_start = end;
            // Before the ESC the parser is not at ground: no keyframe there.
            if !ended_at_esc {
                sink(Effect::Ground(end, &self.engine.state));
            }
        }
        flush(
            &mut out.shared,
            run_has_prefix,
            &bytes[run_start..seq_start],
        );
        if prefix_live {
            // The sequence began in an earlier call and goes on: its bytes
            // stay where they are.
            std::mem::swap(&mut self.carry, &mut self.held);
        }
        self.carry.extend_from_slice(&bytes[seq_start..]);
        self.held.clear();
        self.engine
            .settle_placements(&mut out.signals, first_signal);
    }

    /// Applies a new window size without reflow; lines pushed off the top of
    /// the primary screen are frozen.
    pub fn resize(&mut self, dims: Dimensions, sink: &mut dyn FnMut(Effect<'_>)) {
        let s = &mut self.engine.state;
        if dims.cols != s.cols {
            let placed = &s.images.placed;
            for line in s.primary.lines.iter_mut().chain(&mut s.alternate.lines) {
                line.set_cols(dims.cols);
                line.images.retain(|m| {
                    placed
                        .get(&m.placement)
                        .is_some_and(|p| p.public.col < dims.cols)
                });
            }
            s.tabs = default_tabs(dims.cols, s.cols, std::mem::take(&mut s.tabs));
            s.cols = dims.cols;
        }
        if dims.rows < s.rows {
            let k = (s.y as usize + 1).saturating_sub(dims.rows as usize);
            for line in s.primary.lines.drain(..k) {
                sink(Effect::Frozen { line: &line, at: 0 });
            }
            s.alternate.lines.drain(..k);
            s.primary.lines.truncate(dims.rows as usize);
            s.alternate.lines.truncate(dims.rows as usize);
            s.y -= k as u16;
            for sv in &mut s.saved {
                sv.y = sv.y.saturating_sub(k as u16);
            }
        } else {
            for grid in [&mut s.primary, &mut s.alternate] {
                grid.lines
                    .resize(dims.rows as usize, Line::new(dims.cols, Color::Default));
            }
        }
        s.rows = dims.rows;
        s.top = 0;
        s.bottom = dims.rows;
        s.left = 0;
        s.right = dims.cols;
        s.x = s.x.min(dims.cols - 1);
        s.y = s.y.min(dims.rows - 1);
        s.pending_wrap = false;
        for sv in &mut s.saved {
            sv.x = sv.x.min(dims.cols - 1);
            sv.pending_wrap = false;
            sv.y = sv.y.min(dims.rows - 1);
        }
    }

    /// Ends the screen, as the end of a log does: the primary screen's
    /// lines from the top down to the last non-blank line or the cursor
    /// line, whichever is lower, freeze as if they scrolled off, image
    /// marks and all. The alternate screen never freezes.
    pub fn finish(&mut self, sink: &mut dyn FnMut(Effect<'_>)) {
        self.engine.finish();
        self.engine.emit_frozen(0, sink);
    }
}

const DEC_SPECIAL: [char; 32] = [
    '\u{a0}', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻',
    '─', '⎼', '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
];

/// Bytes the bulk path of `Term::feed` takes in the ground state: printable
/// ASCII and the controls BS, HT, LF, VT, FF and CR.
fn is_bulk(byte: u8) -> bool {
    matches!(byte, 0x20..=0x7e | 0x08..=0x0d)
}

fn charset_of(byte: u8) -> Option<Charset> {
    match byte {
        b'0' => Some(Charset::DecSpecial),
        b'A' => Some(Charset::Uk),
        b'B' => Some(Charset::Ascii),
        _ => None,
    }
}

pub(crate) fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// OSC parameters from `from` on, joined again with the `;` the parser split at.
pub(crate) fn joined(params: &[&[u8]], from: usize) -> String {
    params
        .get(from..)
        .unwrap_or_default()
        .iter()
        .map(|p| lossy(p))
        .collect::<Vec<_>>()
        .join(";")
}

impl Engine {
    /// Hands the frozen lines to `sink`, keeping up to a screen of their
    /// allocations as spare lines.
    fn emit_frozen(&mut self, at: usize, sink: &mut dyn FnMut(Effect<'_>)) {
        let keep = self.state.rows as usize;
        for line in self.frozen.drain(..) {
            sink(Effect::Frozen { line: &line, at });
            if self.spare.len() < keep {
                self.spare.push(line);
            }
        }
    }

    /// Keeps the current sequence from every terminal.
    pub(crate) fn drop_sequence(&mut self) {
        self.out_override = Some(Vec::new());
    }

    /// Forgets the sequence in progress, which went past `max_sequence`.
    fn abandon_sequence(&mut self) {
        self.out_override = None;
        self.inject.clear();
        self.raw = None;
        self.dcs = Dcs::Other;
        self.dcs_data = Vec::new();
        self.annotate = None;
    }

    /// Answers a query on the PTY; the query reaches no terminal.
    pub(crate) fn answer(&mut self, reply: &[u8]) {
        self.reply.extend_from_slice(reply);
        self.drop_sequence();
    }

    fn anchor(&mut self) {
        self.annotate = Some((self.state.y, self.state.x));
    }

    // Cursor bounds: the margins when the cursor is inside them, else the screen.

    pub(crate) fn right_bound(&self) -> u16 {
        let s = &self.state;
        if s.x < s.right { s.right } else { s.cols }
    }

    fn left_bound(&self) -> u16 {
        let s = &self.state;
        if s.x >= s.left { s.left } else { 0 }
    }

    /// Prints ASCII `text` as `put_char` would byte by byte, up to the end of
    /// the line; returns how many bytes it printed, at least 1. A wrap
    /// happens only before the first byte.
    fn print_ascii(&mut self, text: &[u8]) -> usize {
        let s = &self.state;
        let charset = if s.shift_out { s.g1 } else { s.g0 };
        if charset != Charset::Ascii || s.ansi_insert {
            self.put_char(text[0] as char);
            return 1;
        }
        if s.pending_wrap {
            if !s.mode(7) {
                // Without autowrap, every byte lands in the last column.
                if s.x + 1 >= self.right_bound() {
                    self.put_char(text[text.len() - 1] as char);
                    return text.len();
                }
                self.put_char(text[0] as char);
                return 1;
            }
            self.wrap();
        }
        let right = self.right_bound();
        let (x, y) = (self.state.x, self.state.y);
        let m = text.len().min((right - x) as usize);
        self.cells_changed(y, x, x + m as u16);
        let s = &mut self.state;
        let grid = if s.alt_active {
            &mut s.alternate
        } else {
            &mut s.primary
        };
        let line = &mut grid.lines[y as usize];
        line.put_ascii(x as usize, &text[..m], &s.pen);
        if line.first_at.is_none()
            && (s.pen != Attrs::DEFAULT || text[..m].iter().any(|&b| b != b' '))
        {
            line.first_at = Some(self.now);
        }
        s.last_char = Some(text[m - 1] as char);
        if x as usize + m >= right as usize {
            s.x = right - 1;
            s.pending_wrap = true;
        } else {
            s.x = x + m as u16;
            s.pending_wrap = false;
        }
        m
    }

    fn put_char(&mut self, c: char) {
        let s = &self.state;
        let charset = if s.shift_out { s.g1 } else { s.g0 };
        let c = match (charset, c) {
            (Charset::DecSpecial, '\x5f'..='\x7e') => DEC_SPECIAL[c as usize - 0x5f],
            (Charset::Uk, '#') => '£',
            _ => c,
        };
        let Some(width) = c.width() else { return };
        if width > 0 {
            self.state.last_char = Some(c);
        }
        if width == 0 {
            let s = &mut self.state;
            let mut x = if s.pending_wrap {
                s.x as usize
            } else if s.x > 0 {
                s.x as usize - 1
            } else {
                return;
            };
            let line = s.line_mut();
            if line.cells[x].width == 0 && x > 0 {
                x -= 1;
            }
            line.cells[x].text.push(c);
            line.written(self.now);
            return;
        }
        let width = width.min(2) as u16;
        let autowrap = self.state.mode(7);
        if self.state.pending_wrap && autowrap {
            self.wrap();
        }
        let mut right = self.right_bound();
        if width == 2 && self.state.x + 1 >= right {
            if !autowrap || right - self.left_bound() < 2 {
                return;
            }
            self.wrap();
            right = self.right_bound();
        }
        let (y, x) = (self.state.y, self.state.x);
        self.cells_changed(y, x, x.saturating_add(width));
        let s = &mut self.state;
        let x = s.x as usize;
        if s.ansi_insert {
            let bg = s.pen.bg;
            s.line_mut()
                .insert_blanks(x, width as usize, right as usize, bg);
        }
        let cell = Cell {
            text: Text::One(c),
            width: width as u8,
            attrs: s.pen.clone(),
        };
        let visible = !cell.is_default_blank();
        let line = s.line_mut();
        line.put(x, cell);
        if visible {
            line.written(self.now);
        }
        if s.x.saturating_add(width) >= right {
            s.x = right - 1;
            s.pending_wrap = true;
        } else {
            s.x += width;
            s.pending_wrap = false;
        }
    }

    /// Soft wrap: marks the line and continues at the left margin of the next one.
    fn wrap(&mut self) {
        let left = self.left_bound();
        self.state.line_mut().wrapped = true;
        self.state.x = left;
        self.linefeed();
    }

    pub(crate) fn linefeed(&mut self) {
        let s = &mut self.state;
        s.pending_wrap = false;
        if s.y + 1 == s.bottom {
            self.scroll_up(1);
        } else if s.y + 1 < s.rows {
            s.y += 1;
        }
    }

    fn carriage_return(&mut self) {
        self.state.x = self.left_bound();
        self.state.pending_wrap = false;
    }

    fn reverse_index(&mut self) {
        let s = &mut self.state;
        s.pending_wrap = false;
        if s.y == s.top {
            self.scroll_down(1);
        } else if s.y > 0 {
            s.y -= 1;
        }
    }

    /// Scrolls the scroll region up, freezing what leaves the primary screen at the top.
    fn scroll_up(&mut self, n: usize) {
        let s = &mut self.state;
        let freeze = !s.alt_active && s.top == 0 && s.left == 0 && s.right == s.cols;
        let (top, bottom, left, right, bg) = (s.top, s.bottom, s.left, s.right, s.pen.bg);
        if freeze {
            // The lines leaving go to `frozen` whole; spare lines take their place.
            let (cols, bottom) = (s.cols, bottom as usize);
            let lines = &mut s.primary.lines;
            let n = n.min(bottom);
            for line in &mut lines[..n] {
                let mut fresh = self.spare.pop().map_or_else(
                    || Line::new(cols, bg),
                    |mut l| {
                        l.reset(cols, bg);
                        l
                    },
                );
                std::mem::swap(line, &mut fresh);
                self.frozen.push(fresh);
            }
            lines[..bottom].rotate_left(n);
            return;
        }
        s.grid_mut().scroll_up(
            top as usize,
            bottom as usize,
            left as usize,
            right as usize,
            n,
            bg,
        );
    }

    fn scroll_down(&mut self, n: usize) {
        let s = &mut self.state;
        let (top, bottom, left, right, bg) = (s.top, s.bottom, s.left, s.right, s.pen.bg);
        s.grid_mut().scroll_down(
            top as usize,
            bottom as usize,
            left as usize,
            right as usize,
            n,
            bg,
        );
    }

    /// Freezes rows `0..=last non-blank` of the primary screen.
    fn freeze_screen(&mut self) {
        let s = &self.state;
        if s.alt_active {
            return;
        }
        if let Some(last) = s.primary.lines.iter().rposition(|l| !l.is_blank()) {
            for line in &s.primary.lines[..=last] {
                let mut copy = self
                    .spare
                    .pop()
                    .unwrap_or_else(|| Line::new(0, Color::Default));
                copy.copy_from(line);
                self.frozen.push(copy);
            }
        }
    }

    /// Moves the primary screen's lines from the top down to the last
    /// non-blank line or the cursor line, whichever is lower, to `frozen`,
    /// as scrolling them off would: the lines below move up, blank lines
    /// take the place of the frozen ones, and the cursor moves up with its
    /// line, which froze too.
    fn finish(&mut self) {
        let s = &mut self.state;
        if s.alt_active {
            return;
        }
        let last = s.primary.lines.iter().rposition(|l| !l.is_blank());
        let n = last.unwrap_or(0).max(s.y as usize) + 1;
        let cols = s.cols;
        for line in &mut s.primary.lines[..n] {
            let mut fresh = self.spare.pop().map_or_else(
                || Line::new(cols, Color::Default),
                |mut l| {
                    l.reset(cols, Color::Default);
                    l
                },
            );
            std::mem::swap(line, &mut fresh);
            self.frozen.push(fresh);
        }
        s.primary.lines.rotate_left(n);
        s.y = 0;
        s.saved[0].y = s.saved[0].y.saturating_sub(n as u16);
        // Only lines with image marks hold kitty layers, and they froze.
        s.touched_layers.clear();
    }

    fn tab_forward(&mut self, n: usize) {
        let end = self.right_bound() - 1;
        let s = &mut self.state;
        s.pending_wrap = false;
        for _ in 0..n.min(s.cols as usize) {
            s.x = (s.x + 1..end)
                .find(|&c| s.tabs[c as usize])
                .unwrap_or(end)
                .max(s.x);
        }
    }

    fn tab_backward(&mut self, n: usize) {
        let start = self.left_bound();
        let s = &mut self.state;
        s.pending_wrap = false;
        for _ in 0..n.min(s.cols as usize) {
            s.x = (start..s.x)
                .rev()
                .find(|&c| s.tabs[c as usize])
                .unwrap_or(start)
                .min(s.x);
        }
    }

    /// Moves to a row given relative to the origin (0-based).
    fn set_row(&mut self, row: i64) {
        let s = &mut self.state;
        let (lo, hi) = if s.mode(6) {
            (s.top as i64, s.bottom as i64 - 1)
        } else {
            (0, s.rows as i64 - 1)
        };
        s.y = (lo + row).clamp(lo, hi) as u16;
        s.pending_wrap = false;
    }

    /// Moves to a column given relative to the origin (0-based).
    fn set_col(&mut self, col: i64) {
        let s = &mut self.state;
        let (lo, hi) = if s.mode(6) {
            (s.left as i64, s.right as i64 - 1)
        } else {
            (0, s.cols as i64 - 1)
        };
        s.x = (lo + col).clamp(lo, hi) as u16;
        s.pending_wrap = false;
    }

    fn home(&mut self) {
        self.set_row(0);
        self.set_col(0);
    }

    fn save_cursor(&mut self) {
        let s = &mut self.state;
        let i = s.screen();
        s.saved[i] = Saved {
            x: s.x,
            y: s.y,
            pending_wrap: s.pending_wrap,
            pen: s.pen.clone(),
            origin: s.mode(6),
            g0: s.g0,
            g1: s.g1,
            shift_out: s.shift_out,
        };
    }

    fn restore_cursor(&mut self) {
        let s = &mut self.state;
        let sv = s.saved[s.screen()].clone();
        if s.mode(6) != sv.origin {
            s.modes.insert(6, sv.origin);
        }
        s.x = sv.x.min(s.cols - 1);
        s.y = sv.y.min(s.rows - 1);
        s.pending_wrap = sv.pending_wrap;
        // Like xterm's CursorRestore: under origin mode the position is
        // clamped into the scroll region.
        if sv.origin {
            let (x, y) = (
                s.x.clamp(s.left, s.right - 1),
                s.y.clamp(s.top, s.bottom - 1),
            );
            if (x, y) != (s.x, s.y) {
                (s.x, s.y, s.pending_wrap) = (x, y, false);
            }
        }
        s.pen = sv.pen;
        s.g0 = sv.g0;
        s.g1 = sv.g1;
        s.shift_out = sv.shift_out;
    }

    fn clear_grid(&mut self) {
        let s = &mut self.state;
        let (cols, bg) = (s.cols, s.pen.bg);
        for line in &mut s.grid_mut().lines {
            line.reset(cols, bg);
        }
    }

    fn set_dec_mode(&mut self, n: u16, on: bool) {
        match n {
            47 => self.state.alt_active = on,
            1047 => {
                if !on && self.state.alt_active {
                    self.clear_grid();
                }
                self.state.alt_active = on;
            }
            1048 => {
                if on {
                    self.save_cursor()
                } else {
                    self.restore_cursor()
                }
            }
            1049 => {
                if on && !self.state.alt_active {
                    self.save_cursor();
                    self.state.alt_active = true;
                    self.clear_grid();
                } else if !on && self.state.alt_active {
                    self.state.alt_active = false;
                    self.restore_cursor();
                }
            }
            _ => {
                self.state.modes.insert(n, on);
                match n {
                    6 => self.home(),
                    69 if !on => {
                        self.state.left = 0;
                        self.state.right = self.state.cols;
                    }
                    _ => {}
                }
            }
        }
    }

    fn erase_display(&mut self, mode: i64) {
        let s = &self.state;
        let (x, y, cols, rows) = (s.x, s.y, s.cols, s.rows);
        match mode {
            0 => {
                self.cells_changed(y, x, cols);
                (y + 1..rows).for_each(|l| self.cells_changed(l, 0, cols));
            }
            1 => {
                (0..y).for_each(|l| self.cells_changed(l, 0, cols));
                self.cells_changed(y, 0, x + 1);
            }
            _ => {}
        }
        let s = &mut self.state;
        let (x, y, cols, bg) = (s.x as usize, s.y as usize, s.cols, s.pen.bg);
        match mode {
            0 => {
                let lines = &mut s.grid_mut().lines;
                lines[y].erase(x, cols as usize, bg);
                lines[y].wrapped = false;
                for line in &mut lines[y + 1..] {
                    line.clear(bg);
                }
            }
            1 => {
                let lines = &mut s.grid_mut().lines;
                for line in &mut lines[..y] {
                    line.clear(bg);
                }
                lines[y].erase(0, x + 1, bg);
            }
            2 => {
                self.freeze_screen();
                self.clear_grid();
            }
            3 => self.history_erased = true,
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: i64) {
        let s = &self.state;
        let (x, y, cols) = (s.x, s.y, s.cols);
        match mode {
            0 => self.cells_changed(y, x, cols),
            1 => self.cells_changed(y, 0, x + 1),
            2 => self.cells_changed(y, 0, cols),
            _ => {}
        }
        let s = &mut self.state;
        let (x, cols, bg) = (s.x as usize, s.cols as usize, s.pen.bg);
        let line = s.line_mut();
        match mode {
            0 => {
                line.erase(x, cols, bg);
                line.wrapped = false;
            }
            1 => line.erase(0, x + 1, bg),
            2 => {
                line.erase(0, cols, bg);
                line.wrapped = false;
            }
            _ => {}
        }
    }

    fn insert_lines(&mut self, n: usize, delete: bool) {
        let s = &mut self.state;
        if s.y < s.top || s.y >= s.bottom || s.x < s.left || s.x >= s.right {
            return;
        }
        let (y, bottom, left, right, bg) = (s.y, s.bottom, s.left, s.right, s.pen.bg);
        let grid = s.grid_mut();
        let (y, bottom, left, right) = (y as usize, bottom as usize, left as usize, right as usize);
        if delete {
            grid.scroll_up(y, bottom, left, right, n, bg);
        } else {
            grid.scroll_down(y, bottom, left, right, n, bg);
        }
        s.x = s.left;
        s.pending_wrap = false;
    }

    fn sgr(&mut self, csi: &Csi) {
        let pen = &mut self.state.pen;
        if csi.len() == 0 {
            reset_pen(pen);
            return;
        }
        let mut i = 0;
        while i < csi.len() {
            let g = csi.group(i);
            match g[0].unwrap_or(0) {
                0 => reset_pen(pen),
                1 => pen.intensity = Intensity::Bold,
                2 => pen.intensity = Intensity::Half,
                3 => pen.italic = true,
                4 => {
                    pen.underline = match g.get(1).copied().flatten() {
                        None | Some(1) => Underline::Single,
                        Some(0) => Underline::None,
                        Some(2) => Underline::Double,
                        Some(3) => Underline::Curly,
                        Some(4) => Underline::Dotted,
                        Some(5) => Underline::Dashed,
                        Some(_) => pen.underline,
                    }
                }
                5 => pen.blink = Blink::Slow,
                6 => pen.blink = Blink::Rapid,
                7 => pen.reverse = true,
                8 => pen.invisible = true,
                9 => pen.strikethrough = true,
                21 => pen.underline = Underline::Double,
                22 => pen.intensity = Intensity::Normal,
                23 => pen.italic = false,
                24 => pen.underline = Underline::None,
                25 => pen.blink = Blink::None,
                27 => pen.reverse = false,
                28 => pen.invisible = false,
                29 => pen.strikethrough = false,
                n @ 30..=37 => pen.fg = Color::Indexed(n as u8 - 30),
                39 => pen.fg = Color::Default,
                n @ 40..=47 => pen.bg = Color::Indexed(n as u8 - 40),
                49 => pen.bg = Color::Default,
                53 => pen.overline = true,
                55 => pen.overline = false,
                59 => pen.underline_color = Color::Default,
                n @ 90..=97 => pen.fg = Color::Indexed(n as u8 - 90 + 8),
                n @ 100..=107 => pen.bg = Color::Indexed(n as u8 - 100 + 8),
                n @ (38 | 48 | 58) => {
                    let (color, used) = extended_color(csi, i);
                    i += used;
                    if let Some(color) = color {
                        match n {
                            38 => pen.fg = color,
                            48 => pen.bg = color,
                            _ => pen.underline_color = color,
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// `term` is the terminator the OSC ended with; replies end with it too.
    fn osc(&mut self, params: &[&[u8]], term: &[u8]) {
        let Some(cmd) = params
            .first()
            .and_then(|p| std::str::from_utf8(p).ok())
            .and_then(|p| p.parse::<u16>().ok())
        else {
            return;
        };
        let sets_state = matches!(cmd, 0..=2 | 4 | 7 | 8 | 10..=19)
            || (cmd == 1337 && params.get(1).is_some_and(|p| p.starts_with(b"SetUserVar=")));
        let text: usize = params[1..].iter().map(|p| p.len() + 1).sum();
        if sets_state && text > MAX_TEXT {
            return self.drop_sequence();
        }
        let s = &mut self.state;
        match cmd {
            0..=2 => {
                let title = joined(params, 1);
                if cmd != 2 {
                    s.icon_title = title.clone();
                }
                if cmd != 1 {
                    s.window_title = title;
                }
                self.signals.push(Signal::Title {
                    window: s.window_title.clone(),
                    icon: s.icon_title.clone(),
                });
            }
            4 => {
                // Sets pass on to terminals, queries are answered here.
                let (mut sets, mut query) = (Vec::new(), false);
                for pair in params[1..].chunks(2).filter(|c| c.len() == 2) {
                    let Ok(index) = lossy(pair[0]).parse::<u8>() else {
                        continue;
                    };
                    if pair[1] == b"?" {
                        query = true;
                        let rgb = reply::palette_color(s, index);
                        let code = format!("4;{index}");
                        self.reply
                            .extend_from_slice(&reply::osc_color(&code, rgb, term));
                    } else {
                        let spec = lossy(pair[1]);
                        let _ = write!(sets, "\x1b]4;{index};{spec}");
                        sets.extend_from_slice(term);
                        s.palette.insert(index, spec);
                    }
                }
                if query {
                    self.out_override = Some(sets);
                }
            }
            7 => {
                let cwd = joined(params, 1);
                s.cwd = Some(cwd.clone());
                self.signals.push(Signal::Cwd(cwd));
            }
            8 => {
                let uri = joined(params, 2);
                s.pen.hyperlink = (!uri.is_empty()).then(|| {
                    Arc::new(Hyperlink {
                        params: params.get(1).map(|p| lossy(p)).unwrap_or_default(),
                        uri,
                    })
                });
            }
            9 if params.get(1).copied() == Some(b"4") => self.raw = Some(Raw::Progress),
            // ConEmu's other OSC 9 commands (1 to 12) are no notifications.
            9 => {
                self.drop_sequence();
                let conemu = params
                    .get(1)
                    .and_then(|p| std::str::from_utf8(p).ok())
                    .and_then(|p| p.parse::<u8>().ok())
                    .is_some_and(|n| (1..=12).contains(&n));
                if !conemu {
                    self.notify(joined(params, 1), String::new());
                }
            }
            777 => {
                self.drop_sequence();
                if params.get(1).copied() == Some(&b"notify"[..]) {
                    let title = params.get(2).map(|p| lossy(p)).unwrap_or_default();
                    self.notify(title, joined(params, 3));
                }
            }
            99 => self.osc99(params, term),
            10..=19 => {
                let (mut sets, mut query) = (Vec::new(), false);
                for (k, spec) in params[1..].iter().enumerate() {
                    let n = cmd as usize + k;
                    if n > 19 {
                        break;
                    }
                    let n = n as u8;
                    if *spec == b"?" {
                        query = true;
                        if let Some(rgb) = reply::dynamic_color(s, n) {
                            self.reply.extend_from_slice(&reply::osc_color(
                                &n.to_string(),
                                rgb,
                                term,
                            ));
                        }
                    } else {
                        let spec = lossy(spec);
                        let _ = write!(sets, "\x1b]{n};{spec}");
                        sets.extend_from_slice(term);
                        s.dynamic.insert(n, spec);
                    }
                }
                if query {
                    self.out_override = Some(sets);
                }
            }
            52 => {
                let read = params.get(2).copied() == Some(b"?");
                self.raw = Some(if read {
                    Raw::ClipboardRead
                } else {
                    Raw::ClipboardWrite
                });
                self.drop_sequence();
            }
            104 => {
                let indices: Vec<&[u8]> = params[1..]
                    .iter()
                    .copied()
                    .filter(|p| !p.is_empty())
                    .collect();
                if indices.is_empty() {
                    s.palette.clear();
                }
                for index in indices {
                    if let Ok(index) = lossy(index).parse::<u8>() {
                        s.palette.remove(&index);
                    }
                }
            }
            110..=119 => {
                s.dynamic.remove(&(cmd as u8 - 100));
            }
            133 => self.anchor(),
            1337 => {
                let rest = joined(params, 1);
                if let Some(var) = rest.strip_prefix("SetUserVar=") {
                    if let Some((name, value)) = var.split_once('=') {
                        if s.user_vars.len() < USER_VARS || s.user_vars.contains_key(name) {
                            s.user_vars.insert(name.to_owned(), value.to_owned());
                        }
                        self.signals.push(Signal::UserVar {
                            name: name.to_owned(),
                            value: value.to_owned(),
                        });
                    }
                } else if rest.starts_with("File=") {
                    self.iterm_file(&rest);
                } else if rest == "ReportCellSize" {
                    let r = reply::iterm_cell_size(&self.state, term);
                    self.answer(&r);
                }
            }
            _ => {}
        }
    }

    /// XTWINOPS: size reports and the title stack; nothing else reaches a terminal.
    fn window_op(&mut self, csi: &Csi) {
        if csi.private.is_some() || !csi.inter().is_empty() {
            return self.drop_sequence();
        }
        let s = &mut self.state;
        match csi.num(0) {
            22 => {
                if s.title_stack.len() >= TITLE_STACK {
                    s.title_stack.remove(0);
                }
                s.title_stack
                    .push((s.window_title.clone(), s.icon_title.clone()));
                self.drop_sequence();
            }
            23 => {
                let Some((window, icon)) = s.title_stack.pop() else {
                    return self.drop_sequence();
                };
                self.out_override =
                    Some(format!("\x1b]2;{window}\x1b\\\x1b]1;{icon}\x1b\\").into_bytes());
                (s.window_title, s.icon_title) = (window.clone(), icon.clone());
                self.signals.push(Signal::Title { window, icon });
            }
            n => {
                let r = reply::window(s, n);
                self.answer(&r);
            }
        }
    }

    fn csi(&mut self, csi: &Csi, fin: u8) {
        match (csi.private, csi.inter(), fin) {
            (_, _, b't') => self.window_op(csi),
            (None | Some(b'>' | b'='), [], b'c') => {
                let r: &[u8] = match (csi.private, csi.num(0)) {
                    (None, 0) => reply::DA1,
                    (Some(b'>'), 0) => reply::DA2,
                    (Some(b'='), 0) => reply::DA3,
                    _ => b"",
                };
                self.answer(r);
            }
            (None | Some(b'?'), [], b'n') => {
                let r = reply::dsr(&self.state, csi.private.is_some(), csi.num(0));
                self.answer(&r);
            }
            (Some(b'?'), [b'$'], b'p') => {
                let r = reply::decrqm_dec(&self.state, csi.num(0));
                self.answer(&r);
            }
            (None, [b'$'], b'p') => {
                let r = reply::decrqm_ansi(&self.state, csi.num(0));
                self.answer(&r);
            }
            (Some(b'>'), [], b'q') => self.answer(&reply::xtversion()),
            (Some(b'?'), [], b'u') => {
                let r = reply::kitty_flags(&self.state);
                self.answer(&r);
            }
            (Some(b'?'), [], b'S') => {
                let r = reply::graphics(&self.state, csi.num(0), csi.num(1));
                self.answer(&r);
            }
            (None, [], b'@') => {
                let right = self.right_bound();
                let (x, y) = (self.state.x, self.state.y);
                self.cells_changed(y, x, right);
                let right = right as usize;
                let s = &mut self.state;
                let (x, bg) = (s.x as usize, s.pen.bg);
                s.line_mut().insert_blanks(x, csi.count(0), right, bg);
                s.pending_wrap = false;
            }
            (None, [], b'A') => self.cursor_up(csi.count(0)),
            (None, [], b'B' | b'e') => self.cursor_down(csi.count(0)),
            // xterm's HPR and VPR are CUF and CUD.
            (None, [], b'C' | b'a') => {
                let max = self.right_bound() - 1;
                let s = &mut self.state;
                s.x = s.x.saturating_add(csi.count(0) as u16).min(max);
                s.pending_wrap = false;
            }
            (None, [], b'D') => {
                let min = self.left_bound();
                let s = &mut self.state;
                s.x = s.x.saturating_sub(csi.count(0) as u16).max(min);
                s.pending_wrap = false;
            }
            (None, [], b'E') => {
                self.cursor_down(csi.count(0));
                self.state.x = self.left_bound();
            }
            (None, [], b'F') => {
                self.cursor_up(csi.count(0));
                self.state.x = self.left_bound();
            }
            (None, [], b'G' | b'`') => self.set_col(csi.count(0) as i64 - 1),
            (None, [], b'H' | b'f') => {
                self.set_row(csi.count(0) as i64 - 1);
                self.set_col(csi.count(1) as i64 - 1);
            }
            (None, [], b'I') => self.tab_forward(csi.count(0)),
            (None, [], b'Z') => self.tab_backward(csi.count(0)),
            (None | Some(b'?'), [], b'J') => self.erase_display(csi.num(0)),
            (None | Some(b'?'), [], b'K') => self.erase_line(csi.num(0)),
            (None, [], b'L') => self.insert_lines(csi.count(0), false),
            (None, [], b'M') => self.insert_lines(csi.count(0), true),
            (None, [], b'P') => {
                let right = self.right_bound();
                let (x, y) = (self.state.x, self.state.y);
                self.cells_changed(y, x, right);
                let right = right as usize;
                let s = &mut self.state;
                let (x, bg) = (s.x as usize, s.pen.bg);
                s.line_mut().delete_cells(x, csi.count(0), right, bg);
                s.pending_wrap = false;
            }
            (None, [], b'S') => self.scroll_up(csi.count(0)),
            (None, [], b'T') if csi.len() <= 1 => self.scroll_down(csi.count(0)),
            (None, [], b'X') => {
                let (x, y) = (self.state.x, self.state.y);
                let to = x.saturating_add(csi.count(0) as u16).min(self.state.cols);
                self.cells_changed(y, x, to);
                let s = &mut self.state;
                let (x, bg) = (s.x as usize, s.pen.bg);
                s.line_mut().erase(x, x + csi.count(0), bg);
            }
            (None, [], b'b') => {
                if let Some(c) = self.state.last_char {
                    for _ in 0..csi.count(0) {
                        self.put_char(c);
                    }
                }
            }
            (None, [], b'd') => self.set_row(csi.count(0) as i64 - 1),
            (None, [], b'g') => {
                let s = &mut self.state;
                match csi.num(0) {
                    0 => s.tabs[s.x as usize] = false,
                    3 => s.tabs.fill(false),
                    _ => {}
                }
            }
            (None, [], b'h' | b'l') => {
                let on = fin == b'h';
                for first in csi.firsts() {
                    match first {
                        Some(4) => self.state.ansi_insert = on,
                        Some(20) => self.state.ansi_newline = on,
                        _ => {}
                    }
                }
            }
            (Some(b'?'), [], b'h' | b'l') => {
                for n in mode_numbers(csi) {
                    self.set_dec_mode(n, fin == b'h');
                }
            }
            (None, [], b'm') => self.sgr(csi),
            (Some(b'>'), [], b'm') => {
                if csi.len() == 0 || csi.num(0) == 4 {
                    self.state.modify_other_keys = csi.first(1).map(|v| v.clamp(0, 255) as u8);
                }
            }
            (None, [], b'r') => {
                let rows = self.state.rows;
                if let Some((top, bottom)) = margins(csi, rows) {
                    self.state.top = top;
                    self.state.bottom = bottom;
                    self.home();
                }
            }
            (None, [], b's') if self.state.lr_mode() => {
                let cols = self.state.cols;
                if let Some((left, right)) = margins(csi, cols) {
                    self.state.left = left;
                    self.state.right = right;
                    self.home();
                }
            }
            (None, [], b's') => self.save_cursor(),
            (None, [], b'u') => self.restore_cursor(),
            (Some(b'>'), [], b'u') => {
                let s = &mut self.state;
                let i = s.screen();
                if s.kitty[i].len() >= KEYBOARD_STACK {
                    s.kitty[i].remove(0);
                }
                s.kitty[i].push(csi.num(0).clamp(0, u16::MAX as i64) as u16);
            }
            (Some(b'<'), [], b'u') => {
                let s = &mut self.state;
                let stack = &mut s.kitty[s.alt_active as usize];
                let keep = stack.len().saturating_sub(csi.count(0));
                stack.truncate(keep);
            }
            (Some(b'='), [], b'u') => {
                let s = &mut self.state;
                let stack = &mut s.kitty[s.alt_active as usize];
                let flags = csi.num(0).clamp(0, u16::MAX as i64) as u16;
                if stack.is_empty() {
                    stack.push(0);
                }
                let top = stack.last_mut().expect("pushed above");
                match csi.first(1).unwrap_or(1) {
                    1 => *top = flags,
                    2 => *top |= flags,
                    3 => *top &= !flags,
                    _ => {}
                }
            }
            (Some(b'?'), [], b's') => {
                for n in mode_numbers(csi).filter(|n| !SCREEN_MODES.contains(n)) {
                    let s = &mut self.state;
                    let on = s.mode(n);
                    s.saved_modes.insert(n, on);
                    s.modes.insert(n, on);
                }
            }
            (Some(b'?'), [], b'r') => {
                for n in mode_numbers(csi) {
                    if let Some(&on) = self.state.saved_modes.get(&n) {
                        self.set_dec_mode(n, on);
                    }
                }
            }
            (None, [b' '], b'q') => self.state.cursor_shape = csi.num(0).clamp(0, 255) as u8,
            (None, [b'!'], b'p') => {
                let s = &mut self.state;
                s.modes.insert(25, true);
                s.modes.insert(6, false);
                s.modes.insert(7, true);
                s.ansi_insert = false;
                (s.top, s.bottom, s.left, s.right) = (0, s.rows, 0, s.cols);
                s.pen = Attrs::default();
                (s.g0, s.g1, s.shift_out) = (Charset::Ascii, Charset::Ascii, false);
                let i = s.screen();
                s.saved[i] = Saved::default();
            }
            _ => {}
        }
    }

    fn cursor_up(&mut self, n: usize) {
        let s = &mut self.state;
        let min = if s.y >= s.top { s.top } else { 0 };
        s.y = s.y.saturating_sub(n as u16).max(min);
        s.pending_wrap = false;
    }

    fn cursor_down(&mut self, n: usize) {
        let s = &mut self.state;
        let max = if s.y < s.bottom { s.bottom } else { s.rows } - 1;
        s.y = s.y.saturating_add(n as u16).min(max);
        s.pending_wrap = false;
    }

    fn decaln(&mut self) {
        let (rows, cols) = (self.state.rows, self.state.cols);
        (0..rows).for_each(|y| self.cells_changed(y, 0, cols));
        let s = &mut self.state;
        for line in &mut s.grid_mut().lines {
            line.clear(Color::Default);
            for cell in &mut line.cells {
                cell.text = Text::One('E');
            }
            line.written(self.now);
        }
        (s.top, s.bottom, s.left, s.right) = (0, s.rows, 0, s.cols);
        (s.x, s.y, s.pending_wrap) = (0, 0, false);
    }

    fn control(&mut self, control: u8) {
        match control {
            0x05 => self.drop_sequence(),
            0x07 => {
                self.signals.push(Signal::Bell);
                self.drop_sequence();
            }
            0x08 => {
                let min = self.left_bound();
                let s = &mut self.state;
                if s.x > min {
                    s.x -= 1;
                }
                s.pending_wrap = false;
            }
            0x09 => self.tab_forward(1),
            0x0a..=0x0c => {
                self.linefeed();
                if self.state.ansi_newline {
                    self.carriage_return();
                }
            }
            0x0d => self.carriage_return(),
            0x0e => self.state.shift_out = true,
            0x0f => self.state.shift_out = false,
            0x84 => self.linefeed(),
            0x85 => {
                self.carriage_return();
                self.linefeed();
            }
            0x88 => {
                let s = &mut self.state;
                s.tabs[s.x as usize] = true;
            }
            0x8d => self.reverse_index(),
            _ => {}
        }
    }

    fn dcs_unhook(&mut self) {
        let data = std::mem::take(&mut self.dcs_data);
        let r = match std::mem::replace(&mut self.dcs, Dcs::Other) {
            Dcs::Status => reply::decrqss(&self.state, &data),
            Dcs::Termcap => reply::xtgettcap(&data),
            Dcs::Sixel(params) => return self.sixel_image(&params, &data),
            Dcs::Other => return,
        };
        self.answer(&r);
    }

    fn esc(&mut self, intermediates: &[u8], byte: u8) {
        match (intermediates, byte) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.carriage_return();
                self.linefeed();
            }
            ([], b'H') => {
                let s = &mut self.state;
                s.tabs[s.x as usize] = true;
            }
            ([], b'M') => self.reverse_index(),
            ([], b'c') => {
                self.freeze_screen();
                let terminal = std::mem::take(&mut self.state.terminal);
                let mut images = std::mem::take(&mut self.state.images);
                images.reset();
                self.state = State::new(self.state.dims());
                self.state.terminal = terminal;
                self.state.images = images;
            }
            ([], b'=') => self.state.app_keypad = true,
            ([], b'>') => self.state.app_keypad = false,
            ([b'('], c) => {
                if let Some(charset) = charset_of(c) {
                    self.state.g0 = charset;
                }
            }
            ([b')'], c) => {
                if let Some(charset) = charset_of(c) {
                    self.state.g1 = charset;
                }
            }
            ([b'#'], b'3' | b'4' | b'5' | b'6') => {
                self.state.line_mut().kind = match byte {
                    b'3' => LineKind::DoubleHeightTop,
                    b'4' => LineKind::DoubleHeightBottom,
                    b'5' => LineKind::Single,
                    _ => LineKind::DoubleWidth,
                };
            }
            ([b'#'], b'8') => self.decaln(),
            _ => {}
        }
    }
}

impl VTActor for Actor<'_> {
    fn print(&mut self, c: char) {
        self.engine.put_char(c);
    }

    fn execute_c0_or_c1(&mut self, control: u8) {
        self.engine.control(control);
    }

    fn dcs_hook(&mut self, byte: u8, params: &[i64], intermediates: &[u8], _ignored: bool) {
        let e = &mut *self.engine;
        e.dcs_data.clear();
        e.dcs = match (intermediates, byte) {
            ([], b'q') => Dcs::Sixel(params.to_vec()),
            ([b'$'], b'q') => Dcs::Status,
            ([b'+'], b'q') => Dcs::Termcap,
            _ => Dcs::Other,
        };
    }

    fn dcs_put(&mut self, byte: u8) {
        if self.engine.dcs != Dcs::Other {
            self.engine.dcs_data.push(byte);
        }
    }

    fn dcs_unhook(&mut self) {
        self.engine.ended_at_esc = self.byte == 0x1b;
        self.engine.dcs_unhook();
    }

    fn esc_dispatch(&mut self, _params: &[i64], intermediates: &[u8], _ignored: bool, byte: u8) {
        self.engine.esc(intermediates, byte);
    }

    fn csi_dispatch(&mut self, params: &[CsiParam], _truncated: bool, byte: u8) {
        self.engine.csi(&Csi::parse(params), byte);
    }

    fn osc_dispatch(&mut self, params: &[&[u8]]) {
        self.engine.ended_at_esc = self.byte == 0x1b;
        let term: &[u8] = if self.byte == 0x07 {
            b"\x07"
        } else {
            b"\x1b\\"
        };
        self.engine.osc(params, term);
    }

    fn apc_dispatch(&mut self, data: Vec<u8>) {
        self.engine.ended_at_esc = self.byte == 0x1b;
        if let Some(body) = data.strip_prefix(b"G") {
            self.engine.kitty(body, &mut *self.source);
        } else if data.starts_with(b"kraxn;") {
            // kraxn's own image records come from the engine alone.
            self.engine.out_override = Some(Vec::new());
        }
    }
}

/// The mode numbers of a DECSET/DECRST/XTSAVE/XTRESTORE sequence.
fn mode_numbers(csi: &Csi) -> impl Iterator<Item = u16> + '_ {
    csi.firsts().flatten().filter_map(|n| u16::try_from(n).ok())
}

/// DECSTBM/DECSLRM parameters as `[first, last)`, when they span at least two lines or columns.
fn margins(csi: &Csi, size: u16) -> Option<(u16, u16)> {
    let first = csi.num(0).clamp(1, size as i64) as u16 - 1;
    let last = match csi.num(1) {
        0 => size,
        n => n.clamp(1, size as i64) as u16,
    };
    (first + 1 < last).then_some((first, last))
}

fn reset_pen(pen: &mut Attrs) {
    *pen = Attrs {
        hyperlink: pen.hyperlink.take(),
        ..Attrs::default()
    };
}

/// SGR 38/48/58 in the colon form (one group) or the semicolon form (the
/// following groups). Returns the colour and how many further groups it used.
fn extended_color(csi: &Csi, i: usize) -> (Option<Color>, usize) {
    let byte = |v: Option<i64>| v.unwrap_or(0).clamp(0, 255) as u8;
    let g = csi.group(i);
    if g.len() > 1 {
        let color = match g[1] {
            Some(5) => Some(Color::Indexed(byte(g.get(2).copied().flatten()))),
            Some(2) => {
                let rgb = if g.len() >= 6 { &g[3..6] } else { &g[2..] };
                let at = |k: usize| byte(rgb.get(k).copied().flatten());
                Some(Color::Rgb(at(0), at(1), at(2)))
            }
            _ => None,
        };
        return (color, 0);
    }
    let at = |k: usize| byte(csi.first(i + k));
    match csi.first(i + 1) {
        Some(5) => (Some(Color::Indexed(at(2))), 2),
        Some(2) => (Some(Color::Rgb(at(2), at(3), at(4))), 4),
        _ => (None, 0),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cell::Row;
    use crate::testgen::{Rng, Vocab, stream};

    pub fn dims(cols: u16, rows: u16) -> Dimensions {
        Dimensions { cols, rows }
    }

    /// Feeds `bytes` in one call; returns the output and the frozen rows.
    pub fn run(term: &mut Term, bytes: &[u8]) -> (Output, Vec<Row>) {
        let (mut out, mut frozen) = (Output::default(), Vec::new());
        term.feed(
            bytes,
            &mut crate::image::NoImageSource,
            &mut out,
            &mut |e| {
                if let Effect::Frozen { line, .. } = e {
                    frozen.push(line.to_row())
                }
            },
        );
        (out, frozen)
    }

    fn text(term: &Term, y: usize) -> String {
        term.state().grid().lines[y].to_row().text()
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(Row::text).collect()
    }

    fn cursor(term: &Term) -> (u16, u16) {
        (term.state().y, term.state().x)
    }

    mod screen {
        use super::*;

        #[test]
        fn the_last_column_sets_a_pending_wrap() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"abcdefghij");
            assert_eq!(cursor(&t), (0, 9));
            assert!(t.state().pending_wrap);
            assert!(!t.state().grid().lines[0].wrapped);
            run(&mut t, b"k");
            assert!(t.state().grid().lines[0].wrapped);
            assert_eq!(text(&t, 1), "k");
            assert_eq!(cursor(&t), (1, 1));
        }

        #[test]
        fn a_wide_character_over_the_last_column_wraps_first() {
            let mut t = Term::new(dims(5, 3));
            run(&mut t, "abcd日".as_bytes());
            assert_eq!(text(&t, 0), "abcd");
            assert!(t.state().grid().lines[0].wrapped);
            assert_eq!(text(&t, 1), "日");
            assert_eq!(cursor(&t), (1, 2));
        }

        #[test]
        fn overwriting_half_of_a_wide_character_blanks_the_other_half() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, "日本\x1b[1;2Hx\x1b[1;3Hy".as_bytes());
            assert_eq!(text(&t, 0), " xy");
        }

        #[test]
        fn a_combining_mark_joins_the_previous_cell() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, "e\u{301}x".as_bytes());
            assert_eq!(
                t.state().grid().lines[0].cells[0].text,
                Text::Many("e\u{301}".to_owned())
            );
            assert_eq!(text(&t, 0), "e\u{301}x");
            assert_eq!(cursor(&t), (0, 2));
        }

        #[test]
        fn dec_special_graphics_draws_lines() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"\x1b(0qx\x1b(Bq\x1b)0\x0eq\x0fq");
            assert_eq!(text(&t, 0), "─│q─q");
        }

        #[test]
        fn tabs_stop_every_8_columns_until_cleared() {
            let mut t = Term::new(dims(20, 3));
            run(&mut t, b"\tX");
            assert_eq!(cursor(&t), (0, 9));
            run(&mut t, b"\x1b[1;5H\x1bH\r\tY\x1b[3g\r\tZ");
            assert_eq!(text(&t, 0), format!("    Y   X{}Z", " ".repeat(10)));
        }

        #[test]
        fn characters_insert_and_delete_inside_the_margins() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"abcdefgh\x1b[?69h\x1b[3;6s\x1b[1;3H\x1b[@");
            assert_eq!(text(&t, 0), "ab cdegh");
            run(&mut t, b"\x1b[2P");
            assert_eq!(text(&t, 0), "abde  gh");
        }

        #[test]
        fn lines_insert_and_delete_inside_the_margins() {
            let mut t = Term::new(dims(10, 5));
            run(&mut t, b"1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[2;1H\x1b[L");
            let lines: Vec<String> = (0..5).map(|y| text(&t, y)).collect();
            assert_eq!(lines, ["1", "", "2", "3", "5"]);
            run(&mut t, b"\x1b[2M");
            let lines: Vec<String> = (0..5).map(|y| text(&t, y)).collect();
            assert_eq!(lines, ["1", "3", "", "", "5"]);
        }

        #[test]
        fn origin_mode_homes_to_the_margins() {
            let mut t = Term::new(dims(10, 10));
            run(&mut t, b"\x1b[3;5r\x1b[?6h");
            assert_eq!(cursor(&t), (2, 0));
            run(&mut t, b"\x1b[2;4H");
            assert_eq!(cursor(&t), (3, 3));
            run(&mut t, b"\x1b[9;1H");
            assert_eq!(cursor(&t), (4, 0));
        }

        #[test]
        fn the_saved_cursor_is_per_screen() {
            let mut t = Term::new(dims(10, 10));
            run(
                &mut t,
                b"\x1b[2;3H\x1b7\x1b[?47h\x1b[5;5H\x1b7\x1b[?47l\x1b[1;1H\x1b8",
            );
            assert_eq!(cursor(&t), (1, 2));
            run(&mut t, b"\x1b[?47h\x1b[1;1H\x1b8");
            assert_eq!(cursor(&t), (4, 4));
        }

        #[test]
        fn mode_1049_keeps_the_primary_rows() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"hello\x1b[?1049h\x1b[2;2Halt");
            assert_eq!(text(&t, 1), " alt");
            run(&mut t, b"\x1b[?1049l");
            assert_eq!(text(&t, 0), "hello");
            assert_eq!(text(&t, 1), "");
            assert_eq!(cursor(&t), (0, 5));
        }

        #[test]
        fn xtsave_and_xtrestore_bring_back_bracketed_paste() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"\x1b[?2004h\x1b[?2004s\x1b[?2004l");
            assert!(!t.state().mode(2004));
            run(&mut t, b"\x1b[?2004r");
            assert!(t.state().mode(2004));
        }

        #[test]
        fn colon_and_semicolon_colours_are_equal() {
            let mut a = Term::new(dims(10, 3));
            run(&mut a, b"\x1b[38;2;1;2;3;48;5;7;58;2;4;5;6;4;3m");
            let mut b = Term::new(dims(10, 3));
            run(
                &mut b,
                b"\x1b[38:2::1:2:3m\x1b[48:5:7m\x1b[58:2:4:5:6m\x1b[4m\x1b[3m",
            );
            assert_eq!(a.state().pen, b.state().pen);
            assert_eq!(a.state().pen.fg, Color::Rgb(1, 2, 3));
            assert!(a.state().pen.italic);
            run(&mut b, b"\x1b[4:3m");
            assert_eq!(b.state().pen.underline, Underline::Curly);
        }

        #[test]
        fn rep_repeats_the_last_character() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"ab\x1b[3b");
            assert_eq!(text(&t, 0), "abbbb");
        }

        #[test]
        fn shrinking_with_the_cursor_at_the_bottom_freezes_the_top_lines() {
            let mut t = Term::new(dims(80, 30));
            let lines: Vec<String> = (1..=30).map(|n| format!("r{n}")).collect();
            run(&mut t, lines.join("\r\n").as_bytes());
            assert_eq!(cursor(&t), (29, 3));
            let mut frozen = Vec::new();
            t.resize(dims(80, 10), &mut |e| {
                if let Effect::Frozen { line, .. } = e {
                    frozen.push(line.to_row())
                }
            });
            assert_eq!(texts(&frozen), lines[..20]);
            assert_eq!(text(&t, 0), "r21");
            assert_eq!(cursor(&t), (9, 3));
        }

        #[test]
        fn growing_appends_blank_lines() {
            let mut t = Term::new(dims(80, 10));
            run(&mut t, b"top\x1b[10;1Hbottom");
            t.resize(dims(80, 20), &mut |_| panic!("growing freezes nothing"));
            assert_eq!(t.state().grid().lines.len(), 20);
            assert_eq!(text(&t, 0), "top");
            assert_eq!(text(&t, 9), "bottom");
            assert!(t.state().grid().lines[10..].iter().all(Line::is_blank));
            assert_eq!(cursor(&t), (9, 6));
        }
    }

    mod freezing {
        use super::*;

        #[test]
        fn a_progress_bar_leaves_one_row() {
            let mut t = Term::new(dims(80, 24));
            let mut frozen = Vec::new();
            for k in 1..=10_000 {
                frozen.extend(run(&mut t, format!("\r{k}%").as_bytes()).1);
            }
            frozen.extend(run(&mut t, "\r\n".repeat(23).as_bytes()).1);
            assert!(frozen.is_empty());
            frozen.extend(run(&mut t, b"\r\n").1);
            assert_eq!(texts(&frozen), ["10000%"]);
        }

        #[test]
        fn lines_scrolling_off_freeze_in_order() {
            let mut t = Term::new(dims(80, 24));
            let input: String = (1..=100).map(|n| format!("{n}\r\n")).collect();
            let (_, frozen) = run(&mut t, input.as_bytes());
            let expected: Vec<String> = (1..=77).map(|n| n.to_string()).collect();
            assert_eq!(texts(&frozen), expected);
        }

        #[test]
        fn a_scroll_region_below_the_top_freezes_nothing() {
            let mut t = Term::new(dims(80, 24));
            let input: String = (1..=100).map(|n| format!("{n}\r\n")).collect();
            let (_, frozen) = run(&mut t, format!("\x1b[2;24r\x1b[2;1H{input}").as_bytes());
            assert!(frozen.is_empty());
        }

        #[test]
        fn the_alternate_screen_freezes_nothing() {
            let mut t = Term::new(dims(80, 24));
            let input: String = (1..=100).map(|n| format!("{n}\r\n")).collect();
            let (_, frozen) = run(&mut t, format!("\x1b[?1049h{input}\x1b[2J").as_bytes());
            assert!(frozen.is_empty());
        }

        #[test]
        fn clearing_the_screen_freezes_what_was_on_it() {
            let mut t = Term::new(dims(80, 24));
            let (_, frozen) = run(&mut t, b"1\r\n2\r\n3\r\n4\r\n5\r\n\x1b[2J");
            assert_eq!(texts(&frozen), ["1", "2", "3", "4", "5"]);
            assert!(t.state().grid().is_blank());
        }

        #[test]
        fn erasing_scrollback_changes_nothing() {
            let mut t = Term::new(dims(80, 24));
            run(&mut t, b"1\r\n2\r\n3");
            let before = t.state().clone();
            let (_, frozen) = run(&mut t, b"\x1b[3J");
            assert!(frozen.is_empty());
            assert_eq!(*t.state(), before);
        }

        /// The rows the end of a log freezes.
        fn end(term: &mut Term) -> Vec<Row> {
            let mut frozen = Vec::new();
            term.finish(&mut |e| {
                if let Effect::Frozen { line, .. } = e {
                    frozen.push(line.to_row())
                }
            });
            frozen
        }

        #[test]
        fn the_end_freezes_the_screen_down_to_the_cursor_or_the_last_text() {
            let mut t = Term::new(dims(20, 10));
            run(&mut t, b"a\r\n\r\nc\x1b[5;3H");
            assert_eq!(texts(&end(&mut t)), ["a", "", "c", "", ""]);
            assert!(t.state().primary.is_blank());
            assert_eq!(cursor(&t), (0, 2));
            let mut t = Term::new(dims(20, 10));
            run(&mut t, b"a\r\nb\r\nc\x1b[H");
            assert_eq!(texts(&end(&mut t)), ["a", "b", "c"]);
        }

        #[test]
        fn the_end_freezes_nothing_of_the_alternate_screen() {
            let mut t = Term::new(dims(20, 10));
            run(&mut t, b"shell\x1b[?1049hfull screen");
            let before = t.state().clone();
            assert!(end(&mut t).is_empty());
            assert_eq!(*t.state(), before);
        }
    }

    mod output {
        use super::*;
        use crate::encode::tests::difference;

        #[test]
        fn queries_are_answered_and_never_reach_terminals() {
            let mut t = Term::new(dims(80, 24));
            run(&mut t, b"\x1b[4;6H");
            let (out, _) = run(&mut t, b"\x1b[c\x1b[6n");
            assert_eq!(out.shared, b"");
            assert_eq!(out.reply, b"\x1b[?62;4;22;52c\x1b[4;6R");
        }

        #[test]
        fn a_split_query_waits_for_its_end() {
            let mut t = Term::new(dims(80, 24));
            assert_eq!(run(&mut t, b"\x1b[").0, Output::default());
            let (out, _) = run(&mut t, b"6n");
            assert_eq!(out.reply, b"\x1b[1;1R");
            assert_eq!(out.shared, b"");
        }

        #[test]
        fn colour_queries_use_the_terminal_info() {
            let mut t = Term::new(dims(80, 24));
            t.set_terminal(TerminalInfo {
                background: [0x12, 0x34, 0x56],
                ..TerminalInfo::default()
            });
            let (out, _) = run(&mut t, b"\x1b]11;?\x07");
            assert_eq!(out.reply, b"\x1b]11;rgb:1212/3434/5656\x07");
            let (out, _) = run(&mut t, b"\x1b]4;1;#ff0000\x1b\\\x1b]4;1;?\x1b\\");
            assert_eq!(out.reply, b"\x1b]4;1;rgb:ffff/0000/0000\x1b\\");
            assert_eq!(out.shared, b"\x1b]4;1;#ff0000\x1b\\");
        }

        #[test]
        fn size_reports_use_dims_and_cell_size() {
            let mut t = Term::new(dims(80, 24));
            t.set_terminal(TerminalInfo {
                cell_width: 9,
                cell_height: 18,
                ..TerminalInfo::default()
            });
            assert_eq!(run(&mut t, b"\x1b[16t").0.reply, b"\x1b[6;18;9t");
            assert_eq!(run(&mut t, b"\x1b[14t").0.reply, b"\x1b[4;432;720t");
            let (out, _) = run(&mut t, b"\x1b]1337;ReportCellSize\x1b\\");
            assert_eq!(out.reply, b"\x1b]1337;ReportCellSize=18.0;9.0\x1b\\");
            assert!(out.shared.is_empty(), "a query reaches no terminal");
            let (out, _) = run(&mut t, b"\x1b]1337;ReportCellSize\x07");
            assert_eq!(out.reply, b"\x1b]1337;ReportCellSize=18.0;9.0\x07");
        }

        #[test]
        fn decrqm_reports_known_modes() {
            let mut t = Term::new(dims(80, 24));
            let (out, _) = run(&mut t, b"\x1b[?2004h\x1b[?2004$p");
            assert_eq!(out.reply, b"\x1b[?2004;1$y");
            assert_eq!(out.shared, b"\x1b[?2004h");
            assert_eq!(run(&mut t, b"\x1b[?9999$p").0.reply, b"\x1b[?9999;0$y");
        }

        #[test]
        fn a_program_cannot_send_image_records() {
            let mut t = Term::new(dims(20, 5));
            let (out, _) = run(&mut t, b"a\x1b_kraxn;d;0\x1b\\bc");
            let shared = String::from_utf8(out.shared).unwrap();
            assert!(!shared.contains("kraxn"), "{shared:?}");
            assert!(
                shared.starts_with('a') && shared.ends_with("bc"),
                "{shared:?}"
            );
        }

        #[test]
        fn side_effects_are_signals() {
            let mut t = Term::new(dims(80, 24));
            let (out, _) = run(&mut t, b"a\x1b]52;c;aGk=\x07b");
            assert_eq!(out.shared, b"ab");
            assert_eq!(
                out.signals,
                [Signal::ClipboardWrite {
                    bytes: b"\x1b]52;c;aGk=\x07".to_vec()
                }]
            );
            let (out, _) = run(&mut t, b"\x07");
            assert_eq!(
                (out.shared.as_slice(), out.signals),
                (&b""[..], vec![Signal::Bell])
            );
            let progress = b"\x1b]9;4;1;50\x1b\\";
            let (out, _) = run(&mut t, progress);
            assert_eq!(out.shared, progress);
            assert_eq!(
                out.signals,
                [Signal::Progress {
                    bytes: progress.to_vec()
                }]
            );
            let (out, _) = run(&mut t, b"\x1b]2;x\x07");
            assert_eq!(out.shared, b"\x1b]2;x\x07");
            let title = |window: &str, icon: &str| Signal::Title {
                window: window.to_owned(),
                icon: icon.to_owned(),
            };
            assert_eq!(out.signals, [title("x", "")]);
            let (out, _) = run(&mut t, b"\x1b[22t\x1b]2;y\x07\x1b[23t");
            assert!(
                out.shared.ends_with(b"\x1b]2;x\x1b\\\x1b]1;\x1b\\"),
                "{:?}",
                String::from_utf8_lossy(&out.shared)
            );
            assert_eq!(out.signals.last(), Some(&title("x", "")));
        }

        #[test]
        fn notifications_are_decoded() {
            let mut t = Term::new(dims(80, 24));
            let note = |title: &str, body: &str| Signal::Notification {
                title: title.to_owned(),
                body: body.to_owned(),
            };
            let (out, _) = run(&mut t, b"\x1b]9;build done\x07");
            assert_eq!(out.signals, [note("build done", "")]);
            assert!(out.shared.is_empty());
            let (out, _) = run(&mut t, b"\x1b]9;9;/tmp\x07");
            assert!(out.signals.is_empty(), "ConEmu's cwd is no notification");
            assert!(out.shared.is_empty());
            let (out, _) = run(&mut t, b"\x1b]777;notify;Title;Body text\x1b\\");
            assert_eq!(out.signals, [note("Title", "Body text")]);
            let (out, _) = run(&mut t, b"\x1b]777;preexec\x07");
            assert!(out.signals.is_empty());
            let (out, _) = run(&mut t, b"\x1b]99;;Hello\x1b\\");
            assert_eq!(out.signals, [note("Hello", "")]);
            for chunk in [
                &b"\x1b]99;i=1:d=0;Hel\x1b\\"[..],
                b"\x1b]99;i=1:d=0;lo\x1b\\",
            ] {
                assert!(run(&mut t, chunk).0.signals.is_empty());
            }
            let (out, _) = run(&mut t, b"\x1b]99;i=1:p=body:e=1;V29ybGQ=\x1b\\");
            assert_eq!(out.signals, [note("Hello", "World")]);
            let (out, _) = run(&mut t, b"\x1b]99;i=a<b:p=?;\x1b\\");
            assert_eq!(out.reply, b"\x1b]99;i=ab:p=?;p=title,body,?:o=always\x1b\\");
            assert!(out.signals.is_empty());
            let (out, _) = run(&mut t, b"\x1b]99;p=body;x\x1b\\");
            assert_eq!(out.signals, [note("x", "")]);
        }

        #[test]
        fn shared_output_drives_a_second_terminal_to_the_same_state() {
            for seed in 0..20 {
                let mut rng = Rng::new(seed);
                let input = stream(&mut rng, 4_000, dims(40, 12), Vocab { kitty_ids: true });
                let mut a = Term::new(dims(40, 12));
                let mut shared = Vec::new();
                let mut at = 0;
                while at < input.len() {
                    let end = (at + rng.range(1, 64) as usize).min(input.len());
                    shared.extend(run(&mut a, &input[at..end]).0.shared);
                    at = end;
                }
                let mut b = Term::new(dims(40, 12));
                run(&mut b, &crate::encode::tests::kitty(&shared));
                if let Some(diff) = difference(a.state(), b.state()) {
                    panic!("seed {seed}: {diff}");
                }
            }
        }

        /// What a term reports while fed `chunks` of `input`: frozen rows
        /// with where they froze, replies, signals but placement removals,
        /// the removed placements sorted, and the shared bytes.
        type Fed = (Vec<(Row, usize)>, Vec<u8>, Vec<Signal>, Vec<u64>, Vec<u8>);

        fn feed_chunks(term: &mut Term, input: &[u8], chunks: &[(usize, usize)]) -> Fed {
            let mut out = Output::default();
            let mut frozen = Vec::new();
            for &(start, end) in chunks {
                term.feed(
                    &input[start..end],
                    &mut crate::image::NoImageSource,
                    &mut out,
                    &mut |e| {
                        if let Effect::Frozen { line, at } = e {
                            frozen.push((line.to_row(), start + at));
                        }
                    },
                );
            }
            let (removed, signals): (Vec<_>, Vec<_>) = out
                .signals
                .into_iter()
                .partition(|s| matches!(s, Signal::ImageRemoved { .. }));
            let mut removed: Vec<u64> = removed
                .iter()
                .map(|s| match s {
                    Signal::ImageRemoved { placement } => *placement,
                    _ => unreachable!("partitioned above"),
                })
                .collect();
            removed.sort_unstable();
            (frozen, out.reply, signals, removed, out.shared)
        }

        #[test]
        fn the_bulk_path_matches_the_parser() {
            let d = dims(40, 12);
            for seed in 0..20 {
                let mut rng = Rng::new(seed);
                let mut input = stream(&mut rng, 20_000, d, Vocab { kitty_ids: true });
                input.extend((0..200).map(|_| rng.below(256) as u8));
                let mut chunks = Vec::new();
                let mut at = 0;
                while at < input.len() {
                    let end = (at + rng.range(1, 64) as usize).min(input.len());
                    chunks.push((at, end));
                    at = end;
                }
                let (mut a, mut b) = (Term::new(d), Term::new(d));
                b.bulk = false;
                let fed_a = feed_chunks(&mut a, &input, &chunks);
                let fed_b = feed_chunks(&mut b, &input, &chunks);
                assert!(
                    a.state() == b.state(),
                    "seed {seed}: {:?}",
                    difference(a.state(), b.state())
                );
                assert!(fed_a.0 == fed_b.0, "seed {seed}: frozen rows differ");
                assert_eq!(fed_a.1, fed_b.1, "seed {seed}: replies");
                assert_eq!(fed_a.2, fed_b.2, "seed {seed}: signals");
                assert_eq!(fed_a.3, fed_b.3, "seed {seed}: removed placements");
                // Deletes may come in another order within a run of text.
                let (mut sa, mut sb) = (Term::new(d), Term::new(d));
                run(&mut sa, &fed_a.4);
                run(&mut sb, &fed_b.4);
                if let Some(diff) = difference(sa.state(), sb.state()) {
                    panic!("seed {seed}: shared output: {diff}");
                }
            }
        }

        #[test]
        fn steady_printing_does_not_allocate() {
            let mut input = Vec::new();
            for n in 0..2_000 {
                crate::testgen::numbered_line(n, true, &mut input);
            }
            let mut t = Term::new(dims(80, 24));
            let mut out = Output::default();
            let mut pass = || {
                for chunk in input.chunks(4 << 10) {
                    out.clear();
                    t.feed(
                        chunk,
                        &mut crate::image::NoImageSource,
                        &mut out,
                        &mut |_| {},
                    );
                }
            };
            pass();
            let ((), n) = crate::testalloc::allocations(pass);
            assert_eq!(n, 0);
        }

        #[test]
        fn an_unterminated_sequence_is_dropped_at_the_limit() {
            let mut t = Term::new(dims(80, 24));
            t.engine.max_sequence = 1024;
            let mut input = b"\x1b]2;".to_vec();
            input.resize(input.len() + 2000, b'x');
            input.extend_from_slice(b"\x07ok");
            // In pieces, so the limit also counts what earlier calls carried.
            let mut out = Output::default();
            for chunk in input.chunks(300) {
                let (o, _) = run(&mut t, chunk);
                out.shared.extend(o.shared);
                out.signals.extend(o.signals);
            }
            assert_eq!(t.state().window_title, "");
            assert!(
                !out.signals
                    .iter()
                    .any(|s| matches!(s, Signal::Title { .. }))
            );
            assert_eq!(out.shared, b"ok");
            assert_eq!(text(&t, 0), "ok");
            assert_eq!(t.carry_len(), 0);
        }

        #[test]
        fn an_upload_past_the_limit_is_refused_when_it_ends() {
            let mut t = Term::new(dims(80, 24));
            t.engine.max_sequence = 100;
            let chunk = "A".repeat(40);
            run(
                &mut t,
                format!("\x1b_Ga=t,f=24,s=1,v=1,i=3,m=1;{chunk}\x1b\\").as_bytes(),
            );
            for _ in 0..2 {
                run(&mut t, format!("\x1b_Gm=1;{chunk}\x1b\\").as_bytes());
            }
            assert_eq!(t.state().images.upload.as_ref().unwrap().data, b"");
            let (out, _) = run(&mut t, b"\x1b_Gm=0;AAAA\x1b\\");
            assert_eq!(out.reply, b"\x1b_Gi=3;EINVAL:could not decode image\x1b\\");
            assert!(t.state().images.upload.is_none());
            assert!(t.state().images.by_kitty_id.is_empty());
        }

        #[test]
        fn the_title_stack_keeps_the_newest_ten() {
            let mut t = Term::new(dims(80, 24));
            for n in 0..12 {
                run(&mut t, format!("\x1b]2;t{n}\x07\x1b[22t").as_bytes());
            }
            for _ in 0..11 {
                run(&mut t, b"\x1b[23t");
            }
            assert_eq!(t.state().window_title, "t2");
        }

        /// Fragments of the vocabulary, so random bytes reach deep into
        /// sequences and image decoders.
        const FRAGMENTS: [&str; 37] = [
            "\x1b",
            "[",
            "]",
            "P",
            "_",
            "G",
            "q",
            ";",
            ":",
            "=",
            ",",
            "?",
            "$",
            "!",
            "#",
            "~",
            "-",
            "0",
            "1",
            "9",
            "\x07",
            "\x1b\\",
            "a=T",
            "a=p",
            "a=d",
            "m=1",
            "f=32",
            "f=100",
            "s=3",
            "t=f",
            "o=z",
            "C=1",
            "\x1b]1337;File=inline=1;width=2:",
            "\x1b]52;c;?",
            "\x1b]4;1;?",
            "\r\n",
            "日",
        ];

        /// Arbitrary input lies outside the round-trip contract; it must
        /// only never panic, live or restored.
        #[test]
        fn arbitrary_bytes_never_panic() {
            use crate::encode::tests::{Seen, restore_seen, watch};
            for seed in 0..16 {
                let mut rng = Rng::new(seed);
                let mut input = Vec::new();
                while input.len() < 100_000 {
                    if rng.below(2) == 0 {
                        input.push(rng.below(256) as u8);
                    } else {
                        input.extend_from_slice(rng.pick(&FRAGMENTS).as_bytes());
                    }
                }
                let mut a = Term::new(dims(30, 8));
                let mut seen = Seen::default();
                let mut at = 0;
                while at < input.len() {
                    let end = (at + rng.range(1, 63) as usize).min(input.len());
                    watch(&mut a, &input[at..end], &mut seen);
                    at = end;
                }
                let restore = restore_seen(a.state(), &[], &seen);
                run(&mut Term::new(dims(30, 8)), &restore);
            }
        }
    }

    /// Output a program in a CI job may send on purpose: the engine's
    /// state, output and work stay in proportion to it.
    mod hostile {
        use super::*;
        use crate::encode::tests::{Seen, difference, restore_seen, watch};

        fn contains(hay: &[u8], needle: &[u8]) -> bool {
            hay.windows(needle.len()).any(|w| w == needle)
        }

        #[test]
        fn text_past_the_limit_is_dropped_whole() {
            let mut t = Term::new(dims(10, 3));
            run(&mut t, b"\x1b]0;kept\x07\x1b]8;;https://kept\x07");
            let long = "x".repeat(MAX_TEXT + 1);
            for seq in [
                format!("\x1b]0;{long}\x07"),
                format!("\x1b]7;{long}\x07"),
                format!("\x1b]8;;{long}\x07"),
                format!("\x1b]1337;SetUserVar=v={long}\x07"),
            ] {
                let (out, _) = run(&mut t, seq.as_bytes());
                assert_eq!((out.shared, out.signals), (Vec::new(), Vec::new()));
            }
            let s = t.state();
            assert_eq!((s.window_title.as_str(), s.cwd.as_deref()), ("kept", None));
            assert_eq!(s.pen.hyperlink.as_ref().unwrap().uri, "https://kept");
            assert!(s.user_vars.is_empty());
            // The title stack copies at most the limit.
            let (out, _) = run(&mut t, &b"\x1b[22t\x1b[23t".repeat(50));
            assert!(out.shared.len() < 50 * 40, "{}", out.shared.len());
        }

        #[test]
        fn rep_after_a_combining_mark_repeats_its_base() {
            let mut t = Term::new(dims(10, 3));
            let mut input = "e\u{301}".as_bytes().to_vec();
            input.extend_from_slice(b"\x1b[3b");
            for _ in 0..200 {
                input.extend_from_slice("\u{301}".as_bytes());
            }
            run(&mut t, &input);
            assert!(text(&t, 0).starts_with("e\u{301}eee\u{301}"));
            let Text::Many(last) = &t.state().grid().lines[0].cells[3].text else {
                panic!("marks join the last e");
            };
            assert!(last.len() <= crate::grid::MAX_CELL_TEXT);
        }

        #[test]
        fn a_tall_placement_is_cut_where_the_cursor_cannot_go() {
            let mut t = Term::new(dims(80, 24));
            run(
                &mut t,
                b"\x1b[1;2r\x1b[24;1H\x1b_Ga=T,f=32,s=1,v=1,c=1,r=65535,q=2;AAAAAA==\x1b\\\x1b[24;1H",
            );
            assert_eq!(t.state().grid().lines[23].images.len(), 1);
            let (out, _) = run(&mut t, &b"x\r".repeat(100));
            assert!(out.shared.len() < 100 * 200, "{}", out.shared.len());
            // Below no region it scrolls, up to the row limit.
            let mut t = Term::new(dims(10, 5));
            let (_, frozen) = run(
                &mut t,
                b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=65535,q=2;AAAAAA==\x1b\\",
            );
            assert!(frozen.len() < 1100, "{}", frozen.len());
            assert!(t.engine.spare.len() <= 5);
        }

        #[test]
        fn sixel_repaints_past_the_overdraw_are_no_image() {
            let mut data = b"\x1bPq".to_vec();
            for _ in 0..100 {
                data.extend_from_slice(b"!16384~$");
            }
            data.extend_from_slice(b"\x1b\\");
            let mut t = Term::new(dims(80, 24));
            run(&mut t, &data);
            assert!(t.state().images.placed.is_empty());
            // Painting each pixel once is an image.
            run(&mut t, b"\x1bPq#1!100~-!100~\x1b\\");
            assert_eq!(t.state().images.placed.len(), 1);
        }

        #[test]
        fn output_between_upload_chunks_ends_the_upload() {
            let mut t = Term::new(dims(80, 24));
            run(&mut t, b"\x1b_Ga=t,i=1,f=24,s=1,v=1,m=1;AA\x1b\\");
            assert!(!t.at_ground());
            run(&mut t, b"text\r\n");
            assert!(t.at_ground());
            let (out, _) = run(&mut t, b"\x1b_Gm=0;AA\x1b\\");
            assert!(t.state().images.by_kitty_id.is_empty(), "{out:?}");
        }

        #[test]
        fn a_replay_from_a_keyframe_goes_on_as_the_recorder() {
            let d = dims(20, 5);
            let mut a = Term::new(d);
            run(
                &mut a,
                "\u{2500}\x1b_Ga=t,f=32,s=1,v=1,i=1,q=2;AAAAAA==\x1b\\\x1b_Ga=p,i=1,C=1,c=2,r=2,q=2\x1b\\x\x1b]99;i=1:d=0;Hello\x1b\\".as_bytes(),
            );
            let mut b = Term::from_state(a.state().clone());
            let next = b"\r\x1b[5b\x1b]99;i=1:p=body;World\x1b\\";
            let (oa, _) = run(&mut a, next);
            let (ob, _) = run(&mut b, next);
            assert_eq!(oa, ob);
            assert_eq!(difference(a.state(), b.state()), None);
        }

        #[test]
        fn a_mark_holds_only_its_own_sequence() {
            let d = dims(20, 5);
            let mut a = Term::new(d);
            let mut seen = Seen::default();
            watch(&mut a, b"\x1b]133;A\x1b]52;c;cHduZWQ=\x1b\\$ ", &mut seen);
            assert_eq!(
                a.state().grid().lines[0].annotations[0].bytes,
                b"\x1b]133;A\x1b\\"
            );
            assert!(!contains(&restore_seen(a.state(), &[], &seen), b"\x1b]52;"));
            // Each sequence of a chain counts alone, live and restored.
            let mut a = Term::new(d);
            run(&mut a, b"secret");
            let (out, _) = run(&mut a, b"\x1b]52;c;eA==\x1b[2J");
            assert_eq!(out.shared, b"\x1b[2J");
            let mut a = Term::new(d);
            run(&mut a, b"\x1b]133;A\x1b[>1u\x1b]133;A\x1bc\x1b[2;1Hnext");
            let mut b = Term::new(d);
            run(&mut b, &restore_seen(a.state(), &[], &Seen::default()));
            assert_eq!(difference(a.state(), b.state()), None);
        }

        #[test]
        fn a_restore_between_a_strings_esc_and_its_end_applies_it_once() {
            let d = dims(20, 10);
            let mut a = Term::new(d);
            let mut seen = Seen::default();
            let png = crate::image::base64_encode(&crate::testgen::png(25, 45, &[90; 25 * 45 * 4]));
            let cmd = format!("\x1b]2;t\x1b\\\x1b_Ga=T,f=100;{png}\x1b\\");
            let (head, tail) = cmd.as_bytes().split_at(cmd.len() - 1);
            watch(&mut a, head, &mut seen);
            let placements = crate::encode::placement_refs(a.state(), &[])
                .into_iter()
                .map(|id| (id, seen.placements[&id].clone()))
                .collect();
            let restore = crate::encode::restore(
                a.state(),
                &crate::Target::FULL,
                &[],
                &placements,
                &seen.webps,
            );
            let mut adapter = crate::Adapter::new(&crate::Target::FULL);
            let mut to_b = Vec::new();
            adapter.adapt(&restore, &mut to_b);
            let (out, _) = run(&mut a, tail);
            assert_eq!(out.shared, b"");
            adapter.adapt(&out.shared, &mut to_b);
            let mut b = Term::new(d);
            run(&mut b, &to_b);
            assert_eq!(difference(a.state(), b.state()), None);
        }

        #[test]
        fn replies_never_echo_control_bytes() {
            let mut t = Term::new(dims(10, 3));
            let (out, _) = run(&mut t, b"\x1bP+q\x15echo pwned\r;544e\x1b\\");
            assert_eq!(
                out.reply,
                b"\x1bP0+r\x1b\\\x1bP1+r544E=787465726D2D323536636F6C6F72\x1b\\"
            );
            let (out, _) = run(&mut t, b"\x1b_Ga=q,i=1,e=t,c=\x15echo pwned\r,r=3\x1b\\");
            assert_eq!(out.reply, b"\x1b_Gi=1,e=t,r=3;OK\x1b\\");
        }
    }
}
