//! What travels on a session's streams: frames of `u32 BE len` and a postcard
//! message.

use std::ops::Range;

use kraxn::{Cursor, Dimensions, Input, Target, TerminalInfo};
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

/// What a participant may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Access {
    /// Watch and vote on the size.
    View,
    /// Also hold the lease, whose input reaches the program.
    Control,
}

/// The first frame a client sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Hello {
    /// A viewer: a restore with `history_rows` rows, then live output, for
    /// `target`. `size` attaches it as a participant whose size counts.
    View {
        session: String,
        target: Target,
        history_rows: u64,
        size: Option<(Dimensions, TerminalInfo)>,
    },
    /// A replica at `cursor`; the server sends the records it lacks.
    Replicate { session: String, cursor: Cursor },
}

/// What a viewer sends after its hello.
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

/// What a server sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Down {
    /// The screen to start from; live output follows. `position` is the
    /// output position the live output continues at, `rows` the log's
    /// history rows: ED 3 erased those before its start.
    Restore {
        bytes: Vec<u8>,
        dims: Dimensions,
        position: u64,
        rows: Range<u64>,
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
    /// For a participant a replica relays.
    To {
        participant: u64,
        down: Box<Down>,
    },
    /// A program wrote the clipboard (the OSC 52 sequence); for the
    /// participant in control.
    ClipboardWrite(Vec<u8>),
    /// A program asked for a desktop notification; every viewer gets it.
    Notification {
        title: String,
        body: String,
    },
}

/// What a replica relays upstream for its own participants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Relay {
    Join {
        participant: u64,
        access: Access,
        size: Option<(Dimensions, TerminalInfo)>,
    },
    Up {
        participant: u64,
        up: Up,
    },
    Leave {
        participant: u64,
    },
}

pub(crate) fn encode<T: Serialize>(message: &T) -> Vec<u8> {
    let mut out = vec![0; 4];
    out = postcard::to_extend(message, out).expect("postcard serializes every message");
    let len = (out.len() - 4) as u32;
    out[..4].copy_from_slice(&len.to_be_bytes());
    out
}

pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> std::io::Result<T> {
    postcard::from_bytes(body).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The next frame's message, or `None` at the end of the stream. The buffer
/// grows with the bytes that arrive, never ahead of them to the length a
/// frame claims.
pub(crate) async fn read<T: DeserializeOwned>(
    from: &mut (impl AsyncRead + Unpin),
    limit: u32,
) -> std::io::Result<Option<T>> {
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
    decode(&body).map(Some)
}

pub(crate) async fn write<T: Serialize>(
    to: &mut (impl AsyncWrite + Unpin),
    message: &T,
) -> std::io::Result<()> {
    to.write_all(&encode(message)).await?;
    to.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use kraxn::{Key, KeyEvent, Modifiers};

    #[test]
    fn frames_carry_their_length_and_message() {
        let up = Up::Input(Input::Key(KeyEvent::new(Key::Char('q'), Modifiers::CTRL)));
        let frame = encode(&up);
        let len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4);
        assert_eq!(decode::<Up>(&frame[4..]).unwrap(), up);
        let hello = Hello::View {
            session: "job/7".into(),
            target: Target::NATIVE,
            history_rows: 100,
            size: None,
        };
        assert_eq!(decode::<Hello>(&encode(&hello)[4..]).unwrap(), hello);
        assert!(decode::<Down>(&[0xff, 0xff]).is_err());
    }
}
