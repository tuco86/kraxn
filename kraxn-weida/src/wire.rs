//! What travels on a session's streams: frames of `u32 BE len` and a postcard
//! message.
//!
//! A stream opens with the client's [`Hello`], which names the newest
//! protocol version the client speaks, and the server's [`Welcome`], which
//! names the server's; the stream goes on in the older of the two. A server
//! older than the client that cannot read its hello answers that it did not
//! take it and ends the stream; the client may ask again in the server's
//! version.
//!
//! A message's kind is the index of its variant, and kinds are only
//! appended; a message grows fields only at its end, which an older receiver
//! ignores. A receiver skips a frame it cannot decode, of a kind it does not
//! know or grown past what it can read: frames carry their length, so the
//! stream stays in step. A message nested in another travels encoded, so
//! the outer one decodes even when the inner one does not.

use std::collections::BTreeMap;
use std::ops::Range;

use kraxn::{Cursor, Dimensions, Input, LogId, Target, TerminalInfo};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The longest hello a server reads, before it knows who is asking.
pub(crate) const HELLO_LIMIT: u32 = 64 << 10;
/// The longest frame a server reads from a client: input, sizes, requests.
pub(crate) const UP_LIMIT: u32 = 16 << 20;
/// The most rows a server answers one `Up::Rows` with; a viewer pages in
/// fewer.
pub(crate) const MAX_ROWS: u64 = 4096;
/// The longest frame a client reads from a server: restores and records.
pub(crate) const DOWN_LIMIT: u32 = 1 << 30;
/// The most bytes of live output one merged frame carries.
pub(crate) const MAX_MERGED_LIVE: usize = 1 << 20;

/// The newest version of the protocol this crate speaks.
pub const PROTOCOL_VERSION: u32 = 1;

/// What a participant may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Access {
    /// Watch and vote on the size.
    View,
    /// Also hold the lease, whose input reaches the program.
    Control,
}

/// The first frame a client sends: the newest protocol version it speaks,
/// then what it asks for, in that version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hello {
    pub version: u32,
    pub ask: Ask,
}

/// What a client asks for in its hello.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Ask {
    /// A viewer: a restore with `history_rows` rows, then live output, for
    /// `target`. `size` attaches it as a participant whose size counts. It
    /// gets the lower of `access` and what the server grants.
    View {
        session: String,
        target: Target,
        history_rows: u64,
        size: Option<(Dimensions, TerminalInfo)>,
        access: Access,
    },
    /// A replica at `cursor`; the server sends the records it lacks.
    Replicate { session: String, cursor: Cursor },
    /// The catalog: every session the peer may list, then their changes.
    Catalog,
}

/// A hello's version, and what it asks for when this version can read it.
/// `None` when not even the version decodes.
pub(crate) fn hello(frame: &[u8]) -> Option<(u32, Option<Ask>)> {
    let (version, ask) = postcard::take_from_bytes::<u32>(frame).ok()?;
    Some((version, decode(ask)))
}

/// The first frame a server sends on a stream it accepted: the newest
/// protocol version it speaks, and whether it took the hello. One that did
/// not ends the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Welcome {
    pub version: u32,
    pub accepted: bool,
}

/// What a viewer sends after its hello. Kinds are only appended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Up {
    Input(Input),
    /// Attaches the participant with this size, or changes it.
    Size(Dimensions, TerminalInfo),
    /// Rows of the log, answered with `Down::Rows` under the same id; the
    /// server answers at most 4096 of them, from the start of the range.
    Rows {
        id: u64,
        range: Range<u64>,
    },
    TakeControl,
    ReleaseControl,
    /// The answer to a `Down::ClipboardRead`.
    ClipboardReply(Vec<u8>),
}

/// What a server sends after its welcome. Kinds are only appended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Down {
    /// The screen to start from; live output follows. `position` is the
    /// output position the live output continues at, `rows` the log's
    /// history rows: ED 3 erased those before its start. Rows and positions
    /// are those of log `log` on every node that holds it.
    Restore {
        bytes: Vec<u8>,
        dims: Dimensions,
        position: u64,
        rows: Range<u64>,
        log: LogId,
    },
    /// Live output, and the log's history rows after it.
    Live {
        bytes: Vec<u8>,
        rows: Range<u64>,
    },
    /// The session's new size; live output after it is for that size.
    Resize(Dimensions),
    Rows {
        id: u64,
        first: u64,
        bytes: Vec<u8>,
    },
    /// Whether this participant now controls the session.
    Control(bool),
    /// A program reads the clipboard; answer with `Up::ClipboardReply`.
    ClipboardRead(Vec<u8>),
    /// The viewer fell behind and was dropped; join again for a restore.
    Lagged,
    /// Records for a replica, and its cursor after them.
    Records {
        bytes: Vec<u8>,
        cursor: Cursor,
    },
    /// For a participant a replica relays: a `Down` in postcard, decoded
    /// on its own so that a replica skips a kind it does not know.
    To {
        participant: u64,
        down: Vec<u8>,
    },
    /// A program wrote the clipboard (the OSC 52 sequence); for the
    /// participant in control.
    ClipboardWrite(Vec<u8>),
    /// A program asked for a desktop notification; every viewer gets it.
    Notification {
        title: String,
        body: String,
    },
    /// Why the server ends this stream: a replica's records or a viewer's
    /// output stop; the stream ends after it.
    Refused(Refusal),
    /// On a catalog stream: a session the peer may list, new or changed.
    Session(SessionInfo),
    /// On a catalog stream: every session was sent once; changes follow.
    Listed,
    /// On a catalog stream: a session was withdrawn, or the peer may no
    /// longer list it.
    Withdrawn {
        name: String,
    },
}

/// A session as a catalog lists it. New fields may come at the end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionInfo {
    pub name: String,
    /// The log it records or copies; `None` before the copy holds any.
    pub log: Option<LogId>,
    /// The screen size, once known.
    pub dims: Option<Dimensions>,
    /// Whether the node replays the log: only then are the titles, the
    /// working directory and the user variables known, and it serves
    /// restores and live output.
    pub replays: bool,
    pub title: String,
    pub icon: String,
    /// OSC 7, as received.
    pub cwd: Option<String>,
    /// OSC 1337 SetUserVar: name to value as received (base64).
    pub user_vars: BTreeMap<String, String>,
    /// The last OSC 9;4 the node saw, as received: `None` before one.
    pub progress: Option<Vec<u8>>,
    /// Whether a participant controls the session, as the node that records
    /// it knows; a replica's node does not.
    pub controlled: bool,
    /// The host's annotations of the log, key to value.
    pub annotations: BTreeMap<String, String>,
    /// The `at_micros` of `Recorder::finish`, once the log ended.
    pub finished: Option<u64>,
}

/// Why a server ends a stream. New variants may come.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Refusal {
    /// The session records log `log`, not the one the replica holds: its
    /// name was reused for a new log.
    OtherLog { log: LogId },
    /// The replica holds records the log lost.
    Diverged,
    /// The server holds a replica of a log that engine version `engine`
    /// records, which it stores but does not replay: no restore and no live
    /// output. The node that records the session serves them.
    OtherEngine { engine: u32 },
    /// The server's copy no longer holds the history before row
    /// `first_row`, where the replica's cursor lies: it was released. The
    /// replica catches up from another copy.
    Released { first_row: u64 },
}

/// What a replica relays upstream for its own participants. Kinds are only
/// appended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Relay {
    Join {
        participant: u64,
        access: Access,
        size: Option<(Dimensions, TerminalInfo)>,
    },
    /// An `Up` in postcard, decoded on its own like `Down::To`'s.
    Up {
        participant: u64,
        up: Vec<u8>,
    },
    Leave {
        participant: u64,
    },
    /// The replica's store holds the log up to `cursor`, and its end when
    /// `ended`.
    Acknowledge {
        cursor: Cursor,
        ended: bool,
    },
}

/// A frame: the body's length and the body. A body past `u32::MAX` bytes
/// says `u32::MAX`, which every reader refuses; `write` sends none.
pub(crate) fn encode<T: Serialize>(message: &T) -> Vec<u8> {
    let mut out = vec![0; 4];
    out = postcard::to_extend(message, out).expect("postcard serializes every message");
    let len = u32::try_from(out.len() - 4).unwrap_or(u32::MAX);
    out[..4].copy_from_slice(&len.to_be_bytes());
    out
}

/// A message's postcard, without a frame: for a message nested in another.
pub(crate) fn body<T: Serialize>(message: &T) -> Vec<u8> {
    postcard::to_stdvec(message).expect("postcard serializes every message")
}

/// The message `body` holds; `None` when it does not decode. Bytes after it
/// are fields of a newer version.
pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> Option<T> {
    postcard::from_bytes(body).ok()
}

/// The next frame's body, or `None` at the end of the stream. The buffer
/// grows with the bytes that arrive, never ahead of them to the length a
/// frame claims.
pub(crate) async fn read_frame(
    from: &mut (impl AsyncRead + Unpin),
    limit: u32,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0; 4];
    match from.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len);
    if len > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("a frame of {len} bytes, more than {limit}"),
        ));
    }
    let mut body = Vec::new();
    from.take(u64::from(len)).read_to_end(&mut body).await?;
    if body.len() != len as usize {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(body))
}

/// The next message that decodes, or `None` at the end of the stream; frames
/// that do not decode are skipped.
pub(crate) async fn read<T: DeserializeOwned>(
    from: &mut (impl AsyncRead + Unpin),
    limit: u32,
) -> std::io::Result<Option<T>> {
    while let Some(body) = read_frame(from, limit).await? {
        if let Some(message) = decode(&body) {
            return Ok(Some(message));
        }
    }
    Ok(None)
}

pub(crate) async fn write<T: Serialize>(
    to: &mut (impl AsyncWrite + Unpin),
    message: &T,
) -> std::io::Result<()> {
    let frame = encode(message);
    if frame.len() - 4 >= u32::MAX as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a frame longer than its length field holds",
        ));
    }
    to.write_all(&frame).await?;
    to.flush().await
}

/// `first` with the live output `next` has ready right after it appended,
/// up to [`MAX_MERGED_LIVE`] bytes: a program that writes line by line
/// makes an output call, and so a frame, per few bytes, and a viewer
/// behind on them gets them as one. Also returns the first frame `next`
/// gave that is not live output, which comes after the merged one.
pub(crate) fn merge_live(
    first: Down,
    mut next: impl FnMut() -> Option<Down>,
) -> (Down, Option<Down>) {
    let Down::Live {
        mut bytes,
        mut rows,
    } = first
    else {
        return (first, None);
    };
    let mut rest = None;
    while bytes.len() < MAX_MERGED_LIVE {
        match next() {
            Some(Down::Live {
                bytes: more,
                rows: after,
            }) => {
                bytes.extend_from_slice(&more);
                rows = after;
            }
            Some(other) => {
                rest = Some(other);
                break;
            }
            None => break,
        }
    }
    (Down::Live { bytes, rows }, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kraxn::{Key, KeyEvent, Modifiers};

    fn ask() -> Ask {
        Ask::View {
            session: "job/7".into(),
            target: Target::NATIVE,
            history_rows: 100,
            size: None,
            access: Access::View,
        }
    }

    #[test]
    fn frames_carry_their_length_and_message() {
        let up = Up::Input(Input::Key(KeyEvent::new(Key::Char('q'), Modifiers::CTRL)));
        let frame = encode(&up);
        let len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4);
        assert_eq!(decode::<Up>(&frame[4..]), Some(up));
    }

    #[tokio::test]
    async fn a_receiver_skips_frames_it_cannot_decode() {
        // A kind past the last one this version knows, then one it knows.
        let mut stream = encode(&(u32::MAX, "from a newer version"));
        stream.extend(encode(&Down::Lagged));
        let mut from = &stream[..];
        assert_eq!(
            read::<Down>(&mut from, DOWN_LIMIT).await.unwrap(),
            Some(Down::Lagged)
        );
        assert_eq!(read::<Down>(&mut from, DOWN_LIMIT).await.unwrap(), None);
    }

    fn live(bytes: &[u8], rows: Range<u64>) -> Down {
        Down::Live {
            bytes: bytes.to_vec(),
            rows,
        }
    }

    #[test]
    fn queued_live_output_joins_the_first_and_stops_at_another_frame() {
        let mut queue = vec![
            live(b"2\r\n", 0..2),
            Down::Control(true),
            live(b"4\r\n", 0..4),
        ]
        .into_iter();
        let (merged, rest) = merge_live(live(b"1\r\n", 0..1), || queue.next());
        assert_eq!(merged, live(b"1\r\n2\r\n", 0..2));
        assert_eq!(rest, Some(Down::Control(true)));
        assert_eq!(queue.next(), Some(live(b"4\r\n", 0..4)), "left in order");
    }

    #[test]
    fn a_frame_other_than_live_output_is_never_merged() {
        let mut queue = vec![live(b"x", 0..1)].into_iter();
        let (merged, rest) = merge_live(Down::Lagged, || queue.next());
        assert_eq!((merged, rest), (Down::Lagged, None));
        assert_eq!(queue.next(), Some(live(b"x", 0..1)));
    }

    #[test]
    fn a_merged_frame_stops_growing_past_its_bound() {
        let chunk = vec![b'y'; MAX_MERGED_LIVE / 2];
        let mut queue = (1..=4u64).map(|n| live(&chunk, 0..n));
        let (merged, _) = merge_live(live(&chunk, 0..0), || queue.next());
        let Down::Live { bytes, rows } = merged else {
            panic!("live output");
        };
        assert_eq!(bytes.len(), MAX_MERGED_LIVE);
        assert_eq!(rows, 0..1);
        assert_eq!(queue.next(), Some(live(&chunk, 0..2)), "the rest waits");
    }

    #[test]
    fn a_message_ignores_fields_a_newer_version_appended() {
        let mut frame = encode(&Down::Control(true));
        frame.extend([7, 7, 7]);
        assert_eq!(decode::<Down>(&frame[4..]), Some(Down::Control(true)));
    }

    #[test]
    fn a_hello_names_its_version_even_when_its_ask_is_unreadable() {
        let hello = Hello {
            version: PROTOCOL_VERSION,
            ask: ask(),
        };
        assert_eq!(
            super::hello(&encode(&hello)[4..]),
            Some((PROTOCOL_VERSION, Some(ask())))
        );
        let newer = encode(&(PROTOCOL_VERSION + 1, u32::MAX, "an ask of a newer version"));
        assert_eq!(
            super::hello(&newer[4..]),
            Some((PROTOCOL_VERSION + 1, None))
        );
        assert_eq!(super::hello(&[0xff]), None);
    }

    /// Protocol 1 carries kraxn's `Cursor`, `Target`, `Dimensions` and
    /// `TerminalInfo` inline: a kraxn version that changes their encoding
    /// changes the protocol, which then needs a new `PROTOCOL_VERSION`.
    #[test]
    fn the_kraxn_types_on_the_wire_keep_their_encoding() {
        let view = Ask::View {
            session: String::new(),
            target: Target::FULL,
            history_rows: 0,
            size: Some((Dimensions { cols: 80, rows: 24 }, TerminalInfo::default())),
            access: Access::Control,
        };
        let replicate = Ask::Replicate {
            session: String::new(),
            cursor: Cursor::default(),
        };
        let digest = |bytes: &[u8]| {
            bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            })
        };
        // A view's access is its last field: the bytes before it keep
        // protocol 1's encoding of the kraxn types.
        let view = body(&view);
        let (access, before) = view.split_last().unwrap();
        assert_eq!(
            (body(&replicate), digest(before), *access),
            (vec![1, 0, 0, 0, 0, 0, 0, 0], 6801258037256030967, 1)
        );
    }
}
