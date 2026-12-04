//! Errors of the public API.

use std::fmt;
use std::sync::Arc;

use crate::log::LogId;
use crate::term::Dimensions;

/// What went wrong. New variants may come in minor versions.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A store call failed.
    Store(StoreError),
    /// `Recorder::create` found a log in the store.
    Exists,
    /// The store holds no log.
    Missing,
    /// Output before `oldest` was compacted.
    Compacted {
        oldest: u64,
    },
    /// An object of the log does not hold what the format says.
    Corrupt {
        path: String,
        kind: Corruption,
        /// The decoder's error, when a decoder failed.
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    InvalidDimensions(Dimensions),
    InvalidCellSize {
        width: u16,
        height: u16,
    },
    /// An earlier store error left the recorder or replica unusable: open
    /// the store again. It is the store error that did.
    Failed(StoreError),
    /// A replica's cursor is ahead of the log it asks: the log lost records
    /// the replica holds, for example with a torn tail after a power loss.
    Diverged,
    /// A keyframe of another engine version: replaying the raw output after
    /// it could differ from what the recorder made of it.
    OtherEngine {
        found: u32,
    },
    /// Bytes that are no record stream, or records out of order.
    InvalidRecords,
    /// A record of a required kind this version does not know: the log
    /// comes from a newer version.
    UnknownRecord {
        kind: u8,
    },
    /// A replica and the node it follows hold different logs: `found` is the
    /// log of the node that sends records, which the replica's cursor or
    /// store does not name. A session name was reused for a new log.
    OtherLog {
        found: LogId,
    },
    /// An annotation's key is empty or longer than `MAX_ANNOTATION_KEY`,
    /// its value longer than `MAX_ANNOTATION_VALUE`, or it would be the
    /// log's key past `MAX_ANNOTATIONS`.
    InvalidAnnotation,
    /// `Recorder::finish` ended the log: nothing more is recorded.
    Finished,
    /// A replica's cursor lies before what the log still holds: a release
    /// dropped the history from its cursor up to `first_row`. It catches up
    /// from another copy, or starts anew.
    Released {
        first_row: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Store(e) => e.fmt(f),
            Error::Exists => f.write_str("a log already exists in this store"),
            Error::Missing => f.write_str("no log in this store"),
            Error::Compacted { oldest } => {
                write!(f, "output before position {oldest} was compacted")
            }
            Error::Corrupt { path, kind, .. } => write!(f, "{path} is corrupt: {kind}"),
            Error::InvalidDimensions(d) => write!(
                f,
                "invalid dimensions {}x{}: both must be at least 1",
                d.cols, d.rows
            ),
            Error::InvalidCellSize { width, height } => write!(
                f,
                "invalid cell size {width}x{height}: both must be at least 1"
            ),
            Error::Failed(_) => f.write_str(
                "an earlier store error left this recorder or replica unusable; open the store again",
            ),
            Error::Diverged => f.write_str("the replica holds records this log does not"),
            Error::OtherEngine { found } => write!(
                f,
                "a keyframe of engine version {found}, not {}",
                crate::term::ENGINE_VERSION
            ),
            Error::InvalidRecords => f.write_str("the records are invalid or out of order"),
            Error::UnknownRecord { kind } => write!(
                f,
                "a record of kind {kind}, which this version does not know"
            ),
            Error::OtherLog { found } => write!(f, "the records are of another log, {found}"),
            Error::InvalidAnnotation => f.write_str(
                "an annotation key must be 1 to 256 bytes, its value at most 64 KiB, and a log holds at most 1024 keys",
            ),
            Error::Finished => f.write_str("the log has ended"),
            Error::Released { first_row } => write!(
                f,
                "the log was released before row {first_row}, past the replica's cursor"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Store(e) => e.source(),
            Error::Corrupt { source, .. } => source.as_deref().map(|e| e as _),
            Error::Failed(e) => Some(e),
            _ => None,
        }
    }
}

/// How an object of the log is corrupt. New variants may come in minor versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Corruption {
    /// It does not decode.
    Undecodable,
    /// A keyframe of a format version this kraxn does not know.
    UnknownVersion { found: u32 },
    /// A record of a required kind this kraxn does not know.
    UnknownKind { kind: u8 },
    /// It disagrees with the rest of the log: a keyframe, row or index names
    /// what the store lacks, or ids and counts do not match.
    Inconsistent,
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Corruption::Undecodable => f.write_str("it does not decode"),
            Corruption::UnknownVersion { found } => write!(f, "unknown format version {found}"),
            Corruption::UnknownKind { kind } => write!(f, "a record of unknown kind {kind}"),
            Corruption::Inconsistent => f.write_str("it does not agree with the rest of the log"),
        }
    }
}

/// The `Store` call that failed. New variants may come in minor versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreOp {
    List,
    Size,
    Read,
    Append,
    Put,
    Truncate,
    Remove,
    /// `Store::sync`, which names no object.
    Sync,
}

impl fmt::Display for StoreOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StoreOp::List => "list",
            StoreOp::Size => "get the size of",
            StoreOp::Read => "read",
            StoreOp::Append => "append to",
            StoreOp::Put => "replace",
            StoreOp::Truncate => "truncate",
            StoreOp::Remove => "remove",
            StoreOp::Sync => "sync the store",
        })
    }
}

/// A failed store call: which call, on which object, and the I/O error.
#[derive(Clone, Debug)]
pub struct StoreError {
    op: StoreOp,
    path: String,
    io: Arc<std::io::Error>,
}

impl StoreError {
    pub fn op(&self) -> StoreOp {
        self.op
    }

    /// The object, or the directory of a `List`; empty for a `Sync`.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn io(&self) -> &std::io::Error {
        &self.io
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot {}", self.op)?;
        if !self.path.is_empty() {
            write!(f, " {}", self.path)?;
        }
        Ok(())
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.io)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Names the store call and object an I/O error came from.
pub(crate) trait StoreContext<T> {
    fn at(self, op: StoreOp, path: &str) -> Result<T>;
}

impl<T> StoreContext<T> for std::io::Result<T> {
    fn at(self, op: StoreOp, path: &str) -> Result<T> {
        self.map_err(|io| {
            Error::Store(StoreError {
                op,
                path: path.to_owned(),
                io: Arc::new(io),
            })
        })
    }
}

pub(crate) fn corrupt(path: &str, kind: Corruption) -> Error {
    Error::Corrupt {
        path: path.to_owned(),
        kind,
        source: None,
    }
}

pub(crate) fn undecodable(
    path: &str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> Error {
    Error::Corrupt {
        path: path.to_owned(),
        kind: Corruption::Undecodable,
        source: Some(Box::new(source)),
    }
}
