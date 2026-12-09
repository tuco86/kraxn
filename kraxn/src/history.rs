//! The history: rows, placements and image references in one stream of
//! records, in the order the engine produced them, sealed into
//! zstd-compressed blocks.
//!
//! - `history`: a header (`kraxn-h` and a 0 byte, format version `u32 LE`,
//!   the 16-byte log id, then as `u64 LE` the base, where the first stored
//!   block starts and the origin), then the sealed blocks.
//! - `history.idx`: the base, then per block its offset in `history`, first
//!   row, first placement and `at_micros`, all `u64 LE`. It is derived: a
//!   reader completes it from the block headers when it lags, and opening
//!   writes it anew when it differs.
//! - `history.tail`: the open block: the base and its start, then its
//!   records, uncompressed.
//!
//! A start is the first row and placement and the `at_micros` and position
//! the first record's deltas count from. A record is `len: varint` (of what
//! follows), `kind: u8`, and by kind:
//!
//! - row (1): the zigzag delta of its `at_micros` to the row or placement
//!   before it, the zigzag delta of its `first_at` (when output first wrote
//!   to its line) to its own `at_micros`, the delta of its output position
//!   to the row before it, and the row as `codec` writes it.
//! - placement (2): the `at_micros` delta and the placement in postcard.
//! - image (3): the 32-byte hash of an image the store got, before the
//!   placements that show it.
//!
//! Row and placement ids count up from the start. A record of length 0, or
//! one its object ends inside, is a torn tail. Kinds from 128 on are
//! optional: a reader that does not know one skips it, and a replica copies
//! it with its block or tail. Kinds below are required.
//!
//! A block is `0xb1`, then as varints its start, the `at_micros` and
//! position that follow it, its rows and placements, its content length and
//! its compressed length, then the content as one zstd frame: the tail it
//! sealed, byte for byte. A tail is sealed once it holds the block size.
//!
//! The base names the history's generation. ED 3 rewrites the history with
//! the records it keeps under a new, larger base, and the offsets of one
//! generation mean nothing in another.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::Read;
use std::ops::{ControlFlow, Range};

use structured_zstd::decoding::{FrameDecoder, StreamingDecoder};
use structured_zstd::encoding::{CompressionLevel, FrameCompressor};

use crate::cell::Placement;
use crate::codec::{self, get_varint, put_varint, unzigzag, zigzag};
use crate::error::{Corruption, Error, Result, StoreContext, StoreOp, corrupt, undecodable};
use crate::image::ImageHash;
use crate::log::{LogId, PlacementRecord, RowRecord};
use crate::store::Store;

pub(crate) const HISTORY: &str = "history";
pub(crate) const INDEX: &str = "history.idx";
pub(crate) const TAIL: &str = "history.tail";

const MAGIC: &[u8; 8] = b"kraxn-h\0";
const VERSION: u32 = 4;
/// Magic, version, log id, base, where the blocks start and origin.
pub(crate) const HEAD_LEN: u64 = 8 + 4 + 16 + 8 + 8 + 32;
/// Base and start.
pub(crate) const TAIL_HEAD_LEN: u64 = 8 + 32;
const ENTRY_LEN: usize = 32;
const BLOCK_TAG: u8 = 0xb1;
/// The longest block header: its tag and ten varints.
const MAX_BLOCK_HEAD: u64 = 1 + 10 * 10;
/// The block size unless the recorder's options name another.
pub(crate) const BLOCK_BYTES: usize = 32 << 10;
/// The most content a block header may claim, against a corrupt length.
const MAX_CONTENT: u64 = 1 << 30;

const ROW: u8 = 1;
const PLACEMENT: u8 = 2;
const IMAGE: u8 = 3;
/// Kinds from here on are optional: a reader that does not know one skips
/// it.
const OPTIONAL: u8 = 128;

thread_local! {
    /// A compressor per thread: it keeps its tables from frame to frame, and
    /// it is not `Send`.
    static COMPRESSOR: RefCell<FrameCompressor> =
        RefCell::new(FrameCompressor::new(CompressionLevel::Default));
}

/// Replaces `out` with `input` as one zstd frame.
pub(crate) fn compress(input: &[u8], out: &mut Vec<u8>) {
    COMPRESSOR.with_borrow_mut(|c| c.compress_independent_frame_into(input, out));
}

/// Content up to this length is decoded straight into a buffer of that
/// size; longer content grows its buffer as it decodes, so a header that
/// lies about its length allocates no more than its frame holds.
const DIRECT_DECODE: u64 = 1 << 20;

/// The `len` bytes the zstd frame `zstd` holds; `path` names it in errors.
pub(crate) fn decompress(path: &str, zstd: &[u8], len: u64) -> Result<Vec<u8>> {
    if len > MAX_CONTENT {
        return Err(corrupt(path, Corruption::Undecodable));
    }
    let mut out = Vec::new();
    if len <= DIRECT_DECODE {
        out.reserve_exact(len as usize);
        FrameDecoder::new()
            .decode_all_to_vec(zstd, &mut out)
            .map_err(|e| undecodable(path, e))?;
    } else {
        StreamingDecoder::new(zstd)
            .take(len + 1)
            .read_to_end(&mut out)
            .map_err(|e| undecodable(path, e))?;
    }
    if out.len() as u64 != len {
        return Err(corrupt(path, Corruption::Inconsistent));
    }
    Ok(out)
}

fn u64_le(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// Where a block or the tail starts: its first row and placement, and the
/// `at_micros` and position its first record's deltas count from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Start {
    pub row: u64,
    pub placement: u64,
    pub at_micros: u64,
    pub position: u64,
}

impl Start {
    fn to_le(self) -> [u8; 32] {
        let mut out = [0; 32];
        for (k, v) in [self.row, self.placement, self.at_micros, self.position]
            .into_iter()
            .enumerate()
        {
            out[8 * k..8 * k + 8].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn from_le(bytes: &[u8]) -> Start {
        Start {
            row: u64_le(bytes, 0),
            placement: u64_le(bytes, 8),
            at_micros: u64_le(bytes, 16),
            position: u64_le(bytes, 24),
        }
    }

    /// Whether no record of `self` lies past row `rows` and placement
    /// `placements`.
    fn within(self, rows: u64, placements: u64) -> bool {
        self.row <= rows && self.placement <= placements
    }
}

/// What a history header names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub log: LogId,
    /// The generation.
    pub base: u64,
    /// Where the first stored block starts, in offsets of the history as it
    /// was written: `HEAD_LEN` unless a release dropped the blocks before
    /// it. Offsets stay what they were, so cursors and the index stay valid.
    pub blocks_at: u64,
    /// The start of the first stored block or, without blocks, of the tail.
    pub origin: Start,
}

impl Head {
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEAD_LEN as usize);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.log.0);
        out.extend_from_slice(&self.base.to_le_bytes());
        out.extend_from_slice(&self.blocks_at.to_le_bytes());
        out.extend_from_slice(&self.origin.to_le());
        out
    }

    fn parse(bytes: &[u8]) -> Result<Head> {
        if bytes.len() < HEAD_LEN as usize || &bytes[..8] != MAGIC {
            return Err(corrupt(HISTORY, Corruption::Undecodable));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
        if version != VERSION {
            return Err(corrupt(
                HISTORY,
                Corruption::UnknownVersion { found: version },
            ));
        }
        let head = Head {
            log: LogId(bytes[12..28].try_into().expect("16 bytes")),
            base: u64_le(bytes, 28),
            blocks_at: u64_le(bytes, 36),
            origin: Start::from_le(&bytes[44..76]),
        };
        // Offsets and ids far past any real log would overflow later sums.
        let huge = |n: u64| n > i64::MAX as u64;
        if head.blocks_at < HEAD_LEN
            || [
                head.base,
                head.blocks_at,
                head.origin.row,
                head.origin.placement,
            ]
            .into_iter()
            .any(huge)
        {
            return Err(corrupt(HISTORY, Corruption::Undecodable));
        }
        Ok(head)
    }

    /// Where offset `at` of the history lies in the `history` object.
    fn stored(&self, at: u64) -> u64 {
        at - self.blocks_at + HEAD_LEN
    }

    /// The offset of the history that the end of a `history` object of
    /// `size` bytes stands for.
    fn end(&self, size: u64) -> u64 {
        size.max(HEAD_LEN) - HEAD_LEN + self.blocks_at
    }
}

fn tail_head(base: u64, start: Start) -> [u8; TAIL_HEAD_LEN as usize] {
    let mut out = [0; TAIL_HEAD_LEN as usize];
    out[..8].copy_from_slice(&base.to_le_bytes());
    out[8..].copy_from_slice(&start.to_le());
    out
}

/// A sealed block as its header describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    /// Where it starts in `history`, and its length with its header.
    pub offset: u64,
    pub len: u64,
    pub start: Start,
    /// What follows its records.
    pub end: Start,
    content_len: u64,
    head_len: u64,
}

fn put_block_head(start: Start, end: Start, content_len: usize, zlen: usize, out: &mut Vec<u8>) {
    out.push(BLOCK_TAG);
    for v in [
        start.row,
        start.placement,
        start.at_micros,
        start.position,
        end.at_micros,
        end.position,
        end.row - start.row,
        end.placement - start.placement,
        content_len as u64,
        zlen as u64,
    ] {
        put_varint(v, out);
    }
}

/// The block whose header `bytes` start with, at `offset`; `None` when they
/// hold no complete header, as at a torn tail.
fn parse_block_head(bytes: &[u8], offset: u64) -> Result<Option<Block>> {
    match bytes.first() {
        None | Some(0) => return Ok(None),
        Some(&BLOCK_TAG) => {}
        Some(_) => return Err(corrupt(HISTORY, Corruption::Undecodable)),
    }
    let mut k = 1;
    let mut v = [0u64; 10];
    for x in &mut v {
        let Some(n) = get_varint(bytes, &mut k) else {
            return Ok(None);
        };
        *x = n;
    }
    let [
        row,
        placement,
        at,
        position,
        end_at,
        end_position,
        rows,
        placements,
        content_len,
        zlen,
    ] = v;
    let bad = || corrupt(HISTORY, Corruption::Undecodable);
    if content_len > MAX_CONTENT {
        return Err(bad());
    }
    Ok(Some(Block {
        offset,
        len: (k as u64).checked_add(zlen).ok_or_else(bad)?,
        start: Start {
            row,
            placement,
            at_micros: at,
            position,
        },
        end: Start {
            row: row.checked_add(rows).ok_or_else(bad)?,
            placement: placement.checked_add(placements).ok_or_else(bad)?,
            at_micros: end_at,
            position: end_position,
        },
        content_len,
        head_len: k as u64,
    }))
}

/// The block `bytes` hold whole, at `offset`, and its content.
fn decode_block(bytes: &[u8], offset: u64) -> Result<(Block, Vec<u8>)> {
    let block = parse_block_head(bytes, offset)?
        .filter(|b| b.len == bytes.len() as u64)
        .ok_or_else(|| corrupt(HISTORY, Corruption::Inconsistent))?;
    let content = decompress(
        HISTORY,
        &bytes[block.head_len as usize..],
        block.content_len,
    )?;
    Ok((block, content))
}

/// An index entry: where a block starts and what it starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub offset: u64,
    pub row: u64,
    pub placement: u64,
    pub at_micros: u64,
}

impl Entry {
    fn of(block: &Block) -> Entry {
        Entry {
            offset: block.offset,
            row: block.start.row,
            placement: block.start.placement,
            at_micros: block.start.at_micros,
        }
    }

    fn to_le(self) -> [u8; ENTRY_LEN] {
        let mut out = [0; ENTRY_LEN];
        for (k, v) in [self.offset, self.row, self.placement, self.at_micros]
            .into_iter()
            .enumerate()
        {
            out[8 * k..8 * k + 8].copy_from_slice(&v.to_le_bytes());
        }
        out
    }
}

fn index_bytes(base: u64, entries: &[Entry]) -> Vec<u8> {
    let mut out = base.to_le_bytes().to_vec();
    for e in entries {
        out.extend_from_slice(&e.to_le());
    }
    out
}

/// A record as stored, its body undecoded.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Rec<'a> {
    Row {
        id: u64,
        at_micros: u64,
        /// When output first wrote to the row's line.
        first_at: u64,
        position: u64,
        body: &'a [u8],
    },
    Placement {
        id: u64,
        at_micros: u64,
        body: &'a [u8],
    },
    Image(ImageHash),
}

impl Rec<'_> {
    /// Whether the record lies before row `rows` and placement `placements`;
    /// an image reference lies wherever it is.
    fn before(&self, rows: u64, placements: u64) -> bool {
        match *self {
            Rec::Row { id, .. } => id < rows,
            Rec::Placement { id, .. } => id < placements,
            Rec::Image(_) => true,
        }
    }
}

/// The records of a block's content or the tail, from their start.
pub(crate) struct Records<'a> {
    path: &'static str,
    bytes: &'a [u8],
    at: usize,
    next: Start,
}

impl<'a> Records<'a> {
    pub fn new(path: &'static str, start: Start, bytes: &'a [u8]) -> Records<'a> {
        Records {
            path,
            bytes,
            at: 0,
            next: start,
        }
    }

    /// The next complete record; `None` at the end or at a torn tail.
    pub fn next_rec(&mut self) -> Result<Option<Rec<'a>>> {
        let bytes = self.bytes;
        let (mut k, end, kind) = loop {
            let mut k = self.at;
            let Some(len) = get_varint(bytes, &mut k) else {
                return Ok(None);
            };
            let Some(end) = usize::try_from(len)
                .ok()
                .filter(|&n| n > 0)
                .and_then(|n| k.checked_add(n))
                .filter(|&end| end <= bytes.len())
            else {
                return Ok(None);
            };
            let kind = bytes[k];
            if kind < OPTIONAL {
                break (k + 1, end, kind);
            }
            self.at = end;
        };
        let record = &bytes[..end];
        let bad = || corrupt(self.path, Corruption::Undecodable);
        if kind == IMAGE {
            let hash = record[k..].try_into().map_err(|_| bad())?;
            self.at = end;
            return Ok(Some(Rec::Image(ImageHash(hash))));
        }
        let delta = get_varint(record, &mut k).ok_or_else(bad)?;
        let at_micros = self.next.at_micros.wrapping_add(unzigzag(delta) as u64);
        let rec = match kind {
            ROW => {
                let delta = get_varint(record, &mut k).ok_or_else(bad)?;
                let first_at = at_micros.wrapping_add(unzigzag(delta) as u64);
                let delta = get_varint(record, &mut k).ok_or_else(bad)?;
                let position = self.next.position.wrapping_add(delta);
                let id = self.next.row;
                self.next.row = id.checked_add(1).ok_or_else(bad)?;
                self.next.position = position;
                Rec::Row {
                    id,
                    at_micros,
                    first_at,
                    position,
                    body: &record[k..],
                }
            }
            PLACEMENT => {
                let id = self.next.placement;
                self.next.placement = id.checked_add(1).ok_or_else(bad)?;
                Rec::Placement {
                    id,
                    at_micros,
                    body: &record[k..],
                }
            }
            _ => return Err(corrupt(self.path, Corruption::UnknownKind { kind })),
        };
        self.next.at_micros = at_micros;
        self.at = end;
        Ok(Some(rec))
    }

    /// How many bytes the records read so far take.
    pub fn consumed(&self) -> usize {
        self.at
    }

    /// What follows the records read so far.
    pub fn next_start(&self) -> Start {
        self.next
    }
}

pub(crate) fn decode_row(path: &str, rec: Rec<'_>) -> Result<Option<RowRecord>> {
    let Rec::Row {
        id,
        at_micros,
        first_at,
        position,
        body,
    } = rec
    else {
        return Ok(None);
    };
    let mut k = 0;
    let row = codec::get_row(body, &mut k)
        .filter(|_| k == body.len())
        .ok_or_else(|| corrupt(path, Corruption::Undecodable))?;
    Ok(Some(RowRecord {
        id,
        position,
        at_micros,
        first_at_micros: first_at,
        row,
    }))
}

pub(crate) fn decode_placement(path: &str, rec: Rec<'_>) -> Result<Option<PlacementRecord>> {
    let Rec::Placement {
        id,
        at_micros,
        body,
    } = rec
    else {
        return Ok(None);
    };
    let placement: Placement = postcard::from_bytes(body).map_err(|e| undecodable(path, e))?;
    if placement.id != id {
        return Err(corrupt(path, Corruption::Inconsistent));
    }
    Ok(Some(PlacementRecord {
        at_micros,
        placement,
    }))
}

/// Appends a row or placement record to `out`; `prev` holds what the record
/// before it left and moves past it. `head` is scratch.
fn put_record(out: &mut Vec<u8>, head: &mut Vec<u8>, prev: &mut Start, rec: Rec<'_>) {
    head.clear();
    let body = match rec {
        Rec::Row {
            at_micros,
            first_at,
            position,
            body,
            ..
        } => {
            head.push(ROW);
            put_varint(zigzag(at_micros.wrapping_sub(prev.at_micros) as i64), head);
            put_varint(zigzag(first_at.wrapping_sub(at_micros) as i64), head);
            put_varint(position.wrapping_sub(prev.position), head);
            prev.position = position;
            prev.row += 1;
            prev.at_micros = at_micros;
            body
        }
        Rec::Placement {
            at_micros, body, ..
        } => {
            head.push(PLACEMENT);
            put_varint(zigzag(at_micros.wrapping_sub(prev.at_micros) as i64), head);
            prev.placement += 1;
            prev.at_micros = at_micros;
            body
        }
        Rec::Image(hash) => {
            head.push(IMAGE);
            head.extend_from_slice(&hash.0);
            &[]
        }
    };
    put_varint((head.len() + body.len()) as u64, out);
    out.extend_from_slice(head);
    out.extend_from_slice(body);
}

/// Adds the image references in `records`, from a block or tail starting
/// at `start`, from byte `skip` on, to `out`.
pub(crate) fn images_in(
    path: &'static str,
    start: Start,
    records: &[u8],
    skip: usize,
    out: &mut Vec<ImageHash>,
) -> Result<()> {
    let mut parsed = Records::new(path, start, records);
    loop {
        let at = parsed.consumed();
        let Some(rec) = parsed.next_rec()? else {
            return Ok(());
        };
        if let Rec::Image(hash) = rec
            && at >= skip
        {
            out.push(hash);
        }
    }
}

/// The records of `content` before the first one at or past row `rows` or
/// placement `placements`: their length and what follows them. The image
/// references after them go to `dropped`.
fn cut_at(
    path: &'static str,
    start: Start,
    content: &[u8],
    rows: u64,
    placements: u64,
    dropped: &mut Vec<ImageHash>,
) -> Result<(usize, Start)> {
    let mut records = Records::new(path, start, content);
    let (mut len, mut end, mut cut) = (0, start, false);
    while let Some(rec) = records.next_rec()? {
        cut |= !rec.before(rows, placements);
        match rec {
            Rec::Image(hash) if cut => dropped.push(hash),
            _ if cut => {}
            _ => (len, end) = (records.consumed(), records.next_start()),
        }
    }
    Ok((len, end))
}

fn read_all(store: &impl Store, path: &str) -> Result<Vec<u8>> {
    let Some(size) = store.size(path).at(StoreOp::Size, path)? else {
        return Ok(Vec::new());
    };
    store.read_at(path, 0, size).at(StoreOp::Read, path)
}

/// The header of the block at offset `at` of a history whose blocks end at
/// offset `end`; `None` for a torn block.
fn read_block_head(store: &impl Store, head: &Head, at: u64, end: u64) -> Result<Option<Block>> {
    if at >= end || at < head.blocks_at {
        return Ok(None);
    }
    let bytes = store
        .read_at(HISTORY, head.stored(at), MAX_BLOCK_HEAD.min(end - at))
        .at(StoreOp::Read, HISTORY)?;
    Ok(parse_block_head(&bytes, at)?.filter(|b| at + b.len <= end))
}

/// What a reader sees of a history: its blocks by their index entries and
/// the tail's complete records.
#[derive(Debug)]
pub(crate) struct History {
    /// The header, which a replica starts the same generation with.
    pub head: Vec<u8>,
    pub log: LogId,
    pub base: u64,
    /// Where the first stored block starts: a release dropped the ones
    /// before.
    pub blocks_at: u64,
    /// The start of the first block or, without blocks, of the tail.
    pub origin: Start,
    pub entries: Vec<Entry>,
    /// The end of the sealed blocks in `history`, and what follows them.
    pub sealed: u64,
    pub sealed_end: Start,
    /// The tail as stored, its header and complete records; empty while it
    /// is stale, after a seal or rewrite another process is in.
    pub tail: Vec<u8>,
    /// What follows the tail's records.
    pub end: Start,
}

impl History {
    /// Reads the history as it stands. A seal or rewrite the recorder does
    /// meanwhile leaves the tail stale, never the blocks short.
    pub fn load(store: &impl Store) -> Result<History> {
        let tail = read_all(store, TAIL)?;
        let mut history = History::load_sealed(store)?;
        history.attach(tail)?;
        Ok(history)
    }

    /// The header and blocks, the index completed from the block headers
    /// past its last entry that names a block; the tail left empty.
    fn load_sealed(store: &impl Store) -> Result<History> {
        let size = store
            .size(HISTORY)
            .at(StoreOp::Size, HISTORY)?
            .ok_or(Error::Missing)?;
        let head = store
            .read_at(HISTORY, 0, HEAD_LEN.min(size))
            .at(StoreOp::Read, HISTORY)?;
        let parsed = Head::parse(&head)?;
        let (log, base, origin, blocks_at) =
            (parsed.log, parsed.base, parsed.origin, parsed.blocks_at);
        let size = parsed.end(size);
        let mut entries = Vec::new();
        let index = read_all(store, INDEX)?;
        if index.len() >= 8 && u64_le(&index, 0) == base {
            for e in index[8..].as_chunks::<ENTRY_LEN>().0 {
                let offset = u64_le(e, 0);
                // Entries of blocks a release dropped.
                if offset < blocks_at {
                    continue;
                }
                entries.push(Entry {
                    offset,
                    row: u64_le(e, 8),
                    placement: u64_le(e, 16),
                    at_micros: u64_le(e, 24),
                });
            }
        }
        let (mut at, mut end) = (blocks_at, origin);
        // Entries of blocks a cut removed, or past what `size` covers.
        while let Some(&last) = entries.last() {
            match read_block_head(store, &parsed, last.offset, size)? {
                Some(b) if Entry::of(&b) == last => {
                    (at, end) = (b.offset + b.len, b.end);
                    break;
                }
                _ => {
                    entries.pop();
                }
            }
        }
        while let Some(b) = read_block_head(store, &parsed, at, size)? {
            entries.push(Entry::of(&b));
            (at, end) = (b.offset + b.len, b.end);
        }
        Ok(History {
            head,
            log,
            base,
            blocks_at,
            origin,
            entries,
            sealed: at,
            sealed_end: end,
            tail: Vec::new(),
            end,
        })
    }

    /// Takes the tail's complete records when it continues the blocks.
    fn attach(&mut self, mut tail: Vec<u8>) -> Result<()> {
        if tail.len() < TAIL_HEAD_LEN as usize
            || u64_le(&tail, 0) != self.base
            || Start::from_le(&tail[8..40]) != self.sealed_end
        {
            return Ok(());
        }
        let mut records = Records::new(TAIL, self.sealed_end, &tail[TAIL_HEAD_LEN as usize..]);
        while records.next_rec()?.is_some() {}
        self.end = records.next_start();
        tail.truncate(TAIL_HEAD_LEN as usize + records.consumed());
        self.tail = tail;
        Ok(())
    }

    pub fn row_count(&self) -> u64 {
        self.end.row
    }

    pub fn placement_count(&self) -> u64 {
        self.end.placement
    }

    /// What the header names.
    pub fn head(&self) -> Head {
        Head {
            log: self.log,
            base: self.base,
            blocks_at: self.blocks_at,
            origin: self.origin,
        }
    }

    /// The images the blocks from `k` on and the tail refer to, by a
    /// reference or a placement.
    pub fn images_from(&self, store: &impl Store, k: usize) -> Result<BTreeSet<ImageHash>> {
        let mut images = BTreeSet::new();
        for k in k..self.entries.len() {
            let (block, content) = self.block_content(store, k)?;
            images_of(HISTORY, block.start, &content, &mut images)?;
        }
        images_of(TAIL, self.sealed_end, self.tail_records(), &mut images)?;
        Ok(images)
    }

    /// The byte range of block `k` in `history`.
    pub fn block_range(&self, k: usize) -> Range<u64> {
        let end = self.entries.get(k + 1).map_or(self.sealed, |e| e.offset);
        self.entries[k].offset..end
    }

    /// Block `k` as stored.
    pub fn block_bytes(&self, store: &impl Store, k: usize) -> Result<Vec<u8>> {
        let range = self.block_range(k);
        let at = range.start - self.blocks_at + HEAD_LEN;
        store
            .read_at(HISTORY, at, range.end - range.start)
            .at(StoreOp::Read, HISTORY)
    }

    /// Block `k` and its content.
    pub fn block_content(&self, store: &impl Store, k: usize) -> Result<(Block, Vec<u8>)> {
        let (block, content) = decode_block(&self.block_bytes(store, k)?, self.entries[k].offset)?;
        // A rewrite since the index was read.
        if Entry::of(&block) != self.entries[k] {
            return Err(corrupt(HISTORY, Corruption::Inconsistent));
        }
        Ok((block, content))
    }

    /// The tail's records, without its header.
    pub fn tail_records(&self) -> &[u8] {
        self.tail.get(TAIL_HEAD_LEN as usize..).unwrap_or_default()
    }

    /// Passes the records from block `k` on, then the tail's, to `visit`
    /// while it continues.
    fn visit(
        &self,
        store: &impl Store,
        k: usize,
        mut visit: impl FnMut(Rec<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        for k in k..self.entries.len() {
            let (block, content) = self.block_content(store, k)?;
            let mut records = Records::new(HISTORY, block.start, &content);
            while let Some(rec) = records.next_rec()? {
                if visit(rec)?.is_break() {
                    return Ok(());
                }
            }
            if records.consumed() != content.len() || records.next_start() != block.end {
                return Err(corrupt(HISTORY, Corruption::Inconsistent));
            }
        }
        let mut records = Records::new(TAIL, self.sealed_end, self.tail_records());
        while let Some(rec) = records.next_rec()? {
            if visit(rec)?.is_break() {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Rows `range`, clamped to the stored ones.
    pub fn rows(&self, store: &impl Store, range: Range<u64>) -> Result<Vec<RowRecord>> {
        let range = range.start.max(self.origin.row)..range.end.min(self.end.row);
        let mut rows = Vec::with_capacity(range.end.saturating_sub(range.start) as usize);
        if range.is_empty() {
            return Ok(rows);
        }
        let k = self
            .entries
            .partition_point(|e| e.row <= range.start)
            .saturating_sub(1);
        self.visit(store, k, |rec| {
            let Rec::Row { id, .. } = rec else {
                return Ok(ControlFlow::Continue(()));
            };
            if id >= range.end {
                return Ok(ControlFlow::Break(()));
            }
            if id >= range.start {
                rows.extend(decode_row(HISTORY, rec)?);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(rows)
    }

    /// Placements `range`, clamped to the stored ones.
    pub fn placements(
        &self,
        store: &impl Store,
        range: Range<u64>,
    ) -> Result<Vec<PlacementRecord>> {
        let range = range.start.max(self.origin.placement)..range.end.min(self.end.placement);
        let mut placements = Vec::new();
        if range.is_empty() {
            return Ok(placements);
        }
        let k = self
            .entries
            .partition_point(|e| e.placement <= range.start)
            .saturating_sub(1);
        self.visit(store, k, |rec| {
            let Rec::Placement { id, .. } = rec else {
                return Ok(ControlFlow::Continue(()));
            };
            if id >= range.end {
                return Ok(ControlFlow::Break(()));
            }
            if id >= range.start {
                placements.extend(decode_placement(HISTORY, rec)?);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(placements)
    }

    /// The first row at or after `at_micros`, or the row count.
    pub fn row_at_time(&self, store: &impl Store, at_micros: u64) -> Result<u64> {
        let k = self
            .entries
            .partition_point(|e| e.at_micros < at_micros)
            .saturating_sub(1);
        let mut found = None;
        self.visit(store, k, |rec| {
            if let Rec::Row {
                id, at_micros: at, ..
            } = rec
                && at >= at_micros
            {
                found = Some(id);
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(found.unwrap_or(self.end.row))
    }
}

/// The one writer of a history: it stages records, appends them to the
/// tail and seals the tail into a block once it is full.
pub(crate) struct Writer {
    log: LogId,
    base: u64,
    /// Where the first stored block starts: a release dropped the ones
    /// before.
    blocks_at: u64,
    origin: Start,
    /// The end of the sealed blocks in `history`; the tail starts there.
    sealed: u64,
    start: Start,
    /// The tail's records, as `history.tail` holds them after its header.
    content: Vec<u8>,
    /// What follows `content`.
    flushed: Start,
    /// Records not yet written, and what follows them.
    staged: Vec<u8>,
    next: Start,
    /// A tail is sealed into a block once it holds this many bytes.
    block_bytes: usize,
    // Buffers reused from call to call.
    head: Vec<u8>,
    body: Vec<u8>,
    block: Vec<u8>,
    zstd: Vec<u8>,
}

impl Writer {
    fn at(head: Head, sealed: u64, start: Start, content: Vec<u8>) -> Result<Writer> {
        let mut records = Records::new(TAIL, start, &content);
        while records.next_rec()?.is_some() {}
        let flushed = records.next_start();
        Ok(Writer {
            log: head.log,
            base: head.base,
            blocks_at: head.blocks_at,
            origin: head.origin,
            sealed,
            start,
            content,
            flushed,
            staged: Vec::new(),
            next: flushed,
            block_bytes: BLOCK_BYTES,
            head: Vec::new(),
            body: Vec::new(),
            block: Vec::new(),
            zstd: Vec::new(),
        })
    }

    /// Starts an empty history.
    pub fn create(store: &impl Store, log: LogId) -> Result<Writer> {
        let head = Head {
            log,
            base: 0,
            blocks_at: HEAD_LEN,
            origin: Start::default(),
        };
        store
            .put(HISTORY, &head.bytes())
            .at(StoreOp::Put, HISTORY)?;
        store
            .put(INDEX, &head.base.to_le_bytes())
            .at(StoreOp::Put, INDEX)?;
        store
            .put(TAIL, &tail_head(head.base, head.origin))
            .at(StoreOp::Put, TAIL)?;
        Writer::at(head, HEAD_LEN, head.origin, Vec::new())
    }

    /// Continues a history: cuts a torn block or record, writes the index
    /// anew when it differs from the blocks, and starts the tail afresh when
    /// a seal, cut or rewrite left it stale.
    pub fn open(store: &impl Store) -> Result<Writer> {
        let history = History::load_sealed(store)?;
        let head = history.head();
        let size = store.size(HISTORY).at(StoreOp::Size, HISTORY)?.unwrap_or(0);
        if head.end(size) > history.sealed {
            store
                .truncate(HISTORY, head.stored(history.sealed))
                .at(StoreOp::Truncate, HISTORY)?;
        }
        let index = index_bytes(history.base, &history.entries);
        if read_all(store, INDEX)? != index {
            store.put(INDEX, &index).at(StoreOp::Put, INDEX)?;
        }
        let (base, end) = (history.base, history.sealed_end);
        let tail = read_all(store, TAIL)?;
        let current = tail.len() >= TAIL_HEAD_LEN as usize && u64_le(&tail, 0) == base;
        let start = current.then(|| Start::from_le(&tail[8..40]));
        let content = match start {
            Some(start) if start == end => {
                let records = &tail[TAIL_HEAD_LEN as usize..];
                let mut parsed = Records::new(TAIL, start, records);
                while parsed.next_rec()?.is_some() {}
                let len = parsed.consumed();
                if len < records.len() {
                    store
                        .truncate(TAIL, TAIL_HEAD_LEN + len as u64)
                        .at(StoreOp::Truncate, TAIL)?;
                }
                records[..len].to_vec()
            }
            // Past the blocks: records the history lost.
            Some(start) if !start.within(end.row, end.placement) => {
                return Err(corrupt(TAIL, Corruption::Inconsistent));
            }
            // Missing, torn, of another generation, or sealed already.
            _ => {
                store
                    .put(TAIL, &tail_head(base, end))
                    .at(StoreOp::Put, TAIL)?;
                Vec::new()
            }
        };
        Writer::at(head, history.sealed, end, content)
    }

    /// Seals the tail once it holds `bytes`.
    pub fn sealing_at(mut self, bytes: usize) -> Writer {
        self.block_bytes = bytes.max(1);
        self
    }

    /// The first row and placement the history holds.
    pub fn origin(&self) -> Start {
        self.origin
    }

    /// What follows the sealed blocks: the tail's start.
    pub fn sealed_end(&self) -> Start {
        self.start
    }

    /// What follows the written records.
    pub fn stored(&self) -> Start {
        self.flushed
    }

    /// The log the history belongs to.
    pub fn log(&self) -> LogId {
        self.log
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    /// The bytes of `history` and of `history.tail`.
    pub fn sealed_len(&self) -> u64 {
        self.sealed
    }

    pub fn tail_len(&self) -> u64 {
        TAIL_HEAD_LEN + self.content.len() as u64
    }

    /// Stages a row frozen at output `position`, whose line output first
    /// wrote to at `first_at`: `encode` appends its body.
    pub fn stage_row(
        &mut self,
        at_micros: u64,
        first_at: u64,
        position: u64,
        encode: impl FnOnce(&mut Vec<u8>),
    ) {
        self.body.clear();
        encode(&mut self.body);
        let rec = Rec::Row {
            id: self.next.row,
            at_micros,
            first_at,
            position,
            body: &self.body,
        };
        put_record(&mut self.staged, &mut self.head, &mut self.next, rec);
    }

    pub fn stage_placement(&mut self, at_micros: u64, placement: &Placement) {
        self.body.clear();
        self.body = postcard::to_extend(placement, std::mem::take(&mut self.body))
            .expect("postcard serializes every placement into a vector");
        let rec = Rec::Placement {
            id: self.next.placement,
            at_micros,
            body: &self.body,
        };
        put_record(&mut self.staged, &mut self.head, &mut self.next, rec);
    }

    /// Stages a reference to an image the store got, before the
    /// placements that show it.
    pub fn stage_image(&mut self, hash: &ImageHash) {
        put_record(
            &mut self.staged,
            &mut self.head,
            &mut self.next,
            Rec::Image(*hash),
        );
    }

    /// What follows the staged records.
    pub fn next(&self) -> Start {
        self.next
    }

    /// Writes the staged records; the tail becomes a block when they fill it.
    pub fn flush(&mut self, store: &impl Store) -> Result<()> {
        if self.staged.is_empty() {
            return Ok(());
        }
        self.content.extend_from_slice(&self.staged);
        if self.content.len() >= self.block_bytes {
            self.seal(store, self.next)?;
        } else {
            store.append(TAIL, &self.staged).at(StoreOp::Append, TAIL)?;
        }
        self.flushed = self.next;
        self.staged.clear();
        Ok(())
    }

    /// Writes the staged records and seals the tail into a block, unless it
    /// holds no records.
    pub fn seal_tail(&mut self, store: &impl Store) -> Result<()> {
        self.flush(store)?;
        if !self.content.is_empty() {
            self.seal(store, self.flushed)?;
        }
        Ok(())
    }

    /// Releases the sealed blocks wholly before `before_row`, as `release`
    /// does. Nothing may be staged.
    pub fn release(
        &mut self,
        store: &impl Store,
        before_row: u64,
        screen: u64,
    ) -> Result<Option<Released>> {
        debug_assert!(self.staged.is_empty(), "release with staged records");
        let released = release(store, before_row, screen)?;
        if let Some(r) = &released {
            (self.blocks_at, self.origin) = (r.head.blocks_at, r.head.origin);
        }
        Ok(released)
    }

    /// Appends the tail's content as a block, then its index entry, then
    /// starts the tail anew. A crash before the last step leaves a tail the
    /// block covers, which opening starts anew.
    fn seal(&mut self, store: &impl Store, end: Start) -> Result<()> {
        compress(&self.content, &mut self.zstd);
        self.block.clear();
        put_block_head(
            self.start,
            end,
            self.content.len(),
            self.zstd.len(),
            &mut self.block,
        );
        self.block.extend_from_slice(&self.zstd);
        store
            .append(HISTORY, &self.block)
            .at(StoreOp::Append, HISTORY)?;
        let entry = Entry {
            offset: self.sealed,
            row: self.start.row,
            placement: self.start.placement,
            at_micros: self.start.at_micros,
        };
        store
            .append(INDEX, &entry.to_le())
            .at(StoreOp::Append, INDEX)?;
        self.sealed += self.block.len() as u64;
        store.truncate(TAIL, 0).at(StoreOp::Truncate, TAIL)?;
        store
            .append(TAIL, &tail_head(self.base, end))
            .at(StoreOp::Append, TAIL)?;
        self.content.clear();
        self.start = end;
        Ok(())
    }

    /// Drops the written records from the first row at or past `rows` or
    /// placement at or past `placements` on: what output a torn raw log
    /// lost left behind. A cut inside a block makes the block the tail
    /// again. Returns the image references it dropped. Nothing may be
    /// staged.
    pub fn truncate(
        &mut self,
        store: &impl Store,
        rows: u64,
        placements: u64,
    ) -> Result<Vec<ImageHash>> {
        debug_assert!(self.staged.is_empty(), "truncate with staged records");
        let mut dropped = Vec::new();
        if self.flushed.within(rows, placements) {
            return Ok(dropped);
        }
        if self.start.within(rows, placements) {
            let (len, end) = cut_at(
                TAIL,
                self.start,
                &self.content,
                rows,
                placements,
                &mut dropped,
            )?;
            store
                .truncate(TAIL, TAIL_HEAD_LEN + len as u64)
                .at(StoreOp::Truncate, TAIL)?;
            self.content.truncate(len);
            (self.flushed, self.next) = (end, end);
            return Ok(dropped);
        }
        let history = History::load_sealed(store)?;
        let k = history
            .entries
            .partition_point(|e| e.row <= rows && e.placement <= placements)
            .saturating_sub(1);
        let (block, content) = history.block_content(store, k)?;
        let (len, end) = cut_at(
            HISTORY,
            block.start,
            &content,
            rows,
            placements,
            &mut dropped,
        )?;
        for j in k + 1..history.entries.len() {
            let (later, content) = history.block_content(store, j)?;
            images_in(HISTORY, later.start, &content, 0, &mut dropped)?;
        }
        images_in(TAIL, self.start, &self.content, 0, &mut dropped)?;
        // The tail first: until the history is cut, the blocks cover it.
        let mut tail = tail_head(self.base, block.start).to_vec();
        tail.extend_from_slice(&content[..len]);
        store.put(TAIL, &tail).at(StoreOp::Put, TAIL)?;
        store
            .truncate(HISTORY, block.offset - self.blocks_at + HEAD_LEN)
            .at(StoreOp::Truncate, HISTORY)?;
        store
            .put(INDEX, &index_bytes(self.base, &history.entries[..k]))
            .at(StoreOp::Put, INDEX)?;
        self.sealed = block.offset;
        self.start = block.start;
        self.content = content[..len].to_vec();
        (self.flushed, self.next) = (end, end);
        Ok(dropped)
    }

    /// Keeps the rows from `rows` and the placements from `placements` on,
    /// in a new generation of the history that starts with references to
    /// `images`: ED 3 erased the others. Nothing may be staged.
    pub fn rewrite(
        &mut self,
        store: &impl Store,
        rows: u64,
        placements: u64,
        images: &BTreeSet<ImageHash>,
    ) -> Result<()> {
        debug_assert!(self.staged.is_empty(), "rewrite with staged records");
        let rows = rows.clamp(self.origin.row, self.flushed.row);
        let placements = placements.clamp(self.origin.placement, self.flushed.placement);
        let mut history = History::load_sealed(store)?;
        history.tail = tail_head(self.base, self.start).to_vec();
        history.tail.extend_from_slice(&self.content);
        history.end = self.flushed;
        let k = {
            let by_row = history.entries.partition_point(|e| e.row <= rows);
            let by_placement = history
                .entries
                .partition_point(|e| e.placement <= placements);
            by_row.min(by_placement).saturating_sub(1)
        };
        let base = self.base + self.sealed + self.content.len() as u64 + 1;
        let (mut out, mut entries) = (Vec::new(), Vec::new());
        let (mut content, mut head, mut zstd) = (Vec::new(), Vec::new(), Vec::new());
        let mut seal = |content: &mut Vec<u8>, from: Start, to: Start, out: &mut Vec<u8>| {
            compress(content, &mut zstd);
            let offset = HEAD_LEN + out.len() as u64;
            put_block_head(from, to, content.len(), zstd.len(), out);
            out.extend_from_slice(&zstd);
            entries.push(Entry {
                offset,
                row: from.row,
                placement: from.placement,
                at_micros: from.at_micros,
            });
            content.clear();
        };
        let mut origin = None;
        let (mut w, mut block_start) = (Start::default(), Start::default());
        let begin = |first: Start, content: &mut Vec<u8>, head: &mut Vec<u8>| {
            let mut prev = first;
            for hash in images {
                put_record(content, head, &mut prev, Rec::Image(*hash));
            }
            first
        };
        history.visit(store, k, |rec| {
            let (at_micros, position) = match rec {
                Rec::Row {
                    id,
                    at_micros,
                    position,
                    ..
                } if id >= rows => (at_micros, position),
                Rec::Placement { id, at_micros, .. } if id >= placements => (at_micros, 0),
                // Dropped, and the references before `images` replace.
                _ => return Ok(ControlFlow::Continue(())),
            };
            if origin.is_none() {
                let first = Start {
                    row: rows,
                    placement: placements,
                    at_micros,
                    position,
                };
                origin = Some(begin(first, &mut content, &mut head));
                (w, block_start) = (first, first);
            }
            put_record(&mut content, &mut head, &mut w, rec);
            if content.len() >= self.block_bytes {
                seal(&mut content, block_start, w, &mut out);
                block_start = w;
            }
            Ok(ControlFlow::Continue(()))
        })?;
        let origin = match origin {
            Some(origin) => origin,
            None => {
                let first = Start {
                    row: rows,
                    placement: placements,
                    at_micros: self.flushed.at_micros,
                    position: 0,
                };
                (w, block_start) = (first, first);
                begin(first, &mut content, &mut head)
            }
        };
        if !content.is_empty() {
            seal(&mut content, block_start, w, &mut out);
        }
        if (w.row, w.placement) != (self.flushed.row, self.flushed.placement) {
            return Err(corrupt(HISTORY, Corruption::Inconsistent));
        }
        let head = Head {
            log: self.log,
            base,
            blocks_at: HEAD_LEN,
            origin,
        };
        let mut bytes = head.bytes();
        bytes.extend_from_slice(&out);
        // The history first: until the tail is started anew, it is of
        // another generation, which readers and opening pass over.
        store.put(HISTORY, &bytes).at(StoreOp::Put, HISTORY)?;
        store
            .put(INDEX, &index_bytes(base, &entries))
            .at(StoreOp::Put, INDEX)?;
        store
            .put(TAIL, &tail_head(base, w))
            .at(StoreOp::Put, TAIL)?;
        self.base = base;
        self.origin = origin;
        self.blocks_at = HEAD_LEN;
        self.sealed = bytes.len() as u64;
        self.start = w;
        self.content.clear();
        (self.flushed, self.next) = (w, w);
        Ok(())
    }
}

/// Starts a replica's history anew with its source's header `head`, an
/// empty index and an empty tail, unless it is of another log than `log`,
/// the replica's. Returns what the header names.
pub(crate) fn reset(store: &impl Store, log: Option<LogId>, head: &[u8]) -> Result<Head> {
    if head.len() != HEAD_LEN as usize {
        return Err(Error::InvalidRecords);
    }
    let parsed = Head::parse(head).map_err(received)?;
    if log.is_some_and(|log| log != parsed.log) {
        return Err(Error::OtherLog { found: parsed.log });
    }
    store.put(HISTORY, head).at(StoreOp::Put, HISTORY)?;
    store
        .put(INDEX, &parsed.base.to_le_bytes())
        .at(StoreOp::Put, INDEX)?;
    store.put(TAIL, &[]).at(StoreOp::Put, TAIL)?;
    Ok(parsed)
}

/// What a release did.
pub(crate) struct Released {
    /// The header it wrote.
    pub head: Head,
    /// The images the dropped blocks refer to, by a reference or a
    /// placement, and those the kept blocks and the tail refer to; empty
    /// when the dropped ones refer to none.
    pub dropped: BTreeSet<ImageHash>,
    pub kept: BTreeSet<ImageHash>,
}

/// Drops the sealed blocks wholly before row `before_row`, but none that
/// holds a placement a later row shows, or from `screen` on, the smallest
/// placement whose rows may still freeze: the rest of `history` is written
/// anew after a header that says where it starts, and the index loses
/// their entries. Offsets stay what they were. `None` when no block goes.
pub(crate) fn release(
    store: &impl Store,
    before_row: u64,
    screen: u64,
) -> Result<Option<Released>> {
    let h = History::load(store)?;
    // The first row and placement after each block.
    let ends: Vec<(u64, u64)> = (0..h.entries.len())
        .map(|k| {
            h.entries
                .get(k + 1)
                .map_or((h.sealed_end.row, h.sealed_end.placement), |e| {
                    (e.row, e.placement)
                })
        })
        .collect();
    let mut drop = ends.partition_point(|&(row, _)| row <= before_row);
    if drop == 0 {
        return Ok(None);
    }
    if ends[drop - 1].1 > h.origin.placement {
        // The dropped blocks hold placements: keep those the kept rows show.
        let mut shown = screen;
        h.visit(store, drop, |rec| {
            if let Some(row) = decode_row(HISTORY, rec)? {
                for mark in &row.row.images {
                    shown = shown.min(mark.placement);
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        drop = ends[..drop].partition_point(|&(_, placement)| placement <= shown);
        if drop == 0 {
            return Ok(None);
        }
    }
    let mut dropped = BTreeSet::new();
    for k in 0..drop {
        let (block, content) = h.block_content(store, k)?;
        images_of(HISTORY, block.start, &content, &mut dropped)?;
    }
    let kept = if dropped.is_empty() {
        BTreeSet::new()
    } else {
        h.images_from(store, drop)?
    };
    let (blocks_at, origin) = match h.entries.get(drop) {
        Some(_) => {
            let (block, _) = h.block_content(store, drop)?;
            (block.offset, block.start)
        }
        None => (h.sealed, h.sealed_end),
    };
    let head = Head {
        log: h.log,
        base: h.base,
        blocks_at,
        origin,
    };
    let mut bytes = head.bytes();
    let kept_blocks = store
        .read_at(HISTORY, h.head().stored(blocks_at), h.sealed - blocks_at)
        .at(StoreOp::Read, HISTORY)?;
    bytes.extend_from_slice(&kept_blocks);
    // The history first: an index with the dropped entries still reads.
    store.put(HISTORY, &bytes).at(StoreOp::Put, HISTORY)?;
    store
        .put(INDEX, &index_bytes(h.base, &h.entries[drop..]))
        .at(StoreOp::Put, INDEX)?;
    Ok(Some(Released {
        head,
        dropped,
        kept,
    }))
}

/// Adds the images `records` refer to, by a reference or a placement, to
/// `out`.
fn images_of(
    path: &'static str,
    start: Start,
    records: &[u8],
    out: &mut BTreeSet<ImageHash>,
) -> Result<()> {
    let mut parsed = Records::new(path, start, records);
    while let Some(rec) = parsed.next_rec()? {
        match rec {
            Rec::Image(hash) => {
                out.insert(hash);
            }
            Rec::Placement { .. } => {
                out.extend(decode_placement(path, rec)?.map(|p| p.placement.image));
            }
            Rec::Row { .. } => {}
        }
    }
    Ok(())
}

/// Appends a block a replica received whole, as its source stored it, at
/// `offset`, the end of its history, where `start` follows. Empties the
/// tail, which the block covers.
pub(crate) fn append_block(
    store: &impl Store,
    offset: u64,
    start: Start,
    bytes: &[u8],
) -> Result<Block> {
    let (block, content) = decode_block(bytes, offset).map_err(|_| Error::InvalidRecords)?;
    let mut records = Records::new(HISTORY, block.start, &content);
    while records.next_rec().map_err(received)?.is_some() {}
    if block.start != start
        || records.consumed() != content.len()
        || records.next_start() != block.end
    {
        return Err(Error::InvalidRecords);
    }
    store.append(HISTORY, bytes).at(StoreOp::Append, HISTORY)?;
    store
        .append(INDEX, &Entry::of(&block).to_le())
        .at(StoreOp::Append, INDEX)?;
    store.truncate(TAIL, 0).at(StoreOp::Truncate, TAIL)?;
    Ok(block)
}

/// Writes tail bytes a replica received at `offset` of its source's tail:
/// whole records, after the header `base` and `sealed_end` make when they
/// start it. `end` follows the records the replica's tail holds; returns
/// what follows them after.
pub(crate) fn write_tail(
    store: &impl Store,
    base: u64,
    sealed_end: Start,
    end: Start,
    offset: u64,
    bytes: &[u8],
) -> Result<Start> {
    let (records, start) = if offset == 0 {
        match bytes.split_at_checked(TAIL_HEAD_LEN as usize) {
            Some((head, records)) if head == tail_head(base, sealed_end) => (records, sealed_end),
            _ => return Err(Error::InvalidRecords),
        }
    } else {
        (bytes, end)
    };
    let mut parsed = Records::new(TAIL, start, records);
    while parsed.next_rec().map_err(received)?.is_some() {}
    if parsed.consumed() != records.len() {
        return Err(Error::InvalidRecords);
    }
    if offset == 0 {
        store.truncate(TAIL, 0).at(StoreOp::Truncate, TAIL)?;
    }
    store.append(TAIL, bytes).at(StoreOp::Append, TAIL)?;
    Ok(parsed.next_start())
}

/// An error in records a replica received: they are the sender's, so an
/// unknown kind is a newer one and what does not decode is invalid, never
/// a fault of the replica's store. An unknown version stays what it is.
fn received(e: Error) -> Error {
    match e {
        Error::Corrupt {
            kind: Corruption::UnknownKind { kind },
            ..
        } => Error::UnknownRecord { kind },
        Error::Corrupt {
            kind: Corruption::Undecodable | Corruption::Inconsistent,
            ..
        } => Error::InvalidRecords,
        e => e,
    }
}

/// The image references in the content of block `bytes`, stored at
/// `offset`, from content byte `skip` on.
pub(crate) fn block_images(bytes: &[u8], offset: u64, skip: usize) -> Result<Vec<ImageHash>> {
    let (block, content) = decode_block(bytes, offset)?;
    let mut out = Vec::new();
    images_in(HISTORY, block.start, &content, skip, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{Attrs, Row, Run};
    use crate::store::MemStore;

    fn row(n: u64) -> Row {
        Row {
            runs: vec![Run {
                text: format!("row {n} {}", "x".repeat((n % 50) as usize)),
                attrs: Attrs::default(),
            }],
            ..Row::default()
        }
    }

    fn placement(id: u64) -> Placement {
        Placement {
            id,
            image: ImageHash([id as u8; 32]),
            width: 10,
            height: 20,
            source: [0, 0, 10, 20],
            col: 0,
            cols: 1,
            rows: 1,
            z: 0,
            layer: true,
        }
    }

    /// Stages and flushes rows `rows`, row `n` frozen at `n` and first
    /// written at `n / 2`, an image and a placement before every tenth.
    fn write(w: &mut Writer, store: &MemStore, rows: std::ops::Range<u64>) {
        for n in rows {
            if n % 10 == 0 {
                let id = w.next().placement;
                w.stage_image(&placement(id).image);
                w.stage_placement(n, &placement(id));
            }
            w.stage_row(n, n / 2, 3 * n, |out| {
                let r = row(n);
                codec::put_row(
                    r.kind,
                    r.wrapped,
                    r.runs.iter().map(|r| (r.text.as_str(), &r.attrs)),
                    &r.annotations,
                    &r.images,
                    out,
                );
            });
            w.flush(store).unwrap();
        }
    }

    fn texts(store: &MemStore, range: std::ops::Range<u64>) -> Vec<String> {
        History::load(store)
            .unwrap()
            .rows(store, range)
            .unwrap()
            .iter()
            .map(|r| r.row.text())
            .collect()
    }

    #[test]
    fn readers_skip_optional_records_and_refuse_unknown_required_ones() {
        let (mut content, mut head, mut prev) = (Vec::new(), Vec::new(), Start::default());
        put_record(
            &mut content,
            &mut head,
            &mut prev,
            Rec::Image(ImageHash([1; 32])),
        );
        // Length 3: an optional kind and two bytes of it.
        content.extend([3, 200, 0xaa, 0xbb]);
        put_record(
            &mut content,
            &mut head,
            &mut prev,
            Rec::Image(ImageHash([2; 32])),
        );
        let mut records = Records::new(TAIL, Start::default(), &content);
        let mut images = Vec::new();
        while let Some(Rec::Image(hash)) = records.next_rec().unwrap() {
            images.push(hash.0[0]);
        }
        assert_eq!(images, [1, 2]);
        assert_eq!(records.consumed(), content.len());

        content.extend([2, 100, 0]);
        let mut records = Records::new(TAIL, Start::default(), &content);
        let refused = std::iter::from_fn(|| records.next_rec().transpose()).find_map(Result::err);
        assert!(
            matches!(
                refused,
                Some(Error::Corrupt {
                    kind: Corruption::UnknownKind { kind: 100 },
                    ..
                })
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn rows_read_back_across_blocks_and_the_tail() {
        let store = MemStore::default();
        let mut w = Writer::create(&store, LogId::default()).unwrap();
        write(&mut w, &store, 0..3_000);
        let history = History::load(&store).unwrap();
        assert!(
            history.entries.len() >= 2,
            "{} blocks",
            history.entries.len()
        );
        assert!(!history.tail_records().is_empty());
        assert_eq!(history.row_count(), 3_000);
        assert_eq!(history.placement_count(), 300);
        let want: Vec<String> = (995..1_005).map(|n| row(n).text()).collect();
        assert_eq!(texts(&store, 995..1_005), want);
        let rows = history.rows(&store, 995..1_005).unwrap();
        assert!(rows.iter().all(|r| r.first_at_micros == r.id / 2));
        let p = history.placements(&store, 150..152).unwrap();
        assert_eq!(p[1].placement, placement(151));
        assert_eq!(p[1].at_micros, 1_510);
        assert_eq!(history.row_at_time(&store, 2_222).unwrap(), 2_222);
        let rows = history.rows(&store, 2_999..5_000).unwrap();
        assert_eq!(
            (rows.len(), rows[0].position, rows[0].first_at_micros),
            (1, 3 * 2_999, 2_999 / 2)
        );
    }

    #[test]
    fn a_stale_tail_and_a_torn_block_are_repaired() {
        let store = MemStore::default();
        let mut w = Writer::create(&store, LogId::default()).unwrap();
        write(&mut w, &store, 0..1_600);
        // A crash between sealing a block and starting the tail anew: the
        // tail still holds what the block holds.
        let sealed = History::load(&store).unwrap();
        let k = sealed.entries.len() - 1;
        let last = sealed.block_range(k);
        let (block, content) = sealed.block_content(&store, k).unwrap();
        let mut stale = tail_head(0, block.start).to_vec();
        stale.extend_from_slice(&content);
        store.put(TAIL, &stale).unwrap();
        // And a torn block after it.
        store.append(HISTORY, &[BLOCK_TAG, 3, 4]).unwrap();
        let w = Writer::open(&store).unwrap();
        assert_eq!(w.sealed_len(), last.end);
        assert_eq!(w.stored(), block.end);
        let history = History::load(&store).unwrap();
        assert_eq!(history.row_count(), block.end.row);
        assert_eq!(
            texts(&store, 0..3),
            [row(0).text(), row(1).text(), row(2).text()]
        );
    }

    #[test]
    fn truncating_into_a_block_makes_it_the_tail() {
        let store = MemStore::default();
        let mut w = Writer::create(&store, LogId::default()).unwrap();
        write(&mut w, &store, 0..3_000);
        let first = History::load(&store).unwrap().entries[1];
        let cut = first.row + 7;
        let dropped = w.truncate(&store, cut, u64::MAX).unwrap();
        let history = History::load(&store).unwrap();
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.row_count(), cut);
        // The references before the placements of rows `cut..3_000`.
        let first_dropped = history.placement_count();
        assert_eq!(dropped.first(), Some(&placement(first_dropped).image));
        assert_eq!(dropped.len() as u64, 300 - first_dropped);
        assert_eq!(Writer::open(&store).unwrap().stored(), w.stored());
        write(&mut w, &store, cut..cut + 5);
        let want: Vec<String> = (cut - 2..cut + 5).map(|n| row(n).text()).collect();
        assert_eq!(texts(&store, cut - 2..cut + 5), want);
    }

    #[test]
    fn a_rewrite_keeps_ids_and_what_follows() {
        let store = MemStore::default();
        let mut w = Writer::create(&store, LogId::default()).unwrap();
        write(&mut w, &store, 0..2_000);
        let base = w.base();
        let keep = BTreeSet::from([ImageHash([7; 32])]);
        w.rewrite(&store, 1_900, 185, &keep).unwrap();
        assert_ne!(w.base(), base);
        w.stage_row(5_000, 4_000, 9_000, |out| {
            out.extend_from_slice(&[8, 1, b'z'])
        });
        w.flush(&store).unwrap();
        let history = History::load(&store).unwrap();
        assert_eq!((history.origin.row, history.origin.placement), (1_900, 185));
        assert_eq!(history.row_count(), 2_001);
        let want: Vec<String> = (1_900..2_000).map(|n| row(n).text()).collect();
        assert_eq!(texts(&store, 0..2_000), want);
        assert_eq!(texts(&store, 2_000..2_001), ["z"]);
        let rows = history.rows(&store, 1_900..2_001).unwrap();
        assert!(
            rows[..100].iter().all(|r| r.first_at_micros == r.id / 2),
            "the rewrite keeps when rows were first written"
        );
        assert_eq!(rows[100].first_at_micros, 4_000);
        let p = history.placements(&store, 0..1_000).unwrap();
        assert_eq!(p.first().map(|r| r.placement.id), Some(185));
        assert_eq!(p.len(), 15);
        let (_, content) = history.block_content(&store, 0).unwrap();
        let mut images = Vec::new();
        images_in(HISTORY, history.origin, &content, 0, &mut images).unwrap();
        assert_eq!(images, [ImageHash([7; 32])], "only the kept references");
        let reopened = Writer::open(&store).unwrap();
        assert_eq!(reopened.stored(), w.stored());
        assert_eq!(reopened.origin(), w.origin());
    }
}
