use crate::term::Dimensions;

/// New variants may come in minor versions.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("a log already exists in this store")]
    Exists,
    #[error("no log in this store")]
    Missing,
    #[error("output before position {oldest} was compacted")]
    Compacted { oldest: u64 },
    #[error("{path} is corrupt: {reason}")]
    Corrupt { path: String, reason: String },
    #[error("invalid dimensions {}x{}: both must be at least 1", .0.cols, .0.rows)]
    InvalidDimensions(Dimensions),
    #[error("invalid cell size {width}x{height}: both must be at least 1")]
    InvalidCellSize { width: u16, height: u16 },
    #[error("an earlier store error left this recorder unusable; open the store again")]
    Failed,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub(crate) fn corrupt(path: &str, reason: impl std::fmt::Display) -> Error {
    Error::Corrupt {
        path: path.to_owned(),
        reason: reason.to_string(),
    }
}
