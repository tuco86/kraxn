//! The layout of a log in a store, shared by the recorder and the reader.
//!
//! - `out/<start>`: the raw log from output position `start`, as records of
//!   `u8 kind, u64 LE at_micros, u64 LE len` and a payload. A new file starts
//!   at every keyframe.
//! - `keys/<position>`: a postcard `Keyframe`.
//! - `rows/<first>.seg`: rows as `u64 LE len` and a postcard `RowRecord`.
//! - `rows/<first>.idx`: per row of the segment `u64 LE` offset and `u64 LE` at_micros.
//! - `placements/<first>.seg` and `.idx`: the same for `PlacementRecord`s.
//! - `images/<hash>.webp`: an image as lossless WebP, under the hash of its pixels.
//!
//! Numbers are 20-digit zero-padded decimals. A record whose length runs past
//! the end of its object is a torn tail, and so is a raw log record of kind 0
//! or a segment record of length 0, which only the zeros a power loss leaves
//! produce: readers stop there.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::ops::Range;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::cell::{Placement, Row};
use crate::error::{Result, corrupt};
use crate::image::{ImageHash, Pixels};
use crate::store::Store;
use crate::term::{Dimensions, State, TerminalInfo};

pub(crate) const OUTPUT: u8 = 1;
pub(crate) const RESIZE: u8 = 2;
pub(crate) const FOCUS: u8 = 3;
pub(crate) const RESOLVED: u8 = 4;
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

/// A placement, stored once, with the time it was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementRecord {
    pub at_micros: u64,
    pub placement: Placement,
}

pub(crate) fn out_path(start: u64) -> String {
    format!("out/{start:020}")
}

pub(crate) fn key_path(position: u64) -> String {
    format!("keys/{position:020}")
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

/// A read of the image source: `1` and the bytes, or `0` when it failed.
pub(crate) fn resolved_payload(data: Option<&[u8]>) -> Vec<u8> {
    match data {
        Some(bytes) => [&[1][..], bytes].concat(),
        None => vec![0],
    }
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

    pub fn resolved(&self, path: &str) -> Result<Option<Vec<u8>>> {
        match self.payload.split_first() {
            Some((1, bytes)) => Ok(Some(bytes.to_vec())),
            Some((0, [])) => Ok(None),
            _ => Err(corrupt(
                path,
                "a resolution record is neither 0 nor 1 and bytes",
            )),
        }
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
        if head[0] == 0 {
            break;
        }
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
    if !state.fits() {
        return Err(corrupt(&path, "the state does not fit its dimensions"));
    }
    Ok((key_head(&path, raw, position)?, state))
}

/// A record of a segment log: rows under `rows/`, placements under
/// `placements/`. Ids are consecutive from 0.
pub(crate) trait Segmented: Serialize + DeserializeOwned {
    const DIR: &'static str;
    fn id(&self) -> u64;
    fn at_micros(&self) -> u64;
}

impl Segmented for RowRecord {
    const DIR: &'static str = "rows";

    fn id(&self) -> u64 {
        self.id
    }

    fn at_micros(&self) -> u64 {
        self.at_micros
    }
}

impl Segmented for PlacementRecord {
    const DIR: &'static str = "placements";

    fn id(&self) -> u64 {
        self.placement.id
    }

    fn at_micros(&self) -> u64 {
        self.at_micros
    }
}

fn seg_path(dir: &str, first: u64) -> String {
    format!("{dir}/{first:020}.seg")
}

fn idx_path(dir: &str, first: u64) -> String {
    format!("{dir}/{first:020}.idx")
}

fn encode_record<T: Segmented>(record: &T) -> Vec<u8> {
    let body = postcard::to_allocvec(record).expect("postcard serializes every record");
    let mut bytes = (body.len() as u64).to_le_bytes().to_vec();
    bytes.extend_from_slice(&body);
    bytes
}

/// Decodes the complete records at the start of `bytes`: each with its
/// offset into `bytes`, and the length they span.
fn decode_records<T: Segmented>(
    path: &str,
    bytes: &[u8],
    limit: usize,
) -> Result<(Vec<(u64, T)>, u64)> {
    let mut records = Vec::new();
    let mut at = 0u64;
    while records.len() < limit && at + 8 <= bytes.len() as u64 {
        let len = u64_at(bytes, at as usize);
        if len == 0 {
            break;
        }
        let Some(end) = (at + 8)
            .checked_add(len)
            .filter(|&e| e <= bytes.len() as u64)
        else {
            break;
        };
        let record = postcard::from_bytes(&bytes[(at + 8) as usize..end as usize])
            .map_err(|e| corrupt(path, e))?;
        records.push((at, record));
        at = end;
    }
    Ok((records, at))
}

/// Segment firsts under `dir`, sorted.
pub(crate) fn segments(store: &impl Store, dir: &str) -> Result<Vec<u64>> {
    numbers(store, dir, ".seg")
}

fn idx_count(store: &impl Store, dir: &str, first: u64) -> Result<u64> {
    Ok(store.size(&idx_path(dir, first))?.unwrap_or(0) / IDX_ENTRY)
}

/// Index entries `range` (relative to the segment) of segment `first`.
fn idx_entries(
    store: &impl Store,
    dir: &str,
    first: u64,
    range: Range<u64>,
) -> Result<Vec<(u64, u64)>> {
    let bytes = store.read_at(
        &idx_path(dir, first),
        range.start * IDX_ENTRY,
        (range.end - range.start) * IDX_ENTRY,
    )?;
    let (entries, _) = bytes.as_chunks::<{ IDX_ENTRY as usize }>();
    Ok(entries
        .iter()
        .map(|e| (u64_at(e, 0), u64_at(e, 8)))
        .collect())
}

/// The number of records of type `T` in the store.
pub(crate) fn count<T: Segmented>(store: &impl Store) -> Result<u64> {
    match segments(store, T::DIR)?.last() {
        Some(&first) => Ok(first + idx_count(store, T::DIR, first)?),
        None => Ok(0),
    }
}

/// Records `range`; the range must lie within `count`.
pub(crate) fn read<T: Segmented>(store: &impl Store, range: Range<u64>) -> Result<Vec<T>> {
    let dir = T::DIR;
    let segments = segments(store, dir)?;
    let mut records = Vec::new();
    for (k, &first) in segments.iter().enumerate() {
        let next = segments.get(k + 1).copied().unwrap_or(u64::MAX);
        if next <= range.start || first >= range.end {
            continue;
        }
        let count = idx_count(store, dir, first)?;
        let a = range.start.max(first) - first;
        let b = range.end.min(first + count).saturating_sub(first);
        if a >= b {
            continue;
        }
        let entries = idx_entries(store, dir, first, a..(b + 1).min(count))?;
        let seg = seg_path(dir, first);
        let start = entries[0].0;
        let end = match entries.get((b - a) as usize) {
            Some(&(offset, _)) => offset,
            None => store.size(&seg)?.unwrap_or(0),
        };
        let bytes = store.read_at(&seg, start, end.saturating_sub(start))?;
        let (decoded, _) = decode_records::<T>(&seg, &bytes, (b - a) as usize)?;
        if decoded.len() as u64 != b - a {
            return Err(corrupt(&seg, "the index names records the segment lacks"));
        }
        records.extend(decoded.into_iter().map(|(_, r)| r));
    }
    Ok(records)
}

/// The first row at or after `at_micros`, or the row count.
pub(crate) fn row_at_time(store: &impl Store, at_micros: u64) -> Result<u64> {
    let dir = RowRecord::DIR;
    let segments = segments(store, dir)?;
    let first_at = |first: u64| -> Result<u64> {
        Ok(idx_entries(store, dir, first, 0..1)?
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
    let count = idx_count(store, dir, first)?;
    let entries = idx_entries(store, dir, first, 0..count)?;
    let k = entries.partition_point(|&(_, at)| at < at_micros);
    Ok(first + k as u64)
}

/// Appends records to the newest segment, starting a new one every `segment_rows` records.
pub(crate) struct SegmentWriter<T> {
    /// The newest segment's first record and its length in bytes.
    current: Option<(u64, u64)>,
    segment_rows: u64,
    kind: PhantomData<T>,
}

impl<T: Segmented> SegmentWriter<T> {
    pub fn new(store: &impl Store, segment_rows: u64) -> Result<SegmentWriter<T>> {
        let current = match segments(store, T::DIR)?.last() {
            Some(&first) => Some((first, store.size(&seg_path(T::DIR, first))?.unwrap_or(0))),
            None => None,
        };
        Ok(SegmentWriter {
            current,
            segment_rows: segment_rows.max(1),
            kind: PhantomData,
        })
    }

    pub fn append(&mut self, store: &impl Store, records: &[T]) -> Result<()> {
        let (mut seg, mut idx) = (Vec::new(), Vec::new());
        for record in records {
            match self.current {
                Some((first, _)) if record.id() - first < self.segment_rows => {}
                _ => {
                    self.flush(store, &mut seg, &mut idx)?;
                    self.current = Some((record.id(), 0));
                }
            }
            let (_, len) = self.current.as_mut().expect("set above");
            idx.extend_from_slice(&(*len + seg.len() as u64).to_le_bytes());
            idx.extend_from_slice(&record.at_micros().to_le_bytes());
            seg.extend_from_slice(&encode_record(record));
        }
        self.flush(store, &mut seg, &mut idx)
    }

    /// Writes the segment bytes before their index entries, so an entry
    /// always names a complete record.
    fn flush(&mut self, store: &impl Store, seg: &mut Vec<u8>, idx: &mut Vec<u8>) -> Result<()> {
        if let Some((first, len)) = self.current.as_mut()
            && !seg.is_empty()
        {
            store.append(&seg_path(T::DIR, *first), seg)?;
            store.append(&idx_path(T::DIR, *first), idx)?;
            *len += seg.len() as u64;
        }
        seg.clear();
        idx.clear();
        Ok(())
    }

    /// Cuts a torn tail off the newest segment and rebuilds its index from it.
    /// Returns the number of records in the store.
    pub fn repair(&mut self, store: &impl Store) -> Result<u64> {
        let Some((first, _)) = self.current else {
            return Ok(0);
        };
        let seg = seg_path(T::DIR, first);
        let size = store.size(&seg)?.unwrap_or(0);
        let bytes = store.read_at(&seg, 0, size)?;
        let (records, complete) = decode_records::<T>(&seg, &bytes, usize::MAX)?;
        if complete < size {
            store.truncate(&seg, complete)?;
        }
        let mut idx = Vec::with_capacity(records.len() * IDX_ENTRY as usize);
        for (offset, record) in &records {
            if record.id() != first + idx.len() as u64 / IDX_ENTRY {
                return Err(corrupt(&seg, "record ids are not consecutive"));
            }
            idx.extend_from_slice(&offset.to_le_bytes());
            idx.extend_from_slice(&record.at_micros().to_le_bytes());
        }
        store.put(&idx_path(T::DIR, first), &idx)?;
        self.current = Some((first, complete));
        Ok(first + records.len() as u64)
    }

    /// Drops every record from `n` on.
    pub fn truncate(&mut self, store: &impl Store, n: u64) -> Result<()> {
        let dir = T::DIR;
        for first in segments(store, dir)?.into_iter().rev() {
            if first >= n && first > 0 {
                store.remove(&seg_path(dir, first))?;
                store.remove(&idx_path(dir, first))?;
                continue;
            }
            let count = idx_count(store, dir, first)?;
            let keep = n - first;
            if keep < count {
                let offset = idx_entries(store, dir, first, keep..keep + 1)?[0].0;
                store.truncate(&seg_path(dir, first), offset)?;
                store.truncate(&idx_path(dir, first), keep * IDX_ENTRY)?;
            }
            break;
        }
        *self = SegmentWriter::new(store, self.segment_rows)?;
        Ok(())
    }
}

pub(crate) fn image_path(hash: &ImageHash) -> String {
    format!("images/{hash}.webp")
}

/// Stores an image's WebP bytes unless the store has them.
pub(crate) fn put_image(store: &impl Store, hash: &ImageHash, webp: &[u8]) -> Result<()> {
    let path = image_path(hash);
    if store.size(&path)?.is_none() {
        store.put(&path, webp)?;
    }
    Ok(())
}

pub(crate) fn has_image(store: &impl Store, hash: &ImageHash) -> Result<bool> {
    Ok(store.size(&image_path(hash))?.is_some())
}

/// An image's WebP bytes.
pub(crate) fn read_image(store: &impl Store, hash: &ImageHash) -> Result<Vec<u8>> {
    let path = image_path(hash);
    let size = store
        .size(&path)?
        .ok_or_else(|| corrupt(&path, "missing"))?;
    Ok(store.read_at(&path, 0, size)?)
}

/// The placements `ids` and their decoded images: placements `state` still
/// knows from it, the others from the store, images from the store,
/// including those `state`'s programs may place later by id.
pub(crate) fn load_images(
    store: &impl Store,
    state: Option<&State>,
    ids: &BTreeSet<u64>,
) -> Result<(BTreeMap<u64, Placement>, BTreeMap<ImageHash, Pixels>)> {
    let mut placements = BTreeMap::new();
    let mut stored = Vec::new();
    for &id in ids {
        match state.and_then(|s| s.images.placed.get(&id)) {
            Some(p) => {
                placements.insert(id, p.public.clone());
            }
            None => stored.push(id),
        }
    }
    // Consecutive ids are read with one call.
    let mut k = 0;
    while k < stored.len() {
        let start = stored[k];
        let mut end = start + 1;
        while k + 1 < stored.len() && stored[k + 1] == end {
            k += 1;
            end += 1;
        }
        k += 1;
        for r in read::<PlacementRecord>(store, start..end)? {
            placements.insert(r.placement.id, r.placement);
        }
    }
    if placements.len() != ids.len() {
        return Err(corrupt(
            "placements",
            "a row names a placement the store lacks",
        ));
    }
    let mut hashes: BTreeSet<ImageHash> = placements.values().map(|p| p.image).collect();
    if let Some(state) = state {
        hashes.extend(state.images.by_kitty_id.values().map(|k| k.hash));
    }
    let mut pixels = BTreeMap::new();
    for hash in hashes {
        let px = Pixels::from_webp(&read_image(store, &hash)?)
            .ok_or_else(|| corrupt(&image_path(&hash), "not a WebP image"))?;
        pixels.insert(hash, px);
    }
    Ok((placements, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::store::MemStore;

    #[test]
    fn a_zero_filled_tail_is_a_torn_tail() {
        let store = MemStore::default();
        let path = out_path(0);
        store.append(&path, &record(OUTPUT, 1, b"ab")).unwrap();
        store.append(&path, &record(OUTPUT, 2, b"cd")).unwrap();
        let complete = store.size(&path).unwrap().unwrap();
        store.append(&path, &[0; 64]).unwrap();
        let (records, len) = read_records(&store, &path).unwrap();
        let payloads: Vec<&[u8]> = records.iter().map(|r| &r.payload[..]).collect();
        assert_eq!(payloads, [b"ab", b"cd"]);
        assert_eq!(len, complete);
    }

    #[test]
    fn a_keyframe_that_does_not_fit_its_dimensions_is_corrupt() {
        let store = MemStore::default();
        let mut state = State::new(Dimensions { cols: 10, rows: 5 });
        state.alternate.lines[3].cells.pop();
        store
            .put(&key_path(0), &encode_keyframe(0, 1, 0, &state))
            .unwrap();
        assert!(matches!(
            read_keyframe(&store, 0),
            Err(Error::Corrupt { .. })
        ));
    }
}
