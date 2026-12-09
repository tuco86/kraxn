//! The layout of a log in a store, shared by the recorder and the reader.
//!
//! - `replay/<position>`: a keyframe, then the raw log from its output
//!   position on. The keyframe is `KEY_HEAD_LEN` bytes of `u32 LE` version
//!   and engine, the 16-byte log id and `u64 LE` position, `at_micros`, next
//!   row, history start, placement start, the length of the annotations and
//!   the compressed and plain length of the state, then the annotations in
//!   postcard (see `meta`), then the state in postcard as one zstd frame.
//!   The annotations do not depend on the engine. The raw log is records of
//!   `head: varint` (`payload len << 4 | kind`), for a kind from 15 on 15
//!   in the head and the kind as a byte after it, then `at: varint` and the
//!   payload. `at` is the absolute `at_micros` in a file's first record and
//!   the zigzag delta to the previous record's in every later one.
//! - `history`, `history.idx`, `history.tail`: the rows, placements and
//!   image references, see `history`.
//! - `images/<hash>.webp`: an image as lossless WebP, under the hash of its
//!   pixels.
//!
//! Positions are 20-digit zero-padded decimals. A raw record whose length
//! runs past the end of its file is a torn tail, and so is one that starts
//! with a 0 byte, which only the zeros a power loss leaves produce: readers
//! stop there.
//!
//! Record kinds fall into classes by their number, so a log grows new kinds
//! without breaking older nodes: kinds 1 to 127 are required, and a node
//! that does not know one refuses the log; kinds 128 to 191 are optional
//! kinds of the raw log, which a replica stores and forwards byte for byte
//! and a reader skips; kinds 192 to 255 are optional kinds of the record
//! stream alone, which a replica skips. Kind 0 does not exist.
//!
//! A replay file is written whole, then grows by appends. The history grows
//! by appends too, but for the seals, cuts and rewrites `history`
//! describes. Old replay files, and the images an erased history leaves
//! unused, are removed whole. The record stream between nodes (`replica`)
//! carries all of it.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::cell::{Placement, Row};
use crate::codec::{self, get_varint, put_varint, unzigzag, zigzag};
use crate::error::{Corruption, Result, StoreContext, StoreOp, corrupt, undecodable};
use crate::grid::Line;
use crate::history::{self, History};
use crate::image::ImageHash;
use crate::meta::{self, LogAnnotations};
use crate::store::Store;
use crate::term::{Dimensions, ENGINE_VERSION, State, TerminalInfo};

// Kinds of raw log records.
pub(crate) const OUTPUT: u8 = 1;
pub(crate) const RESIZE: u8 = 2;
pub(crate) const FOCUS: u8 = 3;
pub(crate) const RESOLVED: u8 = 4;
pub(crate) const TERMINAL: u8 = 5;
/// The log's last record: `Recorder::finish` ended it.
pub(crate) const END: u8 = 6;
/// An annotation the host set; optional, so a node that does not know it
/// stores and forwards it.
pub(crate) const ANNOTATION: u8 = 128;
// Kinds the record stream between nodes adds to the raw ones.
pub(crate) const KEYFRAME: u8 = 8;
pub(crate) const BLOCK: u8 = 9;
pub(crate) const TAIL: u8 = 10;
pub(crate) const IMAGE: u8 = 11;
pub(crate) const TRIM: u8 = 12;
pub(crate) const RESET: u8 = 13;
/// The first optional record kind; the kinds before it are required.
const OPTIONAL: u8 = 128;
/// The first optional kind of the record stream alone; those from
/// `OPTIONAL` to it belong to the raw log.
const STREAM_OPTIONAL: u8 = 192;
/// The cursor a page of the record stream continues: a replica at another
/// one refuses the page. Optional, so a node that does not know it skips it.
pub(crate) const FROM: u8 = STREAM_OPTIONAL;
/// The bits of a record head that hold its kind; the payload length is
/// shifted past them.
const KIND_BITS: u32 = 4;
/// The kind bits of a head whose kind follows it as a byte.
const KIND_ESCAPE: u8 = (1 << KIND_BITS) - 1;
/// The longest record header: two varints and a kind byte.
pub(crate) const MAX_HEAD: u64 = 21;
const KEYFRAME_VERSION: u32 = 4;
/// The fixed fields of a keyframe, before its state.
const KEY_HEAD_LEN: u64 = 88;

/// Names one log on every node that holds a copy of it: positions and rows
/// mean the same in every log of one id. The host picks it when it creates
/// the log, for example 16 random bytes, and never reuses it.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct LogId(pub [u8; 16]);

impl std::fmt::Display for LogId {
    /// 32 lowercase hex digits.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// A row that left the screen, with its id and where in the output it froze.
/// New fields may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RowRecord {
    pub id: u64,
    /// Output position after the sequence that froze the row.
    pub position: u64,
    /// When the row froze: it left the screen, or the log ended.
    pub at_micros: u64,
    /// When its text appeared: the `at_micros` of the output that first
    /// wrote a visible cell to its line since the line was blank, new or
    /// scrolled in. A row that never got one has its `at_micros`.
    pub first_at_micros: u64,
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

pub(crate) fn replay_path(position: u64) -> String {
    format!("replay/{position:020}")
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

/// Whether a record kind may be skipped by a node that does not know it.
pub(crate) fn optional(kind: u8) -> bool {
    kind >= OPTIONAL
}

/// Whether a record kind is an optional kind of the raw log: a replica
/// stores it, a reader skips it.
pub(crate) fn raw_optional(kind: u8) -> bool {
    (OPTIONAL..STREAM_OPTIONAL).contains(&kind)
}

/// Appends the head of a record of `kind` with `len` payload bytes: the head
/// varint, and the kind byte when it does not fit the head.
pub(crate) fn put_head(kind: u8, len: usize, out: &mut Vec<u8>) {
    let short = kind.min(KIND_ESCAPE);
    put_varint((len as u64) << KIND_BITS | u64::from(short), out);
    if short == KIND_ESCAPE {
        out.push(kind);
    }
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
    let mut kind = (head & u64::from(KIND_ESCAPE)) as u8;
    if kind == KIND_ESCAPE {
        kind = *bytes.get(k)?;
        k += 1;
    }
    let at = get_varint(bytes, &mut k)?;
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

/// The complete records of a raw log from byte `from` of `path` on, and
/// where they end.
pub(crate) fn read_records(
    store: &impl Store,
    path: &str,
    from: u64,
) -> Result<(Vec<Record>, u64)> {
    let Some(size) = store.size(path).at(StoreOp::Size, path)? else {
        return Ok((Vec::new(), from));
    };
    let bytes = store
        .read_at(path, from, size.saturating_sub(from))
        .at(StoreOp::Read, path)?;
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
            start: from + at,
        });
        prev_at = Some(at_micros);
        at = end;
    }
    Ok((records, from + at))
}

/// What the recorder and reader need of a keyframe besides its state.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyHead {
    /// The `ENGINE_VERSION` of the recorder that took it.
    pub engine: u32,
    pub log: LogId,
    pub position: u64,
    pub at_micros: u64,
    pub next_row: u64,
    /// The first row of the history: ED 3 erased the rows before it.
    pub history_start: u64,
    /// The first placement the history may still show.
    pub placement_start: u64,
}

/// The lengths a keyframe's head names: of its annotations, of its
/// compressed and of its plain state.
#[derive(Clone, Copy, Debug)]
struct KeyLens {
    annotations: u64,
    zstd: u64,
    plain: u64,
}

impl KeyLens {
    /// The keyframe's length, its head included.
    fn total(self, path: &str) -> Result<u64> {
        KEY_HEAD_LEN
            .checked_add(self.annotations)
            .and_then(|n| n.checked_add(self.zstd))
            .ok_or_else(|| corrupt(path, Corruption::Undecodable))
    }
}

/// A keyframe's head and the lengths it names, from its first
/// `KEY_HEAD_LEN` bytes.
fn parse_key_head(path: &str, bytes: &[u8]) -> Result<(KeyHead, KeyLens)> {
    let Some(bytes) = bytes.get(..KEY_HEAD_LEN as usize) else {
        return Err(corrupt(path, Corruption::Undecodable));
    };
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
    let version = u32_at(0);
    if version != KEYFRAME_VERSION {
        return Err(corrupt(path, Corruption::UnknownVersion { found: version }));
    }
    let head = KeyHead {
        engine: u32_at(4),
        log: LogId(bytes[8..24].try_into().expect("16 bytes")),
        position: u64_at(bytes, 24),
        at_micros: u64_at(bytes, 32),
        next_row: u64_at(bytes, 40),
        history_start: u64_at(bytes, 48),
        placement_start: u64_at(bytes, 56),
    };
    let lens = KeyLens {
        annotations: u64_at(bytes, 64),
        zstd: u64_at(bytes, 72),
        plain: u64_at(bytes, 80),
    };
    Ok((head, lens))
}

/// `head` unless it names another position than its object.
fn at_position(path: &str, head: KeyHead, position: u64) -> Result<KeyHead> {
    if head.position != position {
        return Err(corrupt(path, Corruption::Inconsistent));
    }
    Ok(head)
}

/// Appends a keyframe to `out`; `plain` and `zstd` are scratch.
pub(crate) fn encode_keyframe(
    out: &mut Vec<u8>,
    head: &KeyHead,
    state: &State,
    annotations: &LogAnnotations,
    plain: &mut Vec<u8>,
    zstd: &mut Vec<u8>,
) {
    plain.clear();
    *plain = postcard::to_extend(state, std::mem::take(plain))
        .expect("postcard serializes every state into a vector");
    history::compress(plain, zstd);
    let start = out.len();
    out.extend_from_slice(&KEYFRAME_VERSION.to_le_bytes());
    out.extend_from_slice(&ENGINE_VERSION.to_le_bytes());
    out.extend_from_slice(&head.log.0);
    for v in [
        head.position,
        head.at_micros,
        head.next_row,
        head.history_start,
        head.placement_start,
        0,
        zstd.len() as u64,
        plain.len() as u64,
    ] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let at = out.len();
    meta::encode_annotations(annotations, out);
    let len = (out.len() - at) as u64;
    out[start + 64..start + 72].copy_from_slice(&len.to_le_bytes());
    out.extend_from_slice(zstd);
}

/// A keyframe as decoded.
pub(crate) struct Keyframe {
    pub head: KeyHead,
    pub state: State,
    pub annotations: LogAnnotations,
    /// Its stored length: where its raw log starts.
    pub len: u64,
}

/// The keyframe at the start of `bytes`, its state decoded whatever engine
/// took it; `path` names them in errors.
pub(crate) fn decode_keyframe(path: &str, bytes: &[u8]) -> Result<Keyframe> {
    let (head, lens) = parse_key_head(path, bytes)?;
    let len = lens.total(path)?;
    let annotations = annotations_in(path, bytes, lens)?;
    let zstd = usize::try_from(len)
        .ok()
        .and_then(|end| bytes.get((KEY_HEAD_LEN + lens.annotations) as usize..end))
        .ok_or_else(|| corrupt(path, Corruption::Undecodable))?;
    let plain = history::decompress(path, zstd, lens.plain)?;
    let state: State = postcard::from_bytes(&plain).map_err(|e| undecodable(path, e))?;
    if !state.fits() {
        return Err(corrupt(path, Corruption::Undecodable));
    }
    Ok(Keyframe {
        head,
        state,
        annotations,
        len,
    })
}

/// The head, annotations and length of the keyframe at the start of
/// `bytes`, without its state: what a node of any engine reads of it.
pub(crate) fn decode_key_meta(path: &str, bytes: &[u8]) -> Result<(KeyHead, LogAnnotations, u64)> {
    let (head, lens) = parse_key_head(path, bytes)?;
    let len = lens.total(path)?;
    if (bytes.len() as u64) < len {
        return Err(corrupt(path, Corruption::Undecodable));
    }
    Ok((head, annotations_in(path, bytes, lens)?, len))
}

/// The annotations of a keyframe whose head and annotations start `bytes`.
fn annotations_in(path: &str, bytes: &[u8], lens: KeyLens) -> Result<LogAnnotations> {
    let bytes = usize::try_from(lens.annotations)
        .ok()
        .and_then(|n| bytes.get(KEY_HEAD_LEN as usize..KEY_HEAD_LEN as usize + n))
        .ok_or_else(|| corrupt(path, Corruption::Undecodable))?;
    meta::decode_annotations(bytes, path)
}

/// The head of keyframe `position` and where its raw log starts.
pub(crate) fn read_key_head(store: &impl Store, position: u64) -> Result<(KeyHead, u64)> {
    let path = replay_path(position);
    let bytes = store
        .read_at(&path, 0, KEY_HEAD_LEN)
        .at(StoreOp::Read, &path)?;
    let (head, lens) = parse_key_head(&path, &bytes)?;
    Ok((at_position(&path, head, position)?, lens.total(&path)?))
}

/// The annotations keyframe `position` carries, without its state, and
/// where its raw log starts.
pub(crate) fn read_key_annotations(
    store: &impl Store,
    position: u64,
) -> Result<(LogAnnotations, u64)> {
    let path = replay_path(position);
    let head = store
        .read_at(&path, 0, KEY_HEAD_LEN)
        .at(StoreOp::Read, &path)?;
    let (_, lens) = parse_key_head(&path, &head)?;
    let bytes = store
        .read_at(&path, 0, KEY_HEAD_LEN.saturating_add(lens.annotations))
        .at(StoreOp::Read, &path)?;
    Ok((annotations_in(&path, &bytes, lens)?, lens.total(&path)?))
}

/// A keyframe's stored bytes, without the raw log after it.
pub(crate) fn read_keyframe_bytes(store: &impl Store, position: u64) -> Result<Vec<u8>> {
    let (_, len) = read_key_head(store, position)?;
    let path = replay_path(position);
    let bytes = store.read_at(&path, 0, len).at(StoreOp::Read, &path)?;
    if bytes.len() as u64 != len {
        return Err(corrupt(&path, Corruption::Inconsistent));
    }
    Ok(bytes)
}

/// Keyframe `position`.
pub(crate) fn read_keyframe(store: &impl Store, position: u64) -> Result<Keyframe> {
    let path = replay_path(position);
    let mut key = decode_keyframe(&path, &read_keyframe_bytes(store, position)?)?;
    key.head = at_position(&path, key.head, position)?;
    Ok(key)
}

/// Encodes row bodies straight from screen lines, byte for byte what
/// `codec::put_row` gives for `line.to_row()`, reusing its buffers.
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

pub(crate) fn image_path(hash: &ImageHash) -> String {
    format!("images/{hash}.webp")
}

/// Stores an image unless `stored`, the images the store holds, has it.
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
    stored.insert(*hash);
    Ok(())
}

/// The hash a 64-digit hex name spells.
fn parse_hash(hex: &str) -> Option<ImageHash> {
    if hex.len() != 64 {
        return None;
    }
    let mut hash = [0; 32];
    for (k, b) in hash.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * k..2 * k + 2)?, 16).ok()?;
    }
    Some(ImageHash(hash))
}

/// The images the store holds.
pub(crate) fn stored_images(store: &impl Store) -> Result<HashSet<ImageHash>> {
    Ok(store
        .list("images")
        .at(StoreOp::List, "images")?
        .iter()
        .filter_map(|name| parse_hash(name.strip_suffix(".webp")?))
        .collect())
}

/// Removes every stored image outside `keep`, from the store and from
/// `stored`.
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

/// Removes the images only the blocks a release dropped referred to: not
/// those the kept blocks or the tail refer to, nor those `state` shows or
/// its programs may place by id. `stored` is the recorder's account of the
/// images the store holds. Returns the images it removed.
pub(crate) fn remove_released_images(
    store: &impl Store,
    stored: &mut HashSet<ImageHash>,
    released: &history::Released,
    state: &State,
) -> Result<BTreeSet<ImageHash>> {
    let images = &state.images;
    let shown = |hash: &ImageHash| {
        images.placed.values().any(|p| p.public.image == *hash)
            || images.by_kitty_id.values().any(|k| k.hash == *hash)
    };
    let mut removed = BTreeSet::new();
    for hash in released.dropped.difference(&released.kept) {
        if shown(hash) {
            continue;
        }
        let path = image_path(hash);
        if store.size(&path).at(StoreOp::Size, &path)?.is_some() {
            store.remove(&path).at(StoreOp::Remove, &path)?;
        }
        stored.remove(hash);
        removed.insert(*hash);
    }
    Ok(removed)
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
/// knows from it, the others from the history, images from the store,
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
    if !stored.is_empty() {
        let history = History::load(store)?;
        // Consecutive ids are read at once.
        let mut k = 0;
        while k < stored.len() {
            let start = stored[k];
            let mut end = start + 1;
            while k + 1 < stored.len() && stored[k + 1] == end {
                k += 1;
                end += 1;
            }
            k += 1;
            for r in history.placements(store, start..end)? {
                placements.insert(r.placement.id, r.placement);
            }
        }
    }
    if placements.len() != ids.len() {
        return Err(corrupt(history::HISTORY, Corruption::Inconsistent));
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

/// Marks the keyframe at the start of `bytes` as another engine version's,
/// and with `garble` makes its state undecodable, as a state of another
/// shape would be.
#[cfg(test)]
pub(crate) fn mark_other_engine(bytes: &mut [u8], garble: bool) {
    bytes[4..8].copy_from_slice(&(ENGINE_VERSION + 1).to_le_bytes());
    if garble {
        let state = (KEY_HEAD_LEN + u64_at(bytes, 64)) as usize;
        bytes[state..state + 4].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Corruption, Error};
    use crate::store::MemStore;

    #[test]
    fn a_zero_filled_tail_is_a_torn_tail() {
        let store = MemStore::default();
        let path = replay_path(0);
        let mut bytes = vec![7; 5];
        record(OUTPUT, 1, None, b"ab", &mut bytes);
        record(OUTPUT, 2, Some(1), b"cd", &mut bytes);
        store.append(&path, &bytes).unwrap();
        let complete = store.size(&path).unwrap().unwrap();
        store.append(&path, &[0; 64]).unwrap();
        let (records, len) = read_records(&store, &path, 5).unwrap();
        let payloads: Vec<&[u8]> = records.iter().map(|r| &r.payload[..]).collect();
        assert_eq!(payloads, [b"ab", b"cd"]);
        assert_eq!(records[0].start, 5);
        assert_eq!(len, complete);
    }

    fn head(position: u64) -> KeyHead {
        KeyHead {
            engine: ENGINE_VERSION,
            log: LogId([3; 16]),
            position,
            at_micros: 1,
            next_row: 2,
            history_start: 1,
            placement_start: 0,
        }
    }

    #[test]
    fn a_keyframe_reads_back_before_its_raw_log() {
        let store = MemStore::default();
        let mut state = State::new(Dimensions { cols: 10, rows: 5 });
        state.window_title = "t".repeat(4_000);
        let mut meta = crate::meta::Meta::default();
        meta.set(3, "command", "make test");
        let annotations = meta.annotations;
        let mut bytes = Vec::new();
        encode_keyframe(
            &mut bytes,
            &head(9),
            &state,
            &annotations,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert!(
            bytes.len() < 1_000,
            "{} bytes: the state is compressed",
            bytes.len()
        );
        let len = bytes.len() as u64;
        record(OUTPUT, 1, None, b"ab", &mut bytes);
        store.put(&replay_path(9), &bytes).unwrap();
        let key = read_keyframe(&store, 9).unwrap();
        let raw = key.len;
        assert_eq!(
            (key.head.next_row, key.head.history_start, raw),
            (2, 1, len)
        );
        assert_eq!(key.state, state);
        assert_eq!(key.annotations, annotations);
        assert_eq!(read_key_annotations(&store, 9).unwrap(), (annotations, len));
        let (records, _) = read_records(&store, &replay_path(9), raw).unwrap();
        assert_eq!(records[0].payload, b"ab");
    }

    #[test]
    fn a_keyframe_that_does_not_fit_its_dimensions_is_corrupt() {
        let store = MemStore::default();
        let mut state = State::new(Dimensions { cols: 10, rows: 5 });
        state.alternate.lines[3].cells.pop();
        let mut bytes = Vec::new();
        encode_keyframe(
            &mut bytes,
            &head(0),
            &state,
            &LogAnnotations::new(),
            &mut Vec::new(),
            &mut Vec::new(),
        );
        store.put(&replay_path(0), &bytes).unwrap();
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
        let mut bytes = Vec::new();
        let state = State::new(Dimensions { cols: 10, rows: 5 });
        encode_keyframe(
            &mut bytes,
            &head(0),
            &state,
            &LogAnnotations::new(),
            &mut Vec::new(),
            &mut Vec::new(),
        );
        bytes[0] = 9;
        store.put(&replay_path(0), &bytes).unwrap();
        assert!(matches!(
            read_key_head(&store, 0),
            Err(Error::Corrupt {
                kind: Corruption::UnknownVersion { found: 9 },
                ..
            })
        ));
        bytes[0] = KEYFRAME_VERSION as u8;
        // Not a zstd frame.
        bytes[KEY_HEAD_LEN as usize..KEY_HEAD_LEN as usize + 4].fill(0);
        store.put(&replay_path(0), &bytes).unwrap();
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
            let row = line.to_row();
            codec::put_row(
                row.kind,
                row.wrapped,
                row.runs.iter().map(|r| (r.text.as_str(), &r.attrs)),
                &row.annotations,
                &row.images,
                &mut b,
            );
            assert_eq!(a, b, "{row:?}");
            let mut at = 0;
            assert_eq!(codec::get_row(&b, &mut at), Some(row));
            assert_eq!(at, b.len());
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
