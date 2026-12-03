//! kraxn sessions over weida: viewers, replicas and catalogs on other nodes.
//!
//! A [`Server`] registers three endpoints on a weida `Listener`.
//! [`VIEW_PATH`] serves viewers: each opens one exchange, says which session
//! and [`kraxn::Target`] it wants, gets a restore and then the live output
//! through an adapter of its own, and sends input, its size and requests for
//! rows on the same stream. [`REPLICATE_PATH`] serves replicas: the records a
//! cursor lacks, then new ones as the log grows, and the participants the
//! replica relays; the replica acknowledges the cursor its store holds.
//! [`CATALOG_PATH`] serves a [`Catalog`]: every session the peer may list
//! ([`SessionInfo`]: log, size, titles, directory, user variables, progress,
//! control, annotations, end), then their changes.
//!
//! The host publishes a session from its recorder ([`Server::publish`]),
//! calls [`Session::output`] after every call that recorded output, and
//! applies the session's [`Event`]s: input from the participant in control,
//! the size the participants ask for, answers to clipboard reads, and
//! replicas' acknowledgements, after which its policy may release history.
//! A replica's node calls [`follow`] instead: it keeps a replica current and
//! publishes it, and its participants reach the recorder's session through
//! it.
//!
//! Every stream is admitted by an [`Authorize`] callback, from the peer's
//! weida identity, the session's name and what is [`Asked`]; it decides
//! whether the peer sees the session in the catalog, may view it, control
//! it or copy it. A viewer whose output falls behind is dropped with
//! `Down::Lagged` and joins again for a restore.
//!
//! Frames are `u32 BE len` and a postcard message ([`Up`], [`Down`]). Every
//! stream opens with the client's [`PROTOCOL_VERSION`] and the server's, and
//! goes on in the older of the two; a server too old for a client's hello
//! ends the stream, and the client gets [`Error::Protocol`]. A message's kind
//! is its variant's index and kinds are only appended; a receiver skips a
//! frame it cannot decode, so nodes of different versions keep talking.

mod catalog;
mod client;
mod hub;
mod server;
mod wire;

pub use client::{Catalog, Error, Following, View, follow};
pub use hub::Event;
pub use server::{
    Asked, Authorize, CATALOG_PATH, REPLICATE_PATH, Server, Session, Source, VIEW_PATH,
};
pub use wire::{Access, Down, PROTOCOL_VERSION, Refusal, SessionInfo, Up};
