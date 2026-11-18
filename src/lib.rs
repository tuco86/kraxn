//! gmerkt (Bavarian "gemerkt", remembered) sits between a PTY and any number
//! of terminals.
//!
//! A [`Recorder`] takes the bytes a PTY produces and returns them unchanged
//! as [`Piece`]s for live viewing. Along the way it keeps:
//!
//! - the raw stream with timestamps, byte-exact, read back by
//!   [`Reader::events`];
//! - every row that scrolls off the primary screen, compacted (a progress
//!   bar's thousands of redraws leave one row) and endless, read back in
//!   blocks by [`Reader::rows`];
//! - keyframes of the screen, from which [`Reader::restore`] brings a newly
//!   attached terminal to the exact current state: screens, cursor, modes,
//!   keyboard flags, margins, titles, palette.
//!
//! # Shared and exclusive output
//!
//! Some sequences belong to the one terminal the user is at, not to the
//! screen: clipboard writes and reads (OSC 52), queries and the answers they
//! provoke, notifications and the bell. They come out as
//! [`Piece::Exclusive`]; the host sends every piece to the terminal the user
//! is at and only [`Piece::Shared`] ones to every other. A restore never
//! replays them. Keystrokes and pastes are not recorded.
//!
//! # Raw and synthesized bytes
//!
//! Pieces and [`Reader::events`] are the PTY's own bytes. Rows and restores
//! are synthesized by encoding the engine's model, downgraded for a
//! [`Target`] that lacks a feature. Sequences the engine does not model pass
//! through live but are absent from a restore.
//!
//! # Boundary
//!
//! The library does no I/O but through its [`Store`] (an in-memory
//! [`MemStore`] and a filesystem [`DirStore`]), starts no processes and reads
//! no clock: time comes in as `at_micros`.
//!
//! # Limits
//!
//! - Images (kitty graphics, sixel, iTerm2 files) are kept as raw sequences
//!   anchored at the cell where they started; they do not move the engine's
//!   cursor, so rows printed after one may sit where the image was.
//! - REP repeats a character the restorable state does not keep: after a
//!   restore, a REP before any other printed character repeats nothing.
//! - Rows are not reflowed: a resize cuts or pads them, and history rows from
//!   a wider screen wrap in a narrower terminal.
//! - Raw output is kept for `raw_rows` rows: a full-screen program that
//!   produces no rows keeps its raw output until rows follow.
//! - XTSAVE and XTRESTORE skip the screen modes 6, 47, 69, 1047, 1048 and 1049.

mod cell;
mod encode;
mod error;
mod grid;
mod log;
mod reader;
mod recorder;
mod store;
mod term;
#[cfg(test)]
mod testgen;

pub use cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, Intensity, LineKind, Row, Run, Underline,
};
pub use encode::Target;
pub use error::{Error, Result};
pub use log::RowRecord;
pub use reader::{Event, Reader, Restore};
pub use recorder::{Options, Recorder};
pub use store::{DirStore, MemStore, Store};
pub use term::{Dimensions, ExclusiveKind, Piece};
