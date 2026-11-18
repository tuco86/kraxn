//! gmerkt (Bavarian "gemerkt", remembered) sits between a PTY and any number
//! of terminals.
//!
//! A [`Recorder`] takes the bytes a PTY produces and returns them as an
//! [`Output`] for live viewing. Along the way it keeps:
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
//! # Queries and side effects
//!
//! gmerkt behaves like the terminal itself, as tmux and screen do: it answers
//! every query (DA, CPR, DECRQM, DECRQSS, XTGETTCAP, XTVERSION, sizes,
//! colours) from its model into [`Output::reply`], which goes to the PTY, and
//! no query reaches an attached terminal. Cell size and colours come from the
//! host as [`TerminalInfo`]. Side effects reach the host as [`Signal`]s, so a
//! host that shows no terminal still learns about them: titles, working
//! directory, user variables, progress, the bell, notifications and the
//! clipboard. The bell, notifications and clipboard sequences are kept out
//! of [`Output::shared`], which goes to every attached terminal. A restore
//! never replays them. Keystrokes and pastes are not recorded.
//!
//! # Raw and synthesized bytes
//!
//! [`Output::shared`] is the PTY's bytes minus queries and side effects;
//! [`Reader::events`] are the PTY's own bytes. Rows and restores are
//! synthesized by encoding the engine's model, downgraded for a [`Target`]
//! that lacks a feature. Sequences the engine does not model pass through
//! live but are absent from a restore.
//!
//! # Images
//!
//! Kitty graphics are decoded and stored outside the stream: images as
//! lossless WebP under the hash of their pixels ([`Reader::image`]), each
//! [`Placement`] once beside the rows ([`Reader::placements`]). Rows carry
//! only [`ImageMark`]s, so any block of rows draws exactly its part of an
//! image. VT terminals get direct kitty transfers and placements under wire
//! ids gmerkt assigns; a native renderer turns `Options::inline_images` off
//! and follows [`Signal::ImagePlaced`] and [`Signal::ImageRemoved`].
//!
//! # Boundary
//!
//! The library does no I/O but through its [`Store`] (an in-memory
//! [`MemStore`] and a filesystem [`DirStore`]), starts no processes and reads
//! no clock: time comes in as `at_micros`.
//!
//! # Limits
//!
//! - Sixel images and iTerm2 inline files are kept as raw sequences anchored
//!   at the cell where they started; they do not move the engine's cursor, so
//!   rows printed after one may sit where the image was.
//! - REP repeats a character the restorable state does not keep: after a
//!   restore, a REP before any other printed character repeats nothing.
//! - Rows are not reflowed: a resize cuts or pads them, and history rows from
//!   a wider screen wrap in a narrower terminal.
//! - Raw output is kept for `raw_rows` rows: a full-screen program that
//!   produces no rows keeps its raw output until rows follow.
//! - XTSAVE and XTRESTORE skip the screen modes 6, 47, 69, 1047, 1048 and 1049.

mod attach;
mod cell;
mod encode;
mod error;
mod grid;
mod image;
mod kitty;
mod log;
mod reader;
mod recorder;
mod reply;
mod store;
mod term;
#[cfg(test)]
mod testgen;

pub use attach::{Attachments, SizePolicy};
pub use cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, ImageMark, Intensity, LineKind, Placement, Row,
    Run, Underline,
};
pub use encode::Target;
pub use error::{Error, Result};
pub use image::ImageHash;
pub use log::{PlacementRecord, RowRecord};
pub use reader::{Event, Reader, Restore};
pub use recorder::{Options, Recorder};
pub use store::{DirStore, MemStore, Store};
pub use term::{Dimensions, Output, Signal, TerminalInfo};
