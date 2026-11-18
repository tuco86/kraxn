//! The layout of a log in a store, shared by the recorder and the reader.
//!
//! - `out/<start>`: the raw log from output position `start`, as records of
//!   `u8 kind, u64 LE at_micros, u64 LE len` and a payload. A new file starts
//!   at every keyframe.
//! - `keys/<position>`: a postcard `Keyframe`.
//! - `rows/<first>.seg`: rows as `u64 LE len` and a postcard `RowRecord`.
//! - `rows/<first>.idx`: per row of the segment `u64 LE` offset and `u64 LE` at_micros.
//!
//! Numbers are 20-digit zero-padded decimals. A record whose length runs past
//! the end of its object is a torn tail: readers stop there.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::cell::Row;
use crate::error::{Result, corrupt};
use crate::store::Store;
use crate::term::{Dimensions, State, TerminalInfo};

pub(crate) const OUTPUT: u8 = 1;
pub(crate) const RESIZE: u8 = 2;
pub(crate) const FOCUS: u8 = 3;
pub(crate) const TERMINAL: u8 = 5;
pub(crate) const HEADER: u64 = 17;
const IDX_ENTRY: u64 = 16;
const KEYFRAME_VERSION: u32 = 1;
/// Enough for the header fields of a keyframe in postcard's varints.
const KEY_HEAD_LEN: u64 = 64;

/// A row that left the screen, with its id and where in the output it froze.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowRecord {
    pub id: u64,
    /// Output position after the sequence that froze the row.
    pub position: u64,
    pub at_micros: u64,
    pub row: Row,
}

pub(crate) fn out_path(start: u64) -> String {
    format!("out/{start:020}")
}

pub(crate) fn key_path(position: u64) -> String {
    format!("keys/{position:020}")
}

fn seg_path(first: u64) -> String {
    format!("rows/{first:020}.seg")
}

fn idx_path(first: u64) -> String {
    format!("rows/{first:020}.idx")
}

/// The numbers named by the objects under `dir` ending in `suffix`, sorted.
pub(crate) fn numbers(store: &impl Store, dir: &str, suffix: &str) -> Result<Vec<u64>> {
    let mut numbers: Vec<u64> = store
        .list(dir)?
        .iter()
        .filter_map(|name| name.strip_suffix(suffix)?.parse().ok())
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

pub(crate) fn record(kind: u8, at_micros: u64, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER as usize + payload.len());
    bytes.push(kind);
    bytes.extend_from_slice(&at_micros.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

pub(crate) fn resize_payload(dims: Dimensions) -> [u8; 4] {
    let [c0, c1] = dims.cols.to_le_bytes();
    let [r0, r1] = dims.rows.to_le_bytes();
    [c0, c1, r0, r1]
}

pub(crate) fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// One record of a raw log.
pub(crate) struct Record {
    pub kind: u8,
    pub at_micros: u64,
    pub payload: Vec<u8>,
}

impl Record {
    pub fn dims(&self, path: &str) -> Result<Dimensions> {
        match self.payload[..] {
            [c0, c1, r0, r1] => Ok(Dimensions {
                cols: u16::from_le_bytes([c0, c1]),
                rows: u16::from_le_bytes([r0, r1]),
            }),
            _ => Err(corrupt(path, "a resize record is not 4 bytes")),
        }
    }

    pub fn terminal(&self, path: &str) -> Result<TerminalInfo> {
        postcard::from_bytes(&self.payload).map_err(|e| corrupt(path, e))
    }
}

/// The complete records of a raw log and the length they span.
pub(crate) fn read_records(store: &impl Store, path: &str) -> Result<(Vec<Record>, u64)> {
    let Some(size) = store.size(path)? else {
        return Ok((Vec::new(), 0));
    };
    let bytes = store.read_at(path, 0, size)?;
    let mut records = Vec::new();
    let mut at = 0u64;
    while at + HEADER <= bytes.len() as u64 {
        let head = &bytes[at as usize..];
        let len = u64_at(head, 9);
        let Some(end) = (at + HEADER)
            .checked_add(len)
            .filter(|&e| e <= bytes.len() as u64)
        else {
            break;
        };
        records.push(Record {
            kind: head[0],
            at_micros: u64_at(head, 1),
            payload: bytes[(at + HEADER) as usize..end as usize].to_vec(),
        });
        at = end;
    }
    Ok((records, at))
}

/// A keyframe as stored: `version: u32, position: u64, at_micros: u64,
/// next_row: u64, state: State`.
#[derive(Serialize)]
struct Keyframe<'a> {
    version: u32,
    position: u64,
    at_micros: u64,
    next_row: u64,
    state: &'a State,
}

/// The fields before the state, decoded in their stored order.
type RawHead = (u32, u64, u64, u64);

/// What the recorder and reader need of a keyframe besides its state.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyHead {
    pub position: u64,
    pub next_row: u64,
}

fn key_head(
    path: &str,
    (version, position, _at, next_row): RawHead,
    expected: u64,
) -> Result<KeyHead> {
    if version != KEYFRAME_VERSION || position != expected {
        return Err(corrupt(path, "unknown version or wrong position"));
    }
    Ok(KeyHead { position, next_row })
}

pub(crate) fn encode_keyframe(
    position: u64,
    at_micros: u64,
    next_row: u64,
    state: &State,
) -> Vec<u8> {
    postcard::to_allocvec(&Keyframe {
        version: KEYFRAME_VERSION,
        position,
        at_micros,
        next_row,
        state,
    })
    .expect("postcard serializes every state into a vector")
}

pub(crate) fn read_key_head(store: &impl Store, position: u64) -> Result<KeyHead> {
    let path = key_path(position);
    let bytes = store.read_at(&path, 0, KEY_HEAD_LEN)?;
    let (raw, _) = postcard::take_from_bytes::<RawHead>(&bytes).map_err(|e| corrupt(&path, e))?;
    key_head(&path, raw, position)
}

pub(crate) fn read_keyframe(store: &impl Store, position: u64) -> Result<(KeyHead, State)> {
    let path = key_path(position);
    let size = store
        .size(&path)?
        .ok_or_else(|| corrupt(&path, "missing"))?;
    let bytes = store.read_at(&path, 0, size)?;
    let (raw, state): (RawHead, State) =
        postcard::from_bytes(&bytes).map_err(|e| corrupt(&path, e))?;
    Ok((key_head(&path, raw, position)?, state))
}

fn row_record(record: &RowRecord) -> Vec<u8> {
    let body = postcard::to_allocvec(record).expect("postcard serializes every row");
    let mut bytes = (body.len() as u64).to_le_bytes().to_vec();
    bytes.extend_from_slice(&body);
    bytes
}

/// Decodes the complete row records at the start of `bytes`: each with its
/// offset into `bytes`, and the length they span.
fn decode_rows(path: &str, bytes: &[u8], limit: usize) -> Result<(Vec<(u64, RowRecord)>, u64)> {
    let mut rows = Vec::new();
    let mut at = 0u64;
    while rows.len() < limit && at + 8 <= bytes.len() as u64 {
        let len = u64_at(bytes, at as usize);
        let Some(end) = (at + 8)
            .checked_add(len)
            .filter(|&e| e <= bytes.len() as u64)
        else {
            break;
        };
        let record = postcard::from_bytes(&bytes[(at + 8) as usize..end as usize])
            .map_err(|e| corrupt(path, e))?;
        rows.push((at, record));
        at = end;
    }
    Ok((rows, at))
}

/// Segment firsts, sorted.
pub(crate) fn segments(store: &impl Store) -> Result<Vec<u64>> {
    numbers(store, "rows", ".seg")
}

fn idx_count(store: &impl Store, first: u64) -> Result<u64> {
    Ok(store.size(&idx_path(first))?.unwrap_or(0) / IDX_ENTRY)
}

/// Index entries `range` (relative to the segment) of segment `first`.
fn idx_entries(store: &impl Store, first: u64, range: Range<u64>) -> Result<Vec<(u64, u64)>> {
    let bytes = store.read_at(
        &idx_path(first),
        range.start * IDX_ENTRY,
        (range.end - range.start) * IDX_ENTRY,
    )?;
    let (entries, _) = bytes.as_chunks::<{ IDX_ENTRY as usize }>();
    Ok(entries
        .iter()
        .map(|e| (u64_at(e, 0), u64_at(e, 8)))
        .collect())
}

pub(crate) fn row_count(store: &impl Store) -> Result<u64> {
    match segments(store)?.last() {
        Some(&first) => Ok(first + idx_count(store, first)?),
        None => Ok(0),
    }
}

pub(crate) fn read_rows(store: &impl Store, range: Range<u64>) -> Result<Vec<RowRecord>> {
    let segments = segments(store)?;
    let mut rows = Vec::new();
    for (k, &first) in segments.iter().enumerate() {
        let next = segments.get(k + 1).copied().unwrap_or(u64::MAX);
        if next <= range.start || first >= range.end {
            continue;
        }
        let count = idx_count(store, first)?;
        let a = range.start.max(first) - first;
        let b = range.end.min(first + count).saturating_sub(first);
        if a >= b {
            continue;
        }
        let entries = idx_entries(store, first, a..(b + 1).min(count))?;
        let seg = seg_path(first);
        let start = entries[0].0;
        let end = match entries.get((b - a) as usize) {
            Some(&(offset, _)) => offset,
            None => store.size(&seg)?.unwrap_or(0),
        };
        let bytes = store.read_at(&seg, start, end.saturating_sub(start))?;
        let (decoded, _) = decode_rows(&seg, &bytes, (b - a) as usize)?;
        if decoded.len() as u64 != b - a {
            return Err(corrupt(&seg, "the index names rows the segment lacks"));
        }
        rows.extend(decoded.into_iter().map(|(_, r)| r));
    }
    Ok(rows)
}

/// The first row at or after `at_micros`, or the row count.
pub(crate) fn row_at_time(store: &impl Store, at_micros: u64) -> Result<u64> {
    let segments = segments(store)?;
    let first_at = |first: u64| -> Result<u64> {
        Ok(idx_entries(store, first, 0..1)?
            .first()
            .map_or(u64::MAX, |&(_, at)| at))
    };
    // The last segment that starts before `at_micros`, by binary search.
    let (mut lo, mut hi) = (0, segments.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if first_at(segments[mid])? < at_micros {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let Some(&first) = segments.get(lo.saturating_sub(1)) else {
        return Ok(0);
    };
    let count = idx_count(store, first)?;
    let entries = idx_entries(store, first, 0..count)?;
    let k = entries.partition_point(|&(_, at)| at < at_micros);
    Ok(first + k as u64)
}

/// Appends rows to the newest segment, starting a new one every `segment_rows` rows.
pub(crate) struct RowWriter {
    /// The newest segment's first row and its length in bytes.
    current: Option<(u64, u64)>,
    segment_rows: u64,
}

impl RowWriter {
    pub fn new(store: &impl Store, segment_rows: u64) -> Result<RowWriter> {
        let current = match segments(store)?.last() {
            Some(&first) => Some((first, store.size(&seg_path(first))?.unwrap_or(0))),
            None => None,
        };
        Ok(RowWriter {
            current,
            segment_rows: segment_rows.max(1),
        })
    }

    pub fn append(&mut self, store: &impl Store, rows: &[RowRecord]) -> Result<()> {
        let (mut seg, mut idx) = (Vec::new(), Vec::new());
        for row in rows {
            match self.current {
                Some((first, _)) if row.id - first < self.segment_rows => {}
                _ => {
                    self.flush(store, &mut seg, &mut idx)?;
                    self.current = Some((row.id, 0));
                }
            }
            let (_, len) = self.current.as_mut().expect("set above");
            idx.extend_from_slice(&(*len + seg.len() as u64).to_le_bytes());
            idx.extend_from_slice(&row.at_micros.to_le_bytes());
            seg.extend_from_slice(&row_record(row));
        }
        self.flush(store, &mut seg, &mut idx)
    }

    /// Writes the segment bytes before their index entries, so an entry
    /// always names a complete record.
    fn flush(&mut self, store: &impl Store, seg: &mut Vec<u8>, idx: &mut Vec<u8>) -> Result<()> {
        if let Some((first, len)) = self.current.as_mut()
            && !seg.is_empty()
        {
            store.append(&seg_path(*first), seg)?;
            store.append(&idx_path(*first), idx)?;
            *len += seg.len() as u64;
        }
        seg.clear();
        idx.clear();
        Ok(())
    }

    /// Cuts a torn tail off the newest segment and rebuilds its index from it.
    /// Returns the number of rows in the store.
    pub fn repair(&mut self, store: &impl Store) -> Result<u64> {
        let Some((first, _)) = self.current else {
            return Ok(0);
        };
        let seg = seg_path(first);
        let size = store.size(&seg)?.unwrap_or(0);
        let bytes = store.read_at(&seg, 0, size)?;
        let (rows, complete) = decode_rows(&seg, &bytes, usize::MAX)?;
        if complete < size {
            store.truncate(&seg, complete)?;
        }
        let mut idx = Vec::with_capacity(rows.len() * IDX_ENTRY as usize);
        for (offset, row) in &rows {
            if row.id != first + idx.len() as u64 / IDX_ENTRY {
                return Err(corrupt(&seg, "row ids are not consecutive"));
            }
            idx.extend_from_slice(&offset.to_le_bytes());
            idx.extend_from_slice(&row.at_micros.to_le_bytes());
        }
        store.put(&idx_path(first), &idx)?;
        self.current = Some((first, complete));
        Ok(first + rows.len() as u64)
    }

    /// Drops every row from `n` on.
    pub fn truncate(&mut self, store: &impl Store, n: u64) -> Result<()> {
        for first in segments(store)?.into_iter().rev() {
            if first >= n && first > 0 {
                store.remove(&seg_path(first))?;
                store.remove(&idx_path(first))?;
                continue;
            }
            let count = idx_count(store, first)?;
            let keep = n - first;
            if keep < count {
                let offset = idx_entries(store, first, keep..keep + 1)?[0].0;
                store.truncate(&seg_path(first), offset)?;
                store.truncate(&idx_path(first), keep * IDX_ENTRY)?;
            }
            break;
        }
        *self = RowWriter::new(store, self.segment_rows)?;
        Ok(())
    }
}
