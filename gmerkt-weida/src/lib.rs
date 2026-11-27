//! gmerkt sessions over weida: viewers and replicas on other nodes.
//!
//! A [`Server`] registers two endpoints on a weida `Listener`.
//! [`VIEW_PATH`] serves viewers: each opens one exchange, says which session
//! and [`gmerkt::Target`] it wants, gets a restore and then the live output
//! through an adapter of its own, and sends input, its size and requests for
//! rows on the same stream. [`REPLICATE_PATH`] serves replicas: the records a
//! cursor lacks, then new ones as the log grows, and the participants the
//! replica relays.
//!
//! The host publishes a session from its recorder ([`Server::publish`]),
//! calls [`Session::output`] after every call that recorded output, and
//! applies the session's [`Event`]s: input from the participant in control,
//! the size the participants ask for, answers to clipboard reads. A replica's
//! node calls [`follow`] instead: it keeps a replica current and publishes it,
//! and its participants reach the recorder's session through it.
//!
//! Every stream is admitted by an [`Authorize`] callback, from the peer's
//! weida identity and the session's name; it decides whether a participant
//! may only view or may also control. A viewer whose output falls behind is
//! dropped with `Down::Lagged` and joins again for a restore.
//!
//! Frames are `u32 BE len` and a postcard message ([`Up`], [`Down`]).

mod client;
mod hub;
mod server;
mod wire;

pub use client::{Error, Following, View, follow};
pub use hub::Event;
pub use server::{Authorize, REPLICATE_PATH, Server, Session, Source, VIEW_PATH};
pub use wire::{Access, Down, Up};
