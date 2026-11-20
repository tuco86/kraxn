//! The layout of a log in a store, shared by the recorder and the reader.
//!
//! - `out/<start>`: the raw log from output position `start`, as records of
//!   `head: varint` (`payload len << 4 | kind`), `at: varint` and the
//!   payload. `at` is the absolute `at_micros` in a file's first record and
//!   the zigzag delta to the previous record's in every later one. A new file
//!   starts at every keyframe.
//! - `keys/<position>`: a postcard `Keyframe`.
//! - `rows/<first>.seg`: rows as `u64 LE len` and a postcard `RowRecord`.
//! - `rows/<first>.idx`: per row of the segment `u64 LE` offset and `u64 LE` at_micros.
//! - `placements/<first>.seg` and `.idx`: the same for `PlacementRecord`s.
//! - `images/<hash>.webp`: an image as lossless WebP, under the hash of its pixels.
//! - `images.idx`: the 32-byte hash of every image, in the order they were
//!   stored; an image compaction removed keeps its entry.
//!
//! Numbers are 20-digit zero-padded decimals. A record whose length runs past
//! the end of its object is a torn tail, and so is a raw log record that
//! starts with a 0 byte, a segment record of length 0 or a zero hash, which
//! only the zeros a power loss leaves produce: readers stop there.
//!
//! Every object only grows: raw logs, segments and indexes by appends,
//! keyframes and images are written once. Only a torn tail is cut (and the
//! index of its segment rebuilt); old raw logs and keyframes, and the row and
//! placement segments and images an erased history leaves unused, are
//! removed whole. The record stream between nodes (`replica`) carries all of
//! it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::marker::PhantomData;
use std::ops::Range;

use serde::de::DeserializeOwned;
use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize, Serializer};

use crate::cell::{Annotation, Attrs, ImageMark, LineKind, Placement, Row};
use crate::codec::{get_varint, put_varint, unzigzag, zigzag};
use crate::error::{Corruption, Result, StoreContext, StoreOp, corrupt, undecodable};
use crate::grid::{Cell, Line};
use crate::image::ImageHash;
use crate::store::Store;
use crate::term::{Dimensions, ENGINE_VERSION, State, TerminalInfo};

// Kinds of raw log records.
pub(crate) const OUTPUT: u8 = 1;
pub(crate) const RESIZE: u8 = 2;
pub(crate) const FOCUS: u8 = 3;
pub(crate) const RESOLVED: u8 = 4;
pub(crate) const TERMINAL: u8 = 5;
// Kinds the record stream between nodes adds to the raw ones.
pub(crate) const KEYFRAME: u8 = 8;
pub(crate) const ROW: u8 = 9;
pub(crate) const PLACEMENT: u8 = 10;
pub(crate) const IMAGE: u8 = 11;
pub(crate) const TRIM: u8 = 12;
pub(crate) const ERASE: u8 = 13;
/// The bits of a record head that hold its kind; the payload length is
/// shifted past them.
const KIND_BITS: u32 = 4;
/// The longest record header: two varints.
pub(crate) const MAX_HEAD: u64 = 20;
const IDX_ENTRY: u64 = 16;
const KEYFRAME_VERSION: u32 = 5;
/// Enough for the header fields of a keyframe in postcard's varints.
const KEY_HEAD_LEN: u64 = 64;
/// The hash of every stored image, in the order they were stored.
pub(crate) const IMAGE_INDEX: &str = "images.idx";
const HASH_LEN: usize = 32;

/// A row that left the screen, with its id and where in the output it froze.
/// New fields may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RowRecord {
    pub id: u64,
    /// Output position after the sequence that froze the row.
    pub position: u64,
    pub at_micros: u64,
    pub row: Row,
}

/// A placement, stored once, with the time it was made. New fields may come
/// in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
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
        .list(dir)
        .at(StoreOp::List, dir)?
        .iter()
        .filter_map(|name| name.strip_suffix(suffix)?.parse().ok())
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

/// Appends a raw log record to `out`; `prev_at` is the previous record's
/// `at_micros` in the same file, `None` for its first record.
pub(crate) fn record(
    kind: u8,
    at_micros: u64,
    prev_at: Option<u64>,
    payload: &[u8],
    out: &mut Vec<u8>,
) {
    out.reserve(MAX_HEAD as usize + payload.len());
    put_head(kind, payload.len(), out);
    match prev_at {
        None => put_varint(at_micros, out),
        Some(prev) => put_varint(zigzag(at_micros.wrapping_sub(prev) as i64), out),
    }
    out.extend_from_slice(payload);
}

/// Appends the head varint of a record of `kind` with `len` payload bytes.
pub(crate) fn put_head(kind: u8, len: usize, out: &mut Vec<u8>) {
    put_varint((len as u64) << KIND_BITS | u64::from(kind), out);
}

/// The header of a raw log record at the start of `bytes`: its kind,
/// `at_micros`, payload length and header length. `None` for a torn tail or
/// a header `bytes` cut off.
pub(crate) fn record_head(bytes: &[u8], prev_at: Option<u64>) -> Option<(u8, u64, u64, u64)> {
    let (kind, at, len, head_len) = raw_head(bytes)?;
    let at_micros = match prev_at {
        None => at,
        Some(prev) => prev.wrapping_add(unzigzag(at) as u64),
    };
    Some((kind, at_micros, len, head_len))
}

/// A record header as stored: kind, the `at` varint, payload length and
/// header length.
fn raw_head(bytes: &[u8]) -> Option<(u8, u64, u64, u64)> {
    if bytes.first() == Some(&0) {
        return None;
    }
    let mut k = 0;
    let head = get_varint(bytes, &mut k)?;
    let at = get_varint(bytes, &mut k)?;
    let kind = (head & ((1 << KIND_BITS) - 1)) as u8;
    Some((kind, at, head >> KIND_BITS, k as u64))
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
    /// The record's offset in its file.
    pub start: u64,
}

/// The size a resize record's payload names; `path` names it in errors.
pub(crate) fn decode_dims(path: &str, payload: &[u8]) -> Result<Dimensions> {
    match *payload {
        [c0, c1, r0, r1] => Ok(Dimensions {
            cols: u16::from_le_bytes([c0, c1]),
            rows: u16::from_le_bytes([r0, r1]),
        }),
        _ => Err(corrupt(path, Corruption::Undecodable)),
    }
}

/// The terminal info a terminal record's payload holds.
pub(crate) fn decode_terminal(path: &str, payload: &[u8]) -> Result<TerminalInfo> {
    postcard::from_bytes(payload).map_err(|e| undecodable(path, e))
}

/// The read of the image source a resolved record's payload holds.
pub(crate) fn decode_resolved(path: &str, payload: &[u8]) -> Result<Option<Vec<u8>>> {
    match payload.split_first() {
        Some((1, bytes)) => Ok(Some(bytes.to_vec())),
        Some((0, [])) => Ok(None),
        _ => Err(corrupt(path, Corruption::Undecodable)),
    }
}

/// A record borrowed from a buffer: `whole` is its header and payload. Its
/// time is not decoded: a raw record's is a delta to the record before it
/// in its file, which a stream starting in the middle of a file lacks.
pub(crate) struct Framed<'a> {
    pub kind: u8,
    pub payload: &'a [u8],
    pub whole: &'a [u8],
}

/// The complete records at the start of `bytes`, raw log or record stream,
/// and the length they span. A record starting with a 0 byte ends them, as a
/// torn tail does.
pub(crate) fn frames(bytes: &[u8]) -> (Vec<Framed<'_>>, usize) {
    let mut frames = Vec::new();
    let mut at = 0;
    while let Some((kind, _, len, head_len)) = raw_head(&bytes[at..]) {
        let payload_at = at + head_len as usize;
        let Some(end) = (payload_at as u64)
            .checked_add(len)
            .filter(|&e| e <= bytes.len() as u64)
        else {
            break;
        };
        let end = end as usize;
        frames.push(Framed {
            kind,
            payload: &bytes[payload_at..end],
            whole: &bytes[at..end],
        });
        at = end;
    }
    (frames, at)
}

/// The complete records of a raw log and the length they span.
pub(crate) fn read_records(store: &impl Store, path: &str) -> Result<(Vec<Record>, u64)> {
    let Some(size) = store.size(path).at(StoreOp::Size, path)? else {
        return Ok((Vec::new(), 0));
    };
    let bytes = store.read_at(path, 0, size).at(StoreOp::Read, path)?;
    let mut records = Vec::new();
    let mut at = 0u64;
    let mut prev_at = None;
    while let Some((kind, at_micros, len, head_len)) = record_head(&bytes[at as usize..], prev_at) {
        let payload_at = at + head_len;
        let Some(end) = payload_at
            .checked_add(len)
            .filter(|&e| e <= bytes.len() as u64)
        else {
            break;
        };
        records.push(Record {
            kind,
            at_micros,
            payload: bytes[payload_at as usize..end as usize].to_vec(),
            start: at,
        });
        prev_at = Some(at_micros);
        at = end;
    }
    Ok((records, at))
}

/// A keyframe as stored: `version: u32, engine: u32, position: u64,
/// at_micros: u64, next_row: u64, history_start: u64, placement_start: u64,
/// state: State`.
#[derive(Serialize)]
struct Keyframe<'a> {
    version: u32,
    engine: u32,
    position: u64,
    at_micros: u64,
    next_row: u64,
    history_start: u64,
    placement_start: u64,
    state: &'a State,
}

/// The fields before the state, decoded in their stored order.
type RawHead = (u32, u32, u64, u64, u64, u64, u64);

/// What the recorder and reader need of a keyframe besides its state.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyHead {
    /// The `ENGINE_VERSION` of the recorder that took it.
    pub engine: u32,
    pub position: u64,
    pub at_micros: u64,
    pub next_row: u64,
    /// The first row of the history: ED 3 erased the rows before it.
    pub history_start: u64,
    /// The first placement the history may still show.
    pub placement_start: u64,
}

fn key_head(
    path: &str,
    (version, engine, position, at_micros, next_row, history_start, placement_start): RawHead,
) -> Result<KeyHead> {
    if version != KEYFRAME_VERSION {
        return Err(corrupt(path, Corruption::UnknownVersion { found: version }));
    }
    Ok(KeyHead {
        engine,
        position,
        at_micros,
        next_row,
        history_start,
        placement_start,
    })
}

/// `head` unless it names another position than its object.
fn at_position(path: &str, head: KeyHead, position: u64) -> Result<KeyHead> {
    if head.position != position {
        return Err(corrupt(path, Corruption::Inconsistent));
    }
    Ok(head)
}

/// Appends a keyframe to `out`.
pub(crate) fn encode_keyframe(out: &mut Vec<u8>, head: &KeyHead, state: &State) {
    let key = Keyframe {
        version: KEYFRAME_VERSION,
        engine: ENGINE_VERSION,
        position: head.position,
        at_micros: head.at_micros,
        next_row: head.next_row,
        history_start: head.history_start,
        placement_start: head.placement_start,
        state,
    };
    *out = postcard::to_extend(&key, std::mem::take(out))
        .expect("postcard serializes every state into a vector");
}

/// A keyframe's head and state from its bytes; `path` names them in errors.
pub(crate) fn decode_keyframe(path: &str, bytes: &[u8]) -> Result<(KeyHead, State)> {
    let (raw, state): (RawHead, State) =
        postcard::from_bytes(bytes).map_err(|e| undecodable(path, e))?;
    if !state.fits() {
        return Err(corrupt(path, Corruption::Undecodable));
    }
    Ok((key_head(path, raw)?, state))
}

pub(crate) fn read_key_head(store: &impl Store, position: u64) -> Result<KeyHead> {
    let path = key_path(position);
    let bytes = store
        .read_at(&path, 0, KEY_HEAD_LEN)
        .at(StoreOp::Read, &path)?;
    let (raw, _) =
        postcard::take_from_bytes::<RawHead>(&bytes).map_err(|e| undecodable(&path, e))?;
    at_position(&path, key_head(&path, raw)?, position)
}

/// A keyframe's stored bytes.
pub(crate) fn read_keyframe_bytes(store: &impl Store, position: u64) -> Result<Vec<u8>> {
    let path = key_path(position);
    let size = store
        .size(&path)
        .at(StoreOp::Size, &path)?
        .ok_or_else(|| corrupt(&path, Corruption::Inconsistent))?;
    store.read_at(&path, 0, size).at(StoreOp::Read, &path)
}

pub(crate) fn read_keyframe(store: &impl Store, position: u64) -> Result<(KeyHead, State)> {
    let path = key_path(position);
    let (head, state) = decode_keyframe(&path, &read_keyframe_bytes(store, position)?)?;
    Ok((at_position(&path, head, position)?, state))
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

/// Writes the path of a segment file into `out`; `ext` is `seg` or `idx`.
fn segment_file(out: &mut String, dir: &str, first: u64, ext: &str) {
    out.clear();
    write!(out, "{dir}/{first:020}.{ext}").expect("a String takes every write");
}

fn seg_path(dir: &str, first: u64) -> String {
    let mut path = String::new();
    segment_file(&mut path, dir, first, "seg");
    path
}

fn idx_path(dir: &str, first: u64) -> String {
    let mut path = String::new();
    segment_file(&mut path, dir, first, "idx");
    path
}

/// Appends `u64 LE len` and the postcard encoding of `value` to `out`.
fn append_with_len<T: Serialize>(value: &T, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[0; 8]);
    *out = postcard::to_extend(value, std::mem::take(out))
        .expect("postcard serializes every record into a vector");
    let len = (out.len() - start - 8) as u64;
    out[start..start + 8].copy_from_slice(&len.to_le_bytes());
}

/// Appends a segment record, `u64 LE len` and the postcard record, to `out`.
fn encode_record<T: Segmented>(record: &T, out: &mut Vec<u8>) {
    append_with_len(record, out);
}

/// Encodes row records straight from screen lines, byte for byte what
/// `encode_record(&RowRecord { row: line.to_row(), .. })` gives, reusing its buffers.
#[derive(Default)]
pub(crate) struct RowEncoder {
    text: String,
    runs: Vec<(usize, usize)>,
}

impl RowEncoder {
    /// Appends `u64 LE len` and the postcard record to `out`.
    pub fn encode(
        &mut self,
        id: u64,
        position: u64,
        at_micros: u64,
        line: &Line,
        out: &mut Vec<u8>,
    ) {
        line.runs_into(&mut self.text, &mut self.runs);
        let record = RowRecordView {
            id,
            position,
            at_micros,
            row: RowView {
                kind: line.kind,
                wrapped: line.wrapped,
                runs: RunsView {
                    text: &self.text,
                    runs: &self.runs,
                    cells: &line.cells,
                },
                annotations: &line.annotations,
                images: &line.images,
            },
        };
        append_with_len(&record, out);
    }
}

// Borrowed twins of `RowRecord`, `Row` and `Run`: postcard writes fields in
// order, so these keep the field order and types of the originals.

#[derive(Serialize)]
struct RowRecordView<'a> {
    id: u64,
    position: u64,
    at_micros: u64,
    row: RowView<'a>,
}

#[derive(Serialize)]
struct RowView<'a> {
    kind: LineKind,
    wrapped: bool,
    runs: RunsView<'a>,
    annotations: &'a [Annotation],
    images: &'a [ImageMark],
}

#[derive(Serialize)]
struct RunView<'a> {
    text: &'a str,
    attrs: &'a Attrs,
}

/// The runs `Line::runs_into` found, serialized as `Vec<Run>`.
struct RunsView<'a> {
    text: &'a str,
    runs: &'a [(usize, usize)],
    cells: &'a [Cell],
}

impl Serialize for RunsView<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.runs.len()))?;
        let mut start = 0;
        for &(end, first) in self.runs {
            seq.serialize_element(&RunView {
                text: &self.text[start..end],
                attrs: &self.cells[first].attrs,
            })?;
            start = end;
        }
        seq.end()
    }
}

/// The bodies of the complete segment records at the start of `bytes`, at
/// most `limit` of them, and the length they span.
fn bodies(bytes: &[u8], limit: usize) -> (Vec<Range<usize>>, u64) {
    let mut bodies = Vec::new();
    let mut at = 0u64;
    while bodies.len() < limit && at + 8 <= bytes.len() as u64 {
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
        bodies.push((at + 8) as usize..end as usize);
        at = end;
    }
    (bodies, at)
}

/// Decodes the complete records at the start of `bytes`: each with its
/// offset into `bytes`, and the length they span.
fn decode_records<T: Segmented>(
    path: &str,
    bytes: &[u8],
    limit: usize,
) -> Result<(Vec<(u64, T)>, u64)> {
    let (bodies, complete) = bodies(bytes, limit);
    let records = bodies
        .into_iter()
        .map(|body| {
            let offset = (body.start - 8) as u64;
            let record = postcard::from_bytes(&bytes[body]).map_err(|e| undecodable(path, e))?;
            Ok((offset, record))
        })
        .collect::<Result<_>>()?;
    Ok((records, complete))
}

/// Segment firsts under `dir`, sorted.
pub(crate) fn segments(store: &impl Store, dir: &str) -> Result<Vec<u64>> {
    numbers(store, dir, ".seg")
}

fn idx_count(store: &impl Store, dir: &str, first: u64) -> Result<u64> {
    let path = idx_path(dir, first);
    Ok(store.size(&path).at(StoreOp::Size, &path)?.unwrap_or(0) / IDX_ENTRY)
}

/// Index entries `range` (relative to the segment) of segment `first`.
fn idx_entries(
    store: &impl Store,
    dir: &str,
    first: u64,
    range: Range<u64>,
) -> Result<Vec<(u64, u64)>> {
    let path = idx_path(dir, first);
    let bytes = store
        .read_at(
            &path,
            range.start * IDX_ENTRY,
            (range.end - range.start) * IDX_ENTRY,
        )
        .at(StoreOp::Read, &path)?;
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

/// The first stored record of type `T`: the first segment's first id, 0
/// when there is none.
pub(crate) fn first<T: Segmented>(store: &impl Store) -> Result<u64> {
    Ok(segments(store, T::DIR)?.first().copied().unwrap_or(0))
}

/// Removes every segment of type `T` whose records all lie before `bound`,
/// never the newest one. Returns whether anything was removed.
pub(crate) fn drop_segments<T: Segmented>(store: &impl Store, bound: u64) -> Result<bool> {
    let mut dropped = false;
    for pair in segments(store, T::DIR)?.windows(2) {
        if pair[1] > bound {
            break;
        }
        let (seg, idx) = (seg_path(T::DIR, pair[0]), idx_path(T::DIR, pair[0]));
        store.remove(&seg).at(StoreOp::Remove, &seg)?;
        store.remove(&idx).at(StoreOp::Remove, &idx)?;
        dropped = true;
    }
    Ok(dropped)
}

/// Records `range`; the range must lie within `count`.
pub(crate) fn read<T: Segmented>(store: &impl Store, range: Range<u64>) -> Result<Vec<T>> {
    read_with::<T, T>(store, range, |path, body| {
        postcard::from_bytes(body).map_err(|e| undecodable(path, e))
    })
}

/// Records `range` as their postcard bodies; the range must lie within `count`.
pub(crate) fn read_bodies<T: Segmented>(
    store: &impl Store,
    range: Range<u64>,
) -> Result<Vec<Vec<u8>>> {
    read_with::<T, _>(store, range, |_, body| Ok(body.to_vec()))
}

/// `f` of the path and body of each record of `range`.
fn read_with<T: Segmented, R>(
    store: &impl Store,
    range: Range<u64>,
    mut f: impl FnMut(&str, &[u8]) -> Result<R>,
) -> Result<Vec<R>> {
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
            None => store.size(&seg).at(StoreOp::Size, &seg)?.unwrap_or(0),
        };
        let bytes = store
            .read_at(&seg, start, end.saturating_sub(start))
            .at(StoreOp::Read, &seg)?;
        let (found, _) = bodies(&bytes, (b - a) as usize);
        if found.len() as u64 != b - a {
            return Err(corrupt(&seg, Corruption::Inconsistent));
        }
        for body in found {
            records.push(f(&seg, &bytes[body])?);
        }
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

/// Appends records to the newest segment, starting a new one every
/// `segment_rows` records. Records are staged first and written in batches.
pub(crate) struct SegmentWriter<T> {
    /// The newest segment's first record and its length in bytes.
    current: Option<(u64, u64)>,
    segment_rows: u64,
    /// The id after the last stored record.
    next: u64,
    /// A record that starts a new segment.
    cut: Option<u64>,
    /// Complete records, `u64 LE len` and body, waiting to be written.
    staged: Vec<u8>,
    /// Per staged record: its id, its `at_micros` and its end in `staged`.
    entries: Vec<(u64, u64, usize)>,
    /// The paths of the newest segment and its index.
    seg_path: String,
    idx_path: String,
    /// Index entries of one write.
    idx: Vec<u8>,
    kind: PhantomData<T>,
}

impl<T: Segmented> SegmentWriter<T> {
    pub fn new(store: &impl Store, segment_rows: u64) -> Result<SegmentWriter<T>> {
        let mut writer = SegmentWriter {
            current: Self::newest(store)?,
            segment_rows: segment_rows.max(1),
            next: count::<T>(store)?,
            cut: None,
            staged: Vec::new(),
            entries: Vec::new(),
            seg_path: String::new(),
            idx_path: String::new(),
            idx: Vec::new(),
            kind: PhantomData,
        };
        writer.set_paths();
        Ok(writer)
    }

    /// The newest segment in the store and its length.
    fn newest(store: &impl Store) -> Result<Option<(u64, u64)>> {
        Ok(match segments(store, T::DIR)?.last() {
            Some(&first) => {
                let seg = seg_path(T::DIR, first);
                Some((
                    first,
                    store.size(&seg).at(StoreOp::Size, &seg)?.unwrap_or(0),
                ))
            }
            None => None,
        })
    }

    fn set_paths(&mut self) {
        if let Some((first, _)) = self.current {
            segment_file(&mut self.seg_path, T::DIR, first, "seg");
            segment_file(&mut self.idx_path, T::DIR, first, "idx");
        }
    }

    /// Record `id` starts a new segment, so the records before it can be
    /// dropped as whole segments.
    pub fn cut(&mut self, id: u64) {
        self.cut = Some(id);
    }

    /// Continues with record `id` in a new, empty segment and removes the
    /// segments before it: the records before `id` are gone. Nothing may be
    /// staged.
    pub fn restart(&mut self, store: &impl Store, id: u64) -> Result<()> {
        debug_assert!(self.entries.is_empty(), "restart with staged records");
        let (seg, idx) = (seg_path(T::DIR, id), idx_path(T::DIR, id));
        store.append(&seg, &[]).at(StoreOp::Append, &seg)?;
        store.append(&idx, &[]).at(StoreOp::Append, &idx)?;
        self.current = Some((id, 0));
        self.set_paths();
        self.next = id;
        self.cut = None;
        drop_segments::<T>(store, id)?;
        Ok(())
    }

    /// Stages record `id`: `encode` appends exactly one segment record to its buffer.
    pub fn stage(&mut self, id: u64, at_micros: u64, encode: impl FnOnce(&mut Vec<u8>)) {
        encode(&mut self.staged);
        self.entries.push((id, at_micros, self.staged.len()));
    }

    pub fn stage_record(&mut self, record: &T) {
        self.stage(record.id(), record.at_micros(), |out| {
            encode_record(record, out)
        });
    }

    /// The number of staged records.
    pub fn staged(&self) -> usize {
        self.entries.len()
    }

    /// Stages and writes `records`.
    pub fn append(&mut self, store: &impl Store, records: &[T]) -> Result<()> {
        for record in records {
            self.stage_record(record);
        }
        self.write(store, self.staged())
    }

    /// Writes the first `n` staged records. Each segment's bytes go before
    /// their index entries, so an entry always names a complete record.
    pub fn write(&mut self, store: &impl Store, n: usize) -> Result<()> {
        let (mut k, mut from) = (0, 0);
        while k < n {
            let id = self.entries[k].0;
            match self.current {
                Some((first, _)) if id - first < self.segment_rows && self.cut != Some(id) => {}
                _ => {
                    if self.cut == Some(id) {
                        self.cut = None;
                    }
                    self.current = Some((id, 0));
                    self.set_paths();
                }
            }
            let (first, len) = self.current.expect("set above");
            self.idx.clear();
            let mut end = from;
            while k < n
                && self.entries[k].0 - first < self.segment_rows
                && self.cut != Some(self.entries[k].0)
            {
                let (id, at_micros, record_end) = self.entries[k];
                let offset = len + (end - from) as u64;
                self.idx.extend_from_slice(&offset.to_le_bytes());
                self.idx.extend_from_slice(&at_micros.to_le_bytes());
                end = record_end;
                self.next = id + 1;
                k += 1;
            }
            store
                .append(&self.seg_path, &self.staged[from..end])
                .at(StoreOp::Append, &self.seg_path)?;
            store
                .append(&self.idx_path, &self.idx)
                .at(StoreOp::Append, &self.idx_path)?;
            self.current = Some((first, len + (end - from) as u64));
            from = end;
        }
        self.staged.drain(..from);
        self.entries.drain(..n);
        for entry in &mut self.entries {
            entry.2 -= from;
        }
        // Every record before the cut is stored and none after it: the cut
        // starts an empty segment, so the ones before it can go now.
        if let Some(c) = self.cut
            && self.next == c
        {
            let (seg, idx) = (seg_path(T::DIR, c), idx_path(T::DIR, c));
            store.append(&seg, &[]).at(StoreOp::Append, &seg)?;
            store.append(&idx, &[]).at(StoreOp::Append, &idx)?;
            self.current = Some((c, 0));
            self.set_paths();
            self.cut = None;
        }
        Ok(())
    }

    /// Cuts a torn tail off the newest segment and rebuilds its index from it.
    /// Returns the number of records in the store.
    pub fn repair(&mut self, store: &impl Store) -> Result<u64> {
        let Some((first, _)) = self.current else {
            return Ok(0);
        };
        let seg = seg_path(T::DIR, first);
        let size = store.size(&seg).at(StoreOp::Size, &seg)?.unwrap_or(0);
        let bytes = store.read_at(&seg, 0, size).at(StoreOp::Read, &seg)?;
        let (records, complete) = decode_records::<T>(&seg, &bytes, usize::MAX)?;
        if complete < size {
            store.truncate(&seg, complete).at(StoreOp::Truncate, &seg)?;
        }
        let mut idx = Vec::with_capacity(records.len() * IDX_ENTRY as usize);
        for (offset, record) in &records {
            if record.id() != first + idx.len() as u64 / IDX_ENTRY {
                return Err(corrupt(&seg, Corruption::Inconsistent));
            }
            idx.extend_from_slice(&offset.to_le_bytes());
            idx.extend_from_slice(&record.at_micros().to_le_bytes());
        }
        let idx_file = idx_path(T::DIR, first);
        store.put(&idx_file, &idx).at(StoreOp::Put, &idx_file)?;
        self.current = Some((first, complete));
        self.set_paths();
        self.next = first + records.len() as u64;
        Ok(self.next)
    }

    /// Drops every stored record from `n` on; staged records stay staged.
    pub fn truncate(&mut self, store: &impl Store, n: u64) -> Result<()> {
        let dir = T::DIR;
        for first in segments(store, dir)?.into_iter().rev() {
            if first >= n && first > 0 {
                let (seg, idx) = (seg_path(dir, first), idx_path(dir, first));
                store.remove(&seg).at(StoreOp::Remove, &seg)?;
                store.remove(&idx).at(StoreOp::Remove, &idx)?;
                continue;
            }
            let count = idx_count(store, dir, first)?;
            let keep = n - first;
            if keep < count {
                let offset = idx_entries(store, dir, first, keep..keep + 1)?[0].0;
                let (seg, idx) = (seg_path(dir, first), idx_path(dir, first));
                store.truncate(&seg, offset).at(StoreOp::Truncate, &seg)?;
                store
                    .truncate(&idx, keep * IDX_ENTRY)
                    .at(StoreOp::Truncate, &idx)?;
            }
            break;
        }
        self.next = self.next.min(n);
        self.current = Self::newest(store)?;
        self.set_paths();
        Ok(())
    }
}

pub(crate) fn image_path(hash: &ImageHash) -> String {
    format!("images/{hash}.webp")
}

/// Stores an image unless `stored` holds it: its WebP bytes first, then its
/// hash in the index, so that an indexed hash names a whole image unless
/// compaction removed it since. `stored` holds the images the store has.
pub(crate) fn store_image(
    store: &impl Store,
    stored: &mut HashSet<ImageHash>,
    hash: &ImageHash,
    webp: &[u8],
) -> Result<()> {
    if stored.contains(hash) {
        return Ok(());
    }
    let path = image_path(hash);
    if store.size(&path).at(StoreOp::Size, &path)?.is_none() {
        store.put(&path, webp).at(StoreOp::Put, &path)?;
    }
    index_image(store, hash)?;
    stored.insert(*hash);
    Ok(())
}

/// Appends `hash` to the image index.
pub(crate) fn index_image(store: &impl Store, hash: &ImageHash) -> Result<()> {
    store
        .append(IMAGE_INDEX, &hash.0)
        .at(StoreOp::Append, IMAGE_INDEX)
}

/// The number of entries in the image index, torn tail included.
pub(crate) fn image_count(store: &impl Store) -> Result<u64> {
    let size = store
        .size(IMAGE_INDEX)
        .at(StoreOp::Size, IMAGE_INDEX)?
        .unwrap_or(0);
    Ok(size / HASH_LEN as u64)
}

/// The image index from entry `from` on. A partial or zero-filled entry ends
/// it, as a torn tail does.
pub(crate) fn image_hashes(store: &impl Store, from: u64) -> Result<Vec<ImageHash>> {
    let size = store
        .size(IMAGE_INDEX)
        .at(StoreOp::Size, IMAGE_INDEX)?
        .unwrap_or(0);
    let start = from * HASH_LEN as u64;
    if size <= start {
        return Ok(Vec::new());
    }
    let bytes = store
        .read_at(IMAGE_INDEX, start, size - start)
        .at(StoreOp::Read, IMAGE_INDEX)?;
    let (entries, _) = bytes.as_chunks::<HASH_LEN>();
    Ok(entries
        .iter()
        .take_while(|e| e.iter().any(|&b| b != 0))
        .map(|&e| ImageHash(e))
        .collect())
}

/// The indexed hashes, after cutting a torn tail off the index.
pub(crate) fn repair_image_index(store: &impl Store) -> Result<Vec<ImageHash>> {
    let hashes = image_hashes(store, 0)?;
    let complete = (hashes.len() * HASH_LEN) as u64;
    let size = store
        .size(IMAGE_INDEX)
        .at(StoreOp::Size, IMAGE_INDEX)?
        .unwrap_or(0);
    if size > complete {
        store
            .truncate(IMAGE_INDEX, complete)
            .at(StoreOp::Truncate, IMAGE_INDEX)?;
    }
    Ok(hashes)
}

/// The number of entries in the image index and the indexed hashes whose
/// image is stored, after cutting a torn tail off the index. An indexed
/// image may have been removed since.
pub(crate) fn stored_images(store: &impl Store) -> Result<(u64, HashSet<ImageHash>)> {
    let files: HashSet<String> = store
        .list("images")
        .at(StoreOp::List, "images")?
        .into_iter()
        .collect();
    let indexed = repair_image_index(store)?;
    let entries = indexed.len() as u64;
    let stored = indexed
        .into_iter()
        .filter(|h| files.contains(&format!("{h}.webp")))
        .collect();
    Ok((entries, stored))
}

/// Removes every stored image outside `keep`, from the store and from
/// `stored`; the index keeps their entries.
pub(crate) fn remove_images(
    store: &impl Store,
    stored: &mut HashSet<ImageHash>,
    keep: &BTreeSet<ImageHash>,
) -> Result<()> {
    let names: BTreeSet<String> = keep.iter().map(|h| format!("{h}.webp")).collect();
    for name in store.list("images").at(StoreOp::List, "images")? {
        if !names.contains(&name) {
            let path = format!("images/{name}");
            store.remove(&path).at(StoreOp::Remove, &path)?;
        }
    }
    stored.retain(|h| keep.contains(h));
    Ok(())
}

/// An image's WebP bytes.
pub(crate) fn read_image(store: &impl Store, hash: &ImageHash) -> Result<Vec<u8>> {
    let path = image_path(hash);
    let size = store
        .size(&path)
        .at(StoreOp::Size, &path)?
        .ok_or_else(|| corrupt(&path, Corruption::Inconsistent))?;
    store.read_at(&path, 0, size).at(StoreOp::Read, &path)
}

/// The placements `ids` and their decoded images: placements `state` still
/// knows from it, the others from the store, images from the store,
/// including those `state`'s programs may place later by id.
pub(crate) fn load_images(
    store: &impl Store,
    state: Option<&State>,
    ids: &BTreeSet<u64>,
) -> Result<(BTreeMap<u64, Placement>, crate::encode::Webps)> {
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
        return Err(corrupt("placements", Corruption::Inconsistent));
    }
    let mut hashes: BTreeSet<ImageHash> = placements.values().map(|p| p.image).collect();
    if let Some(state) = state {
        hashes.extend(state.images.by_kitty_id.values().map(|k| k.hash));
    }
    let mut webps = BTreeMap::new();
    for hash in hashes {
        webps.insert(hash, read_image(store, &hash)?);
    }
    Ok((placements, webps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Corruption, Error};
    use crate::store::MemStore;

    #[test]
    fn a_zero_filled_tail_is_a_torn_tail() {
        let store = MemStore::default();
        let path = out_path(0);
        let mut bytes = Vec::new();
        record(OUTPUT, 1, None, b"ab", &mut bytes);
        record(OUTPUT, 2, Some(1), b"cd", &mut bytes);
        store.append(&path, &bytes).unwrap();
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
        let mut bytes = Vec::new();
        let head = KeyHead {
            engine: ENGINE_VERSION,
            position: 0,
            at_micros: 1,
            next_row: 0,
            history_start: 0,
            placement_start: 0,
        };
        encode_keyframe(&mut bytes, &head, &state);
        store.put(&key_path(0), &bytes).unwrap();
        assert!(matches!(
            read_keyframe(&store, 0),
            Err(Error::Corrupt {
                kind: Corruption::Undecodable,
                source: None,
                ..
            })
        ));
    }

    #[test]
    fn keyframe_errors_say_what_is_wrong() {
        let store = MemStore::default();
        let head =
            postcard::to_allocvec(&(9u32, ENGINE_VERSION, 0u64, 1u64, 0u64, 0u64, 0u64)).unwrap();
        store.put(&key_path(0), &head).unwrap();
        assert!(matches!(
            read_key_head(&store, 0),
            Err(Error::Corrupt {
                kind: Corruption::UnknownVersion { found: 9 },
                ..
            })
        ));
        store.put(&key_path(0), &[0xff; 3]).unwrap();
        assert!(matches!(
            read_keyframe(&store, 0),
            Err(Error::Corrupt {
                kind: Corruption::Undecodable,
                source: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn a_row_encodes_as_its_record() {
        use crate::image::NoImageSource;
        use crate::term::{Effect, Output, Term};
        use crate::testgen::{Rng, Vocab, stream};

        let d = Dimensions { cols: 40, rows: 12 };
        let input = stream(&mut Rng::new(7), 20_000, d, Vocab { kitty_ids: true });
        let mut encoder = RowEncoder::default();
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let mut check = |line: &Line| {
            a.clear();
            b.clear();
            encoder.encode(3, 4, 5, line, &mut a);
            let record = RowRecord {
                id: 3,
                position: 4,
                at_micros: 5,
                row: line.to_row(),
            };
            encode_record(&record, &mut b);
            assert_eq!(a, b, "{:?}", record.row);
        };
        let mut term = Term::new(d);
        term.feed(
            &input,
            &mut NoImageSource,
            &mut Output::default(),
            &mut |e| {
                if let Effect::Frozen { line, .. } = e {
                    check(line);
                }
            },
        );
        let state = term.state();
        for line in state.primary.lines.iter().chain(&state.alternate.lines) {
            check(line);
        }
    }
}
