//! kraxn (Bavarian "Kraxn", the frame a load is carried on, on the back)
//! sits between a PTY and any number of terminals.
//!
//! A [`Recorder`] takes the bytes a PTY produces and returns them as an
//! [`Output`] for live viewing. Along the way it keeps:
//!
//! - the raw stream with timestamps, byte-exact, read back by
//!   [`Reader::events`];
//! - every row that scrolls off the primary screen, and the lines left on it
//!   when the log ends, compacted (a progress bar's thousands of redraws
//!   leave one row), endless in zstd-compressed blocks, read back in pages
//!   by [`Reader::rows`];
//! - keyframes of the screen, from which [`Reader::restore`] brings a newly
//!   attached terminal to the exact current state: screens, cursor, modes,
//!   keyboard flags, margins, titles, palette.
//!
//! # Queries and side effects
//!
//! kraxn behaves like the terminal itself, as tmux and screen do: it answers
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
//! # Input and participants
//!
//! Participants send [`Input`]: keys as the kitty keyboard protocol models
//! them, mouse events, pastes and focus changes. [`Recorder::encode_input`]
//! turns them into the bytes the program expects under its current modes, so
//! no terminal needs to know them. [`Attachments`] picks the size and
//! terminal info among the participants and holds the lease of the one in
//! control; without participants the session runs headless.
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
//! Kitty graphics, iTerm2 inline files and sixel graphics are decoded and
//! stored outside the stream: images as lossless WebP under the hash of their
//! pixels ([`Reader::image`]), each [`Placement`] once beside the rows
//! ([`Reader::placements`]). Rows carry only [`ImageMark`]s, so any block of
//! rows draws exactly its part of an image. Live output, restores and pages
//! carry kraxn's own image records ([`native`]), which programs cannot
//! forge; an [`Adapter`] per viewer turns them into the viewer's
//! [`ImageForm`]: kept for a renderer that draws them, kitty graphics for a
//! VT terminal, or nothing.
//!
//! # Replicas
//!
//! A [`Replica`] keeps a copy of a log on another node. It asks with its
//! [`Cursor`] what it lacks (`records_since` of the recorder, a reader or
//! another replica), stores the records and replays their raw output, so it
//! serves restores and a live stream like the recorder, and pages through a
//! [`Reader`] on its store. It produces no rows or keyframes of its own. It
//! stores a log of another engine version too, but replays only keyframes of
//! its own: restores and live output need the recorder's engine.
//!
//! # Boundary
//!
//! The library does no I/O but through its [`Store`] (an in-memory
//! [`MemStore`]; the crate `kraxn-fs` keeps a log in a directory), starts
//! no processes and reads no clock: time comes in as `at_micros`.
//!
//! # Limits
//!
//! - REP repeats a character the restorable state does not keep: after a
//!   restore, a REP before any other printed character repeats nothing.
//! - Rows are not reflowed: a resize cuts or pads them, and history rows from
//!   a wider screen wrap in a narrower terminal.
//! - Raw output is kept for `raw_rows` rows or `raw_bytes` bytes, whichever
//!   is less: a full-screen program that produces no rows keeps about the
//!   last `raw_bytes` of it.
//! - XTSAVE and XTRESTORE skip the screen modes 6, 47, 69, 1047, 1048 and 1049.
//! - PTY output cannot make the engine grow without bound: oversized images,
//!   sequences and uploads are dropped as undecodable or unknown input, and
//!   title, keyboard, mark, variable and image id collections keep their
//!   newest entries. The README lists the values.

mod adapter;
mod attach;
mod cell;
mod codec;
mod encode;
mod error;
mod grid;
mod history;
mod image;
mod input;
mod kitty;
mod log;
mod meta;
pub mod native;
mod notify;
mod reader;
mod recorder;
mod replica;
mod reply;
mod store;
mod term;
#[cfg(test)]
mod testalloc;
#[cfg(test)]
mod testgen;

pub use adapter::Adapter;
pub use attach::{Attachments, ControlPolicy, SizePolicy};
pub use cell::{
    Annotation, Attrs, Blink, Color, Hyperlink, ImageMark, Intensity, LineKind, Placement, Row,
    Run, Underline,
};
pub use encode::{ImageForm, Target};
pub use error::{Corruption, Error, Result, StoreError, StoreOp};
pub use image::{ImageHash, ImageSource, Medium, NoImageSource};
pub use input::{
    Input, Key, KeyEvent, KeyKind, Modifiers, MouseButton, MouseEvent, MouseKind,
    clipboard_contents, clipboard_reply, clipboard_targets,
};
pub use log::{LogId, PlacementRecord, RowRecord};
pub use meta::{
    LogAnnotation, LogAnnotations, MAX_ANNOTATION_KEY, MAX_ANNOTATION_VALUE, MAX_ANNOTATIONS,
};
pub use reader::{Event, Reader, Restore};
pub use recorder::{Options, Recorder};
pub use replica::{Cursor, Replica, split_records};
pub use store::{MemStore, Store};
pub use term::{Dimensions, Output, Signal, Status, TerminalInfo};

/// The version XTVERSION reports (`kraxn <VERSION>`); a host that names the
/// terminal to its programs (`TERM_PROGRAM_VERSION`) gives the same.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
