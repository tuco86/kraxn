//! What the host records about a log besides the PTY's output: annotations
//! and the end.
//!
//! An annotation is a key and a value, both UTF-8, set by
//! `Recorder::annotate` and stored as an optional raw record (kind
//! `ANNOTATION`, payload the key and value in postcard). An empty value
//! removes the key. Every keyframe carries the annotations as they stand,
//! so compaction never loses the latest value of a key. `Recorder::finish`
//! writes an end record (kind `END`, no payload) as the log's last record.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Corruption, Error, Result, corrupt, undecodable};
use crate::log::{ANNOTATION, END};

/// The longest key, in bytes; a key is never empty.
pub const MAX_ANNOTATION_KEY: usize = 256;
/// The longest value, in bytes.
pub const MAX_ANNOTATION_VALUE: usize = 64 << 10;
/// The most keys a log holds at once.
pub const MAX_ANNOTATIONS: usize = 1024;

/// The value of an annotation and when it was set. New fields may come in
/// minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LogAnnotation {
    pub value: String,
    pub at_micros: u64,
}

/// A log's annotations by key.
pub type LogAnnotations = BTreeMap<String, LogAnnotation>;

/// The annotations of a log and when it ended, as its newest keyframe and
/// the raw records after it say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Meta {
    pub annotations: LogAnnotations,
    /// The `at_micros` of the end record.
    pub finished: Option<u64>,
}

impl Meta {
    /// Applies an annotation or end record; false for a record of another
    /// kind. `path` names the payload in errors.
    pub fn apply(&mut self, kind: u8, at_micros: u64, payload: &[u8], path: &str) -> Result<bool> {
        match kind {
            ANNOTATION => {
                let (key, value) = decode(payload, path)?;
                self.set(at_micros, key, value);
                Ok(true)
            }
            END => {
                self.finished = Some(at_micros);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Sets `key` to `value`, or removes it for an empty value.
    pub fn set(&mut self, at_micros: u64, key: &str, value: &str) {
        if value.is_empty() {
            self.annotations.remove(key);
        } else {
            self.annotations.insert(
                key.to_owned(),
                LogAnnotation {
                    value: value.to_owned(),
                    at_micros,
                },
            );
        }
    }

    /// Whether setting `key` to `value` changes anything; an error when it
    /// breaks a limit.
    pub fn changes(&self, key: &str, value: &str) -> Result<bool> {
        if key.is_empty() || key.len() > MAX_ANNOTATION_KEY || value.len() > MAX_ANNOTATION_VALUE {
            return Err(Error::InvalidAnnotation);
        }
        let current = self.annotations.get(key).map(|a| a.value.as_str());
        if current.unwrap_or_default() == value {
            return Ok(false);
        }
        if current.is_none() && self.annotations.len() >= MAX_ANNOTATIONS {
            return Err(Error::InvalidAnnotation);
        }
        Ok(true)
    }
}

/// An annotation record's payload.
pub(crate) fn encode(key: &str, value: &str) -> Vec<u8> {
    postcard::to_allocvec(&(key, value)).expect("postcard serializes strings")
}

/// The key and value an annotation record's payload holds.
pub(crate) fn decode<'a>(payload: &'a [u8], path: &str) -> Result<(&'a str, &'a str)> {
    postcard::from_bytes(payload).map_err(|e| undecodable(path, e))
}

/// Appends the annotations a keyframe carries, in postcard, to `out`.
pub(crate) fn encode_annotations(annotations: &LogAnnotations, out: &mut Vec<u8>) {
    *out = postcard::to_extend(annotations, std::mem::take(out))
        .expect("postcard serializes annotations");
}

pub(crate) fn decode_annotations(bytes: &[u8], path: &str) -> Result<LogAnnotations> {
    let (annotations, rest) = postcard::take_from_bytes(bytes).map_err(|e| undecodable(path, e))?;
    if !rest.is_empty() {
        return Err(corrupt(path, Corruption::Undecodable));
    }
    Ok(annotations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_value_removes_and_limits_hold() {
        let mut meta = Meta::default();
        assert!(meta.changes("command", "make").unwrap());
        meta.set(1, "command", "make");
        assert!(!meta.changes("command", "make").unwrap(), "the same value");
        assert!(
            !meta.changes("gone", "").unwrap(),
            "removing what is absent"
        );
        meta.set(2, "command", "");
        assert!(meta.annotations.is_empty());

        for (key, value) in [
            ("", "x"),
            (&"k".repeat(MAX_ANNOTATION_KEY + 1)[..], "x"),
            ("k", &"v".repeat(MAX_ANNOTATION_VALUE + 1)[..]),
        ] {
            assert!(matches!(
                meta.changes(key, value),
                Err(Error::InvalidAnnotation)
            ));
        }
        for n in 0..MAX_ANNOTATIONS {
            meta.set(3, &n.to_string(), "x");
        }
        assert!(matches!(
            meta.changes("one more", "x"),
            Err(Error::InvalidAnnotation)
        ));
        assert!(
            meta.changes("0", "y").unwrap(),
            "an existing key still changes"
        );
    }
}
