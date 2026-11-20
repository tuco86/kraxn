//! The layout of a log in a store, shared by the recorder and the reader.
//!
//! - `out/<start>`: the raw log from output position `start`, as records of
//!   `head: varint` (`payload len << 4 | kind`), `at: varint` and the
//!   payload. `at` is the absolute `at_micros` in a file's first record and
//!   the zigzag delta to the previous record's in every later one. A new file
//!   starts at every keyframe.
//! - `keys/<position>`: a postcard `Keyframe`.
//! - `rows/<first>.seg`: rows as frames of records, see `SegmentWriter`.
//! - `rows/<first>.idx`: per block of frames its first id, offset and at_micros.
//! - `placements/<first>.seg` and `.idx`: the same for `PlacementRecord`s.
//! - `images/<hash>.webp`: an image as lossless WebP, under the hash of its pixels.
//! - `images.idx`: the 32-byte hash of every image, in the order they were
//!   stored; an image compaction removed keeps its entry.
//!
//! Numbers are 20-digit zero-padded decimals. A record or frame whose length
//! runs past the end of its object is a torn tail, and so is one that starts
//! with a 0 byte or a zero hash, which only the zeros a power loss leaves
//! produce: readers stop there.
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

use serde::{Deserialize, Serialize};

use crate::cell::{Placement, Row};
use crate::codec::{self, get_varint, put_varint, unzigzag, zigzag};
use crate::error::{Corruption, Result, StoreContext, StoreOp, corrupt, undecodable};
use crate::grid::Line;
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
/// Index entry: `first_id`, `offset` and `at_micros` of a block, as `u64 LE`.
const IDX_ENTRY: u64 = 24;
/// A segment block ends once it reached this many bytes.
const BLOCK_BYTES: u64 = 32 * 1024;
/// Frame tags.
const START: u8 = 2;
const CONTINUE: u8 = 1;
const KEYFRAME_VERSION: u32 = 6;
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
pub(crate) trait Segmented: Sized {
    const DIR: &'static str;
    fn id(&self) -> u64;
    fn at_micros(&self) -> u64;
    /// Stored as deltas: rows their output position, placements 0.
    fn key(&self) -> u64;
    fn encode_body(&self, out: &mut Vec<u8>);
    /// The record and the bytes its body took; None when undecodable.
    fn decode_body(id: u64, at_micros: u64, key: u64, bytes: &[u8]) -> Option<(Self, usize)>;
}

impl Segmented for RowRecord {
    const DIR: &'static str = "rows";

    fn id(&self) -> u64 {
        self.id
    }

    fn at_micros(&self) -> u64 {
        self.at_micros
    }

    fn key(&self) -> u64 {
        self.position
    }

    fn encode_body(&self, out: &mut Vec<u8>) {
        let row = &self.row;
        codec::put_row(
            row.kind,
            row.wrapped,
            row.runs.iter().map(|r| (r.text.as_str(), &r.attrs)),
            &row.annotations,
            &row.images,
            out,
        );
    }

    fn decode_body(id: u64, at_micros: u64, key: u64, bytes: &[u8]) -> Option<(Self, usize)> {
        let mut at = 0;
        let row = codec::get_row(bytes, &mut at)?;
        Some((
            RowRecord {
                id,
                position: key,
                at_micros,
                row,
            },
            at,
        ))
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

    fn key(&self) -> u64 {
        0
    }

    fn encode_body(&self, out: &mut Vec<u8>) {
        *out = postcard::to_extend(&self.placement, std::mem::take(out))
            .expect("postcard serializes every placement into a vector");
    }

    fn decode_body(id: u64, at_micros: u64, _key: u64, bytes: &[u8]) -> Option<(Self, usize)> {
        let (placement, rest) = postcard::take_from_bytes::<Placement>(bytes).ok()?;
        (placement.id == id).then(|| {
            (
                PlacementRecord {
                    at_micros,
                    placement,
                },
                bytes.len() - rest.len(),
            )
        })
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

/// Encodes row bodies straight from screen lines, byte for byte what
/// `RowRecord::encode_body` gives for `line.to_row()`, reusing its buffers.
#[derive(Default)]
pub(crate) struct RowEncoder {
    text: String,
    runs: Vec<(usize, usize)>,
}

impl RowEncoder {
    /// Appends the body of a row record to `out`.
    pub fn encode(&mut self, line: &Line, out: &mut Vec<u8>) {
        line.runs_into(&mut self.text, &mut self.runs);
        let (text, runs, cells) = (&self.text, &self.runs, &line.cells);
        let runs = runs.iter().enumerate().map(move |(i, &(end, first))| {
            let start = if i == 0 { 0 } else { runs[i - 1].0 };
            (&text[start..end], &cells[first].attrs)
        });
        codec::put_row(
            line.kind,
            line.wrapped,
            runs,
            &line.annotations,
            &line.images,
            out,
        );
    }
}

/// A frame of a segment file, see `SegmentWriter`.
struct Frame {
    /// The frame starts a block.
    start: bool,
    /// Where the frame starts and ends in the bytes it was parsed from.
    offset: usize,
    end: usize,
    first_id: u64,
    at_micros: u64,
    /// Absolute keys, one per record.
    keys: Vec<u64>,
    /// The record bodies in the bytes the frame was parsed from.
    bodies: Range<usize>,
}

/// After a frame: the id after its last record, its `at_micros` and its last key.
type Cursor = Option<(u64, u64, u64)>;

/// Parses the frame at `at` of `bytes`, which start at a frame. `Ok(None)`
/// marks a torn tail; a start frame replaces `cursor`, a continuing frame
/// needs it.
fn parse_frame(path: &str, bytes: &[u8], at: usize, cursor: &mut Cursor) -> Result<Option<Frame>> {
    let start = match bytes.get(at) {
        None | Some(0) => return Ok(None),
        Some(&START) => true,
        Some(&CONTINUE) => false,
        Some(_) => return Err(corrupt(path, Corruption::Undecodable)),
    };
    let mut k = at + 1;
    let Some(len) = get_varint(bytes, &mut k) else {
        return Ok(None);
    };
    let Some(end) = usize::try_from(len)
        .ok()
        .and_then(|len| k.checked_add(len))
        .filter(|&end| end <= bytes.len())
    else {
        return Ok(None);
    };
    let content = &bytes[..end];
    let bad = || corrupt(path, Corruption::Undecodable);
    let varint = |k: &mut usize| get_varint(content, k).ok_or_else(bad);
    let (first_id, at_micros, mut key) = if start {
        (varint(&mut k)?, varint(&mut k)?, 0)
    } else {
        let Some((next, prev_at, prev_key)) = *cursor else {
            return Err(corrupt(path, Corruption::Inconsistent));
        };
        let delta = unzigzag(varint(&mut k)?);
        (next, prev_at.wrapping_add(delta as u64), prev_key)
    };
    let count = varint(&mut k)?;
    // Every key takes at least one byte.
    if count == 0 || count > (end - k) as u64 {
        return Err(bad());
    }
    let next = first_id.checked_add(count).ok_or_else(bad)?;
    let mut keys = Vec::with_capacity(count as usize);
    for _ in 0..count {
        key = key.wrapping_add(varint(&mut k)?);
        keys.push(key);
    }
    *cursor = Some((next, at_micros, key));
    Ok(Some(Frame {
        start,
        offset: at,
        end,
        first_id,
        at_micros,
        keys,
        bodies: k..end,
    }))
}

/// The first `n` records of `frame` and where their bodies end in `bytes`.
fn decode_some<T: Segmented>(
    path: &str,
    bytes: &[u8],
    frame: &Frame,
    n: usize,
) -> Result<(Vec<T>, usize)> {
    let mut at = frame.bodies.start;
    let mut records = Vec::with_capacity(n);
    for (i, &key) in frame.keys[..n].iter().enumerate() {
        let id = frame.first_id + i as u64;
        let (record, used) = T::decode_body(id, frame.at_micros, key, &bytes[at..frame.bodies.end])
            .ok_or_else(|| corrupt(path, Corruption::Undecodable))?;
        records.push(record);
        at += used;
    }
    Ok((records, at))
}

/// All records of `frame`, whose bodies must fill it exactly.
fn decode_bodies<T: Segmented>(path: &str, bytes: &[u8], frame: &Frame) -> Result<Vec<T>> {
    let (records, end) = decode_some(path, bytes, frame, frame.keys.len())?;
    if end != frame.bodies.end {
        return Err(corrupt(path, Corruption::Undecodable));
    }
    Ok(records)
}

/// Appends a segment record as the record stream carries it: its key and
/// `at_micros` as varints, then its body. Its id is the receiver's next.
pub(crate) fn encode_streamed<T: Segmented>(record: &T, out: &mut Vec<u8>) {
    put_varint(record.key(), out);
    put_varint(record.at_micros(), out);
    record.encode_body(out);
}

/// Record `id` from a payload `encode_streamed` wrote; `None` when the
/// payload is not exactly one.
pub(crate) fn decode_streamed<T: Segmented>(id: u64, payload: &[u8]) -> Option<T> {
    let mut k = 0;
    let key = get_varint(payload, &mut k)?;
    let at_micros = get_varint(payload, &mut k)?;
    let (record, used) = T::decode_body(id, at_micros, key, &payload[k..])?;
    (k + used == payload.len()).then_some(record)
}

/// Encodes a frame of the records `first_id..` with `keys` and `bodies`
/// into `out`, using `content` as scratch. `prev` is the previous frame's
/// `at_micros` and last key for a continuing frame, `None` for a start frame.
fn encode_frame(
    first_id: u64,
    at_micros: u64,
    prev: Option<(u64, u64)>,
    keys: impl ExactSizeIterator<Item = u64>,
    bodies: &[u8],
    content: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    content.clear();
    let mut last = match prev {
        None => {
            put_varint(first_id, content);
            put_varint(at_micros, content);
            0
        }
        Some((prev_at, prev_key)) => {
            put_varint(zigzag(at_micros.wrapping_sub(prev_at) as i64), content);
            prev_key
        }
    };
    put_varint(keys.len() as u64, content);
    for key in keys {
        put_varint(key.wrapping_sub(last), content);
        last = key;
    }
    out.push(if prev.is_none() { START } else { CONTINUE });
    put_varint((content.len() + bodies.len()) as u64, out);
    out.extend_from_slice(content);
    out.extend_from_slice(bodies);
}

/// Segment firsts under `dir`, sorted.
pub(crate) fn segments(store: &impl Store, dir: &str) -> Result<Vec<u64>> {
    numbers(store, dir, ".seg")
}

/// The index entries of segment `first`: per block its first id, offset and
/// `at_micros`. `limit` caps the bytes read.
fn idx_entries(
    store: &impl Store,
    dir: &str,
    first: u64,
    limit: u64,
) -> Result<Vec<(u64, u64, u64)>> {
    let path = idx_path(dir, first);
    let Some(size) = store.size(&path).at(StoreOp::Size, &path)? else {
        return Ok(Vec::new());
    };
    let bytes = store
        .read_at(&path, 0, size.min(limit))
        .at(StoreOp::Read, &path)?;
    let (entries, _) = bytes.as_chunks::<{ IDX_ENTRY as usize }>();
    Ok(entries
        .iter()
        .map(|e| (u64_at(e, 0), u64_at(e, 8), u64_at(e, 16)))
        .collect())
}

/// Bytes `from..to` of `path`, to its end when `to` is `None`.
fn read_span(store: &impl Store, path: &str, from: u64, to: Option<u64>) -> Result<Vec<u8>> {
    let to = match to {
        Some(to) => to,
        None => store.size(path).at(StoreOp::Size, path)?.unwrap_or(0),
    };
    store
        .read_at(path, from, to.saturating_sub(from))
        .at(StoreOp::Read, path)
}

/// The number of records of type `T` in the store.
pub(crate) fn count<T: Segmented>(store: &impl Store) -> Result<u64> {
    let Some(&first) = segments(store, T::DIR)?.last() else {
        return Ok(0);
    };
    let Some(&(id, offset, _)) = idx_entries(store, T::DIR, first, u64::MAX)?.last() else {
        return Ok(first);
    };
    let seg = seg_path(T::DIR, first);
    let bytes = read_span(store, &seg, offset, None)?;
    let (mut cursor, mut at, mut n) = (None, 0, 0);
    while let Some(frame) = parse_frame(&seg, &bytes, at, &mut cursor)? {
        n += frame.keys.len() as u64;
        at = frame.end;
    }
    Ok(id + n)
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
    let dir = T::DIR;
    let segments = segments(store, dir)?;
    let mut records = Vec::new();
    for (k, &first) in segments.iter().enumerate() {
        let next = segments.get(k + 1).copied().unwrap_or(u64::MAX);
        if next <= range.start || first >= range.end {
            continue;
        }
        let entries = idx_entries(store, dir, first, u64::MAX)?;
        if entries.is_empty() {
            continue;
        }
        let lo = range.start.max(first);
        let b = entries.partition_point(|e| e.0 <= lo).saturating_sub(1);
        let end = entries.iter().find(|e| e.0 >= range.end).map(|e| e.1);
        let seg = seg_path(dir, first);
        let bytes = read_span(store, &seg, entries[b].1, end)?;
        let (mut cursor, mut at) = (None, 0);
        let mut found = Vec::new();
        while let Some(frame) = parse_frame(&seg, &bytes, at, &mut cursor)? {
            at = frame.end;
            if frame.first_id >= range.end {
                break;
            }
            if frame.first_id + frame.keys.len() as u64 <= lo {
                continue;
            }
            let decoded = decode_bodies::<T>(&seg, &bytes, &frame)?;
            found.extend(
                decoded
                    .into_iter()
                    .filter(|r| (lo..range.end).contains(&r.id())),
            );
        }
        if found.first().is_some_and(|r| r.id() != lo) {
            return Err(corrupt(&seg, Corruption::Inconsistent));
        }
        records.extend(found);
    }
    Ok(records)
}

/// The first row at or after `at_micros`, or the row count.
pub(crate) fn row_at_time(store: &impl Store, at_micros: u64) -> Result<u64> {
    let dir = RowRecord::DIR;
    let segments = segments(store, dir)?;
    let first_at = |first: u64| -> Result<u64> {
        Ok(idx_entries(store, dir, first, IDX_ENTRY)?
            .first()
            .map_or(u64::MAX, |e| e.2))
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
    let entries = idx_entries(store, dir, first, u64::MAX)?;
    if entries.is_empty() {
        return Ok(first);
    }
    // Blocks before `j` hold only rows before `at_micros`, blocks after it only later ones.
    let j = entries
        .partition_point(|e| e.2 < at_micros)
        .saturating_sub(1);
    let next = entries.get(j + 1);
    let seg = seg_path(dir, first);
    let bytes = read_span(store, &seg, entries[j].1, next.map(|e| e.1))?;
    let (mut cursor, mut at, mut end) = (None, 0, entries[j].0);
    while let Some(frame) = parse_frame(&seg, &bytes, at, &mut cursor)? {
        if frame.at_micros >= at_micros {
            return Ok(frame.first_id);
        }
        at = frame.end;
        end = frame.first_id + frame.keys.len() as u64;
    }
    Ok(next.map_or(end, |e| e.0))
}

/// Appends records to the newest segment, starting a new one every
/// `segment_rows` records. Records are staged first and written in batches.
///
/// A segment file `<first>.seg` is a sequence of frames: a tag (2 starts a
/// block, 1 continues it, 0 is a torn tail), a varint content length and the
/// content. A start frame's content is `first_id`, `at_micros` and `count`;
/// a continuing frame's is the zigzag delta of `at_micros` to the previous
/// frame and `count`, its first id the previous frame's next. The `count`
/// keys follow as varint deltas (from 0 in a start frame, else from the
/// previous frame's last key), then the record bodies back to back. A frame
/// holds records of one `at_micros`.
///
/// A block is a start frame and the continuing frames after it; a new block
/// starts once the open one reached `BLOCK_BYTES`, at a segment start and
/// on the first write after `new`, `repair` or `truncate`. The index
/// `<first>.idx` holds per block its first id, offset and `at_micros` as
/// `u64 LE`, all of which the start frames repeat.
pub(crate) struct SegmentWriter<T> {
    /// The newest segment's first record and its stored length in bytes.
    current: Option<(u64, u64)>,
    segment_rows: u64,
    /// The id after the last stored record.
    next: u64,
    /// A record that starts a new segment.
    cut: Option<u64>,
    /// The open block's start offset in the newest segment; `None`: the
    /// next frame starts a block.
    block: Option<u64>,
    /// The last frame's `at_micros` and last key, while a block is open.
    last_at: u64,
    last_key: u64,
    /// Record bodies waiting to be written.
    staged: Vec<u8>,
    /// Per staged record: its id, `at_micros`, key and end in `staged`.
    entries: Vec<(u64, u64, u64, usize)>,
    /// Frames and index entries of one write, and a frame's content.
    seg_buf: Vec<u8>,
    idx: Vec<u8>,
    content: Vec<u8>,
    /// The paths of the newest segment and its index.
    seg_path: String,
    idx_path: String,
    kind: PhantomData<T>,
}

impl<T: Segmented> SegmentWriter<T> {
    pub fn new(store: &impl Store, segment_rows: u64) -> Result<SegmentWriter<T>> {
        let mut writer = SegmentWriter {
            current: Self::newest(store)?,
            segment_rows: segment_rows.max(1),
            next: count::<T>(store)?,
            cut: None,
            block: None,
            last_at: 0,
            last_key: 0,
            staged: Vec::new(),
            entries: Vec::new(),
            seg_buf: Vec::new(),
            idx: Vec::new(),
            content: Vec::new(),
            seg_path: String::new(),
            idx_path: String::new(),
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
        self.block = None;
        self.set_paths();
        self.next = id;
        self.cut = None;
        drop_segments::<T>(store, id)?;
        Ok(())
    }

    /// Stages record `id`: `encode` appends exactly one record body to its buffer.
    pub fn stage(&mut self, id: u64, at_micros: u64, key: u64, encode: impl FnOnce(&mut Vec<u8>)) {
        encode(&mut self.staged);
        self.entries.push((id, at_micros, key, self.staged.len()));
    }

    pub fn stage_record(&mut self, record: &T) {
        self.stage(record.id(), record.at_micros(), record.key(), |out| {
            record.encode_body(out)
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

    /// Appends the frames and index entries encoded so far to the newest
    /// segment, frames first, so an entry always names a complete frame.
    fn flush(&mut self, store: &impl Store) -> Result<()> {
        if self.seg_buf.is_empty() {
            return Ok(());
        }
        store
            .append(&self.seg_path, &self.seg_buf)
            .at(StoreOp::Append, &self.seg_path)?;
        store
            .append(&self.idx_path, &self.idx)
            .at(StoreOp::Append, &self.idx_path)?;
        if let Some((_, len)) = &mut self.current {
            *len += self.seg_buf.len() as u64;
        }
        self.seg_buf.clear();
        self.idx.clear();
        Ok(())
    }

    /// Writes the first `n` staged records.
    pub fn write(&mut self, store: &impl Store, n: usize) -> Result<()> {
        let (mut k, mut from) = (0, 0);
        while k < n {
            let (id, at_micros, _, _) = self.entries[k];
            let fits = matches!(self.current, Some((first, _))
                if id - first < self.segment_rows && self.cut != Some(id));
            if !fits {
                self.flush(store)?;
                if self.cut == Some(id) {
                    self.cut = None;
                }
                self.current = Some((id, 0));
                self.block = None;
                self.set_paths();
            }
            let (first, len) = self.current.expect("set above");
            let mut j = k + 1;
            while j < n
                && self.entries[j].1 == at_micros
                && self.entries[j].0 - first < self.segment_rows
                && self.cut != Some(self.entries[j].0)
            {
                j += 1;
            }
            let offset = len + self.seg_buf.len() as u64;
            let prev = match self.block {
                Some(block) if offset - block < BLOCK_BYTES => Some((self.last_at, self.last_key)),
                _ => {
                    self.idx.extend_from_slice(&id.to_le_bytes());
                    self.idx.extend_from_slice(&offset.to_le_bytes());
                    self.idx.extend_from_slice(&at_micros.to_le_bytes());
                    self.block = Some(offset);
                    None
                }
            };
            let (last_id, _, last_key, end) = self.entries[j - 1];
            encode_frame(
                id,
                at_micros,
                prev,
                self.entries[k..j].iter().map(|e| e.2),
                &self.staged[from..end],
                &mut self.content,
                &mut self.seg_buf,
            );
            self.last_at = at_micros;
            self.last_key = last_key;
            self.next = last_id + 1;
            (k, from) = (j, end);
        }
        self.flush(store)?;
        self.staged.drain(..from);
        self.entries.drain(..n);
        for entry in &mut self.entries {
            entry.3 -= from;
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
            self.block = None;
            self.set_paths();
            self.cut = None;
        }
        Ok(())
    }

    /// Cuts a torn tail off the newest segment and rebuilds its index from
    /// its start frames. Returns the number of records in the store.
    pub fn repair(&mut self, store: &impl Store) -> Result<u64> {
        let Some((first, _)) = self.current else {
            return Ok(0);
        };
        let seg = seg_path(T::DIR, first);
        let bytes = read_span(store, &seg, 0, None)?;
        let (mut cursor, mut at, mut next) = (None, 0, first);
        let mut idx = Vec::new();
        while let Some(frame) = parse_frame(&seg, &bytes, at, &mut cursor)? {
            if frame.first_id != next {
                return Err(corrupt(&seg, Corruption::Inconsistent));
            }
            decode_bodies::<T>(&seg, &bytes, &frame)?;
            if frame.start {
                idx.extend_from_slice(&frame.first_id.to_le_bytes());
                idx.extend_from_slice(&(frame.offset as u64).to_le_bytes());
                idx.extend_from_slice(&frame.at_micros.to_le_bytes());
            }
            next += frame.keys.len() as u64;
            at = frame.end;
        }
        if at < bytes.len() {
            store
                .truncate(&seg, at as u64)
                .at(StoreOp::Truncate, &seg)?;
        }
        let idx_file = idx_path(T::DIR, first);
        store.put(&idx_file, &idx).at(StoreOp::Put, &idx_file)?;
        self.current = Some((first, at as u64));
        self.block = None;
        self.set_paths();
        self.next = next;
        Ok(next)
    }

    /// Drops every stored record from `n` on; staged records stay staged.
    pub fn truncate(&mut self, store: &impl Store, n: u64) -> Result<()> {
        let dir = T::DIR;
        for first in segments(store, dir)?.into_iter().rev() {
            let seg = seg_path(dir, first);
            if first >= n && first > 0 {
                let idx = idx_path(dir, first);
                store.remove(&seg).at(StoreOp::Remove, &seg)?;
                store.remove(&idx).at(StoreOp::Remove, &idx)?;
                continue;
            }
            self.truncate_segment(store, &seg, n)?;
            break;
        }
        self.current = Self::newest(store)?;
        self.set_paths();
        self.repair(store)?;
        Ok(())
    }

    /// Drops the records from `n` on from segment file `seg`; a frame that
    /// holds `n` keeps its records before it.
    fn truncate_segment(&mut self, store: &impl Store, seg: &str, n: u64) -> Result<()> {
        let bytes = read_span(store, seg, 0, None)?;
        let (mut cursor, mut at) = (None, 0);
        loop {
            let before = cursor;
            let Some(frame) = parse_frame(seg, &bytes, at, &mut cursor)? else {
                return Ok(());
            };
            at = frame.end;
            if n >= frame.first_id + frame.keys.len() as u64 {
                continue;
            }
            store
                .truncate(seg, frame.offset as u64)
                .at(StoreOp::Truncate, seg)?;
            let keep = n.saturating_sub(frame.first_id) as usize;
            if keep > 0 {
                let (_, end) = decode_some::<T>(seg, &bytes, &frame, keep)?;
                let prev = match before {
                    Some((_, at, key)) if !frame.start => Some((at, key)),
                    _ => None,
                };
                let mut out = Vec::new();
                encode_frame(
                    frame.first_id,
                    frame.at_micros,
                    prev,
                    frame.keys[..keep].iter().copied(),
                    &bytes[frame.bodies.start..end],
                    &mut self.content,
                    &mut out,
                );
                store.append(seg, &out).at(StoreOp::Append, seg)?;
            }
            return Ok(());
        }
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
            encoder.encode(line, &mut a);
            let record = RowRecord {
                id: 3,
                position: 4,
                at_micros: 5,
                row: line.to_row(),
            };
            record.encode_body(&mut b);
            assert_eq!(a, b, "{:?}", record.row);
            assert_eq!(RowRecord::decode_body(3, 5, 4, &b), Some((record, b.len())));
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

    fn row_record(id: u64, at_micros: u64) -> RowRecord {
        RowRecord {
            id,
            position: 10 * id,
            at_micros,
            row: Row {
                runs: vec![crate::cell::Run {
                    text: format!("row {id}"),
                    attrs: crate::cell::Attrs::default(),
                }],
                ..Row::default()
            },
        }
    }

    #[test]
    fn truncating_inside_a_frame_keeps_its_first_rows() {
        let store = MemStore::default();
        let mut writer = SegmentWriter::<RowRecord>::new(&store, 1_000).unwrap();
        let staged: Vec<_> = (0..10).map(|id| row_record(id, 7)).collect();
        writer.append(&store, &staged).unwrap();
        writer.truncate(&store, 4).unwrap();
        assert_eq!(count::<RowRecord>(&store).unwrap(), 4);
        assert_eq!(read::<RowRecord>(&store, 0..4).unwrap(), staged[..4]);
        let more: Vec<_> = (4..8).map(|id| row_record(id, 8)).collect();
        writer.append(&store, &more).unwrap();
        let ids: Vec<u64> = read::<RowRecord>(&store, 0..8)
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, (0..8).collect::<Vec<_>>());
    }
}
