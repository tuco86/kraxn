//! kraxn sessions over weida: viewers, replicas and catalogs on other nodes.
//!
//! A [`Server`] registers three endpoints on a weida `Listener`, or none
//! ([`Server::detached`]) when the host hands it streams it routed itself
//! ([`Server::serve_stream`]). [`VIEW_PATH`] serves viewers: each opens one
//! exchange, says which session and [`kraxn::Target`] it wants, gets a
//! restore and then the live output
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
//! Clients open their streams through a [`Dial`]: a weida `Requester`
//! connected to the endpoint, or the host's own route, which hands over a
//! [`Duplex`].
//!
//! Every stream of a listener is admitted by an [`Authorize`] callback,
//! from the peer's weida identity, the session's name and what is
//! [`Asked`]; it decides whether the peer may open the catalog, sees the
//! session in it, may view it, control it or copy it. A stream the host
//! hands over comes with the access the host decided. A replica's
//! acknowledgement is its peer's claim: a host releases history only for
//! peers it trusts to archive.
//!
//! What a peer sends is bounded: a participant's size counts only within
//! `kraxn::Dimensions::MAX`, a restore carries at most 4,096 history rows,
//! a replica relays at most 256 participants, unanswered clipboard reads
//! stay at 16. A viewer or relayed participant whose output falls behind is
//! dropped (a viewer gets `Down::Lagged` and joins again for a restore), as
//! are a replica's viewers when its screen starts anew from a keyframe.
//! Dropping a [`Session`] ends its streams.
//!
//! Frames are `u32 BE len` and a postcard message ([`Up`], [`Down`]). Every
//! stream opens with the client's [`PROTOCOL_VERSION`] and the server's, and
//! goes on in the older of the two; a server too old for a client's hello
//! ends the stream, and the client gets [`Error::Protocol`]. A message's kind
//! is its variant's index and kinds are only appended; a receiver skips a
//! frame it cannot decode, so nodes of different versions keep talking.

mod catalog;
mod client;
mod duplex;
mod hub;
mod server;
mod wire;

pub use client::{Catalog, Error, Following, View, follow};
pub use duplex::{Dial, Duplex, Finishing};
pub use hub::Event;
pub use server::{
    Asked, Authorize, CATALOG_PATH, REPLICATE_PATH, Server, Session, Source, VIEW_PATH,
};
pub use wire::{Access, Down, PROTOCOL_VERSION, Refusal, SessionInfo, Up};
