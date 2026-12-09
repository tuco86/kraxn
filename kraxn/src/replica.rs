//! Copies of a log on other nodes.
//!
//! A log travels as a stream of records. A replica says how far it holds the
//! log with a [`Cursor`]; `records_since` of the recorder, a reader or
//! another replica answers with the records it lacks, and [`Replica::apply`]
//! stores them and replays their raw output with the recorder's engine. The
//! replica then serves restores and a live stream itself, and everything
//! else through a `Reader` on its store.
//!
//! A record is framed as in the raw log (see `log`): its head, `at: varint`
//! and the payload, and the raw records travel as their file holds them,
//! optional ones included. A raw record's `at` is relative to the record
//! before it in its file; the stream does not decode it. The other kinds,
//! with `at` 0:
//!
//! - keyframe (8): a keyframe as stored; the raw log after it follows.
//! - block (9): a sealed block of the history as stored, compressed.
//! - tail (10): a `u64 LE` offset in the history's tail, then the tail from
//!   there: whole records, after the tail's header when the offset is 0.
//! - image (11): the 32-byte hash, then the WebP bytes, of an image the
//!   block or tail after it refers to. An image compaction removed since is
//!   left out.
//! - trim (12): a `u64 LE` output position; the keyframes and raw output
//!   before it are gone.
//! - reset (13): the header of a new generation of the history, which ED 3
//!   started; its blocks and tail follow.
//! - from (192): the postcard `Cursor` the page continues, first in every
//!   page; a replica at another cursor refuses the page.
//!
//! The history a replica lacks comes first, every image before the
//! references to it, then the raw output, so a replica never holds output
//! whose rows, placements or images it lacks. A replica's history is a byte
//! copy of its source's; it keeps the images an erased history no longer
//! shows.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::encode::Target;
use crate::error::{Corruption, Error, Result, StoreContext, StoreError, StoreOp, corrupt};
use crate::history::{self, History, Start, TAIL_HEAD_LEN, Writer};
use crate::image::{ImageHash, Replay};
use crate::log::{
    self, ANNOTATION, BLOCK, END, FOCUS, FROM, IMAGE, KEYFRAME, LogId, OUTPUT, RESET, RESIZE,
    RESOLVED, TAIL, TERMINAL, TRIM, image_path, read_key_head, replay_path,
};
use crate::meta::{LogAnnotations, Meta};
use crate::reader::{Restore, replay_newest, restore_term};
use crate::recorder::check;
use crate::store::Store;
use crate::term::{ENGINE_VERSION, Effect, Output, Signal, Status, Term};

/// Raw log bytes read from the store at once, at least.
const RAW_READ: u64 = 64 << 10;

/// How far a replica holds a log; the records it lacks start there. Every
/// field only grows, except that a trim drops keyframes and a new
/// generation of the history starts it anew. New fields may come in minor
/// versions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Cursor {
    /// The output positions of the oldest and the newest keyframe; `None`
    /// before the first keyframe.
    pub keys: Option<(u64, u64)>,
    /// Bytes of the newest keyframe's raw log.
    pub raw: u64,
    /// The generation of the history, and the bytes of its sealed blocks
    /// (from the start of `history`, 0 without one) and of its tail.
    pub base: u64,
    pub history: u64,
    pub tail: u64,
    /// The log it holds; `None` while it holds nothing. A node that holds
    /// another log refuses it with `Error::OtherLog`.
    pub log: Option<LogId>,
}

/// Appends a record that is not raw output to `out`, with time 0.
fn push(out: &mut Vec<u8>, kind: u8, parts: &[&[u8]]) {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    log::put_head(kind, len, out);
    out.push(0);
    for part in parts {
        out.extend_from_slice(part);
    }
}

/// Appends an image record for each of `hashes` the store holds.
fn push_images(store: &impl Store, out: &mut Vec<u8>, hashes: Vec<ImageHash>) -> Result<()> {
    for hash in hashes.into_iter().collect::<BTreeSet<_>>() {
        let path = image_path(&hash);
        if store.size(&path).at(StoreOp::Size, &path)?.is_some() {
            push(out, IMAGE, &[&hash.0, &log::read_image(store, &hash)?]);
        }
    }
    Ok(())
}

/// The records of `store` that a replica at `cursor` lacks: at least one and
/// about `max_bytes` of them unless it lacks none, and the cursor after them.
/// A page opens with the cursor it continues.
pub(crate) fn records_since(
    store: &impl Store,
    cursor: &Cursor,
    max_bytes: u64,
) -> Result<(Vec<u8>, Cursor)> {
    let (records, next) = records_after(store, cursor, max_bytes)?;
    if records.is_empty() {
        return Ok((records, next));
    }
    let from = postcard::to_allocvec(cursor).expect("a cursor serializes");
    let mut page = Vec::with_capacity(records.len() + from.len() + log::MAX_HEAD as usize);
    push(&mut page, FROM, &[&from]);
    page.extend_from_slice(&records);
    Ok((page, next))
}

/// Splits records as `records_since` gives them into runs of whole records
/// of about `max_bytes` each, at least one record a run, for a transport
/// that bounds its frames. Applied in order they are the same records.
pub fn split_records(records: &[u8], max_bytes: usize) -> Vec<&[u8]> {
    let (frames, _) = log::frames(records);
    let mut runs = Vec::new();
    let (mut start, mut end) = (0, 0);
    for frame in frames {
        if end > start && end - start + frame.whole.len() > max_bytes {
            runs.push(&records[start..end]);
            start = end;
        }
        end += frame.whole.len();
    }
    if end > start {
        runs.push(&records[start..end]);
    }
    runs
}

fn records_after(store: &impl Store, cursor: &Cursor, max_bytes: u64) -> Result<(Vec<u8>, Cursor)> {
    let mut c = *cursor;
    let mut out = Vec::new();
    let full = |out: &Vec<u8>| !out.is_empty() && out.len() as u64 >= max_bytes;

    let h = History::load(store)?;
    if c.log.is_some_and(|log| log != h.log) {
        return Err(Error::OtherLog { found: h.log });
    }
    c.log = Some(h.log);
    if c.history == 0 || c.base != h.base {
        push(&mut out, RESET, &[&h.head]);
        (c.base, c.history, c.tail) = (h.base, h.blocks_at, 0);
        if h.blocks_at > history::HEAD_LEN {
            // References to images kept rows, the screens or program ids
            // need may have gone with the released blocks; a release keeps
            // exactly those images.
            let mut images: Vec<_> = log::stored_images(store)?.into_iter().collect();
            images.sort_unstable();
            push_images(store, &mut out, images)?;
        }
    }
    if c.history < h.blocks_at {
        return Err(Error::Released {
            first_row: h.origin.row,
        });
    }
    let mut k = h.entries.partition_point(|e| e.offset < c.history);
    if h.entries.get(k).map_or(h.sealed, |e| e.offset) != c.history {
        return Err(Error::Diverged);
    }
    while k < h.entries.len() {
        if full(&out) {
            return Ok((out, c));
        }
        let bytes = h.block_bytes(store, k)?;
        // The references the replica's tail held were sent with it.
        let skip = c.tail.saturating_sub(TAIL_HEAD_LEN) as usize;
        let images = history::block_images(&bytes, h.entries[k].offset, skip)?;
        push_images(store, &mut out, images)?;
        push(&mut out, BLOCK, &[&bytes]);
        c.history += bytes.len() as u64;
        c.tail = 0;
        k += 1;
    }
    // A tail a seal or rewrite left stale is sent with the next call.
    let tail_len = h.tail.len() as u64;
    if tail_len > 0 && c.tail > tail_len {
        return Err(Error::Diverged);
    }
    if c.tail < tail_len {
        if full(&out) {
            return Ok((out, c));
        }
        let mut images = Vec::new();
        let skip = c.tail.saturating_sub(TAIL_HEAD_LEN) as usize;
        history::images_in(
            history::TAIL,
            h.sealed_end,
            h.tail_records(),
            skip,
            &mut images,
        )?;
        push_images(store, &mut out, images)?;
        push(
            &mut out,
            TAIL,
            &[&c.tail.to_le_bytes(), &h.tail[c.tail as usize..]],
        );
        c.tail = tail_len;
    }

    let keys = log::numbers(store, "replay", "")?;
    let Some(&oldest) = keys.first() else {
        return Ok((out, c));
    };
    // The keyframe whose raw log continues, or `None` to start at the oldest.
    let current = match c.keys {
        None => None,
        Some((first, newest)) => match keys.binary_search(&newest) {
            Ok(i) => {
                if first < oldest {
                    push(&mut out, TRIM, &[&oldest.to_le_bytes()]);
                    c.keys = Some((oldest, newest));
                }
                Some(i)
            }
            Err(_) if newest < oldest => {
                push(&mut out, TRIM, &[&oldest.to_le_bytes()]);
                (c.keys, c.raw) = (None, 0);
                None
            }
            Err(_) => return Err(Error::Diverged),
        },
    };
    let mut i = match current {
        Some(i) => i,
        None => {
            push(
                &mut out,
                KEYFRAME,
                &[&log::read_keyframe_bytes(store, oldest)?],
            );
            (c.keys, c.raw) = (Some((oldest, oldest)), 0);
            0
        }
    };
    loop {
        let path = replay_path(keys[i]);
        let newest = i + 1 == keys.len();
        let (_, raw_at) = read_key_head(store, keys[i])?;
        let size = store
            .size(&path)
            .at(StoreOp::Size, &path)?
            .unwrap_or(0)
            .saturating_sub(raw_at);
        if c.raw > size {
            return Err(Error::Diverged);
        }
        while c.raw < size {
            if full(&out) {
                return Ok((out, c));
            }
            let want = RAW_READ.max(max_bytes.saturating_sub(out.len() as u64));
            let bytes = store
                .read_at(&path, raw_at + c.raw, want.min(size - c.raw))
                .at(StoreOp::Read, &path)?;
            let (frames, _) = log::frames(&bytes);
            if frames.is_empty() {
                // A record longer than the read, unless it is a torn tail.
                let Some((kind, _, payload_len, head_len)) = log::record_head(&bytes, None) else {
                    return Ok((out, c));
                };
                let len = head_len + payload_len;
                if len > size - c.raw
                    || (kind == RESOLVED
                        && newest
                        && !read_after(store, &path, raw_at, c.raw + len, size)?)
                {
                    return Ok((out, c));
                }
                let record = store
                    .read_at(&path, raw_at + c.raw, len)
                    .at(StoreOp::Read, &path)?;
                out.extend_from_slice(&record);
                c.raw += len;
                continue;
            }
            let mut at = c.raw;
            for (k, frame) in frames.iter().enumerate() {
                at += frame.whole.len() as u64;
                if full(&out) {
                    return Ok((out, c));
                }
                // A resolution goes only with the output that read it: the
                // recorder cuts one nothing read when it opens again.
                if frame.kind == RESOLVED
                    && newest
                    && !frames[k + 1..].iter().any(|f| f.kind != RESOLVED)
                    && !read_after(store, &path, raw_at, at, size)?
                {
                    return Ok((out, c));
                }
                out.extend_from_slice(frame.whole);
                c.raw += frame.whole.len() as u64;
            }
        }
        if i + 1 == keys.len() || full(&out) {
            return Ok((out, c));
        }
        i += 1;
        push(
            &mut out,
            KEYFRAME,
            &[&log::read_keyframe_bytes(store, keys[i])?],
        );
        let first = c.keys.map_or(keys[i], |(first, _)| first);
        (c.keys, c.raw) = (Some((first, keys[i])), 0);
    }
}

/// Whether a whole record other than a resolution follows offset `at` of
/// the raw log in `path`, whose records start at `raw_at` and end at
/// `size`: whether the resolutions before it were read.
fn read_after(store: &impl Store, path: &str, raw_at: u64, mut at: u64, size: u64) -> Result<bool> {
    while at < size {
        let head = store
            .read_at(path, raw_at + at, log::MAX_HEAD.min(size - at))
            .at(StoreOp::Read, path)?;
        let Some((kind, _, payload_len, head_len)) = log::record_head(&head, None) else {
            return Ok(false);
        };
        let end = at.saturating_add(head_len + payload_len);
        if end > size {
            return Ok(false);
        }
        if kind != RESOLVED {
            return Ok(true);
        }
        at = end;
    }
    Ok(false)
}

/// The rows a replica at `cursor` holds in the sealed blocks of `store`'s
/// history: a release before them drops nothing the replica lacks.
pub(crate) fn rows_held(store: &impl Store, cursor: &Cursor) -> Result<u64> {
    let h = History::load(store)?;
    // A cursor of another generation, before what this store holds or past
    // what it ever held holds none of it.
    if cursor.log != Some(h.log)
        || cursor.base != h.base
        || cursor.history < h.blocks_at
        || cursor.history > h.sealed
    {
        return Ok(h.origin.row);
    }
    Ok(h.entries
        .iter()
        .find(|e| e.offset >= cursor.history)
        .map_or(h.sealed_end.row, |e| e.row))
}

/// A copy of a recorder's log, kept current by the records the recorder (or
/// a reader or replica of it) sends. It produces no rows or keyframes of its
/// own: it stores the recorder's and replays the recorder's raw output with
/// this engine, when this engine version took the newest keyframe. A log of
/// another engine version is stored all the same and serves pages,
/// annotations and further replicas; only restores and live output need the
/// replay.
///
/// Calls block on the store, as the recorder's do. After a store error every
/// call returns `Error::Failed`: open the store again.
pub struct Replica<S: Store> {
    store: S,
    /// The screen after the applied output; `None` without a keyframe, or
    /// with one of another engine.
    term: Option<Term>,
    /// Logged reads of the image source that no output has used yet.
    replay: Replay,
    position: u64,
    next_row: u64,
    /// The first row of the history: ED 3 erased the rows before it.
    history_start: u64,
    cursor: Cursor,
    /// The first stored block's start, or the tail's without blocks.
    origin: Start,
    /// What follows the history's sealed blocks, and its tail's records.
    sealed_end: Start,
    end: Start,
    failed: Option<StoreError>,
    /// Raw records applied but not yet appended to `replay_path`.
    raw: Vec<u8>,
    /// The replay file of the newest keyframe.
    replay_path: String,
    /// The `at_micros` of the last raw record of `replay_path`, which the
    /// next one's time is a delta to.
    out_at: Option<u64>,
    /// The annotations as they stand, and when the log ended.
    meta: Meta,
    /// The engine version that took the newest keyframe; `None` without one.
    engine: Option<u32>,
}

impl<S: Store> Replica<S> {
    /// Continues the copy in `store`, which may be empty: cuts torn tails and
    /// replays the raw output after the newest keyframe.
    pub fn open(store: S) -> Result<Self> {
        let mut cursor = Cursor::default();
        let (mut origin, mut sealed_end, mut end) = Default::default();
        if store
            .size(history::HISTORY)
            .at(StoreOp::Size, history::HISTORY)?
            .is_some()
        {
            let w = Writer::open(&store)?;
            (cursor.base, cursor.history, cursor.tail) = (w.base(), w.sealed_len(), w.tail_len());
            cursor.log = Some(w.log());
            (origin, sealed_end, end) = (w.origin(), w.sealed_end(), w.stored());
        }
        let mut replica = Replica {
            cursor,
            store,
            term: None,
            replay: Replay::default(),
            position: 0,
            next_row: 0,
            history_start: 0,
            origin,
            sealed_end,
            end,
            failed: None,
            raw: Vec::new(),
            replay_path: String::new(),
            out_at: None,
            meta: Meta::default(),
            engine: None,
        };
        let keys = log::numbers(&replica.store, "replay", "")?;
        if let (Some(&oldest), Some(&newest)) = (keys.first(), keys.last()) {
            let r = replay_newest(&replica.store, newest)?;
            if Some(r.head.log) != replica.cursor.log {
                return Err(corrupt(&replay_path(newest), Corruption::Inconsistent));
            }
            let path = replay_path(newest);
            let complete = r.raw_at + r.raw_len;
            if replica.store.size(&path).at(StoreOp::Size, &path)? > Some(complete) {
                replica
                    .store
                    .truncate(&path, complete)
                    .at(StoreOp::Truncate, &path)?;
            }
            replica.term = r.term;
            replica.engine = Some(r.head.engine);
            replica.replay = r.replay;
            replica.position = r.position;
            replica.next_row = r.next_row;
            replica.history_start = r.history_start;
            replica.cursor.keys = Some((oldest, newest));
            replica.cursor.raw = r.raw_len;
            replica.replay_path = path;
            replica.out_at = r.out_at;
            replica.meta = r.meta;
        }
        Ok(replica)
    }

    /// What the replica holds; the records it lacks start there.
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    /// Makes everything applied so far durable. A host acknowledges a
    /// cursor only after it: its source may release what it acknowledged.
    pub fn sync(&mut self) -> Result<()> {
        if let Some(e) = &self.failed {
            return Err(Error::Failed(e.clone()));
        }
        let synced = self.store.sync().at(StoreOp::Sync, "");
        if let Err(Error::Store(e)) = &synced {
            self.failed = Some(e.clone());
        }
        synced
    }

    /// Output bytes applied so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Rows the replica holds.
    pub fn row_count(&self) -> u64 {
        self.end.row
    }

    /// The first row of the history the replica holds: ED 3 (as `clear`
    /// sends) erased the rows before it, or a release dropped them.
    pub fn history_start(&self) -> u64 {
        self.history_start.max(self.origin.row)
    }

    /// Drops the sealed history blocks wholly before row `before_row` from
    /// the replica's store, as `Recorder::release` does, and goes on
    /// following: its cursor stays valid. Images only the dropped blocks
    /// showed go too, unless the replica does not replay, which leaves it
    /// without the screen that could still show them. Returns the first row
    /// the history holds.
    pub fn release(&mut self, before_row: u64) -> Result<u64> {
        if let Some(e) = &self.failed {
            return Err(Error::Failed(e.clone()));
        }
        let released = self.release_inner(before_row);
        if let Err(Error::Store(e)) = &released {
            self.failed = Some(e.clone());
        }
        released
    }

    fn release_inner(&mut self, before_row: u64) -> Result<u64> {
        if self.cursor.history == 0 {
            return Ok(self.origin.row);
        }
        // Rows still on a screen may freeze with marks of any placement
        // from the smallest one a screen shows; without a replay, of any.
        let screen = self.term.as_ref().map_or(0, |t| {
            t.state().marked().first().copied().unwrap_or(u64::MAX)
        });
        // A replica keeps its images: its source may place one again
        // without sending it, as the source still holds it.
        if let Some(r) = history::release(&self.store, before_row, screen)? {
            self.origin = r.head.origin;
        }
        Ok(self.history_start())
    }

    /// The screen size, once a keyframe came.
    pub fn dims(&self) -> Option<crate::term::Dimensions> {
        self.term.as_ref().map(|t| t.state().dims())
    }

    /// Rows `range`, clamped to the history and the row count, as
    /// `Reader::rows` gives them.
    pub fn rows(&self, range: std::ops::Range<u64>, target: &Target) -> Result<Vec<u8>> {
        let bounds = self.history_start..self.end.row;
        crate::reader::rows_bytes(&self.store, range, bounds, target)
    }

    /// Stores whole records, as `records_since` gives them, and replays their
    /// raw output. Clears `out`, then fills `shared` and `signals` as the
    /// recorder did for that output; `reply` stays empty. On an error the
    /// records before the failing one stay applied.
    pub fn apply(&mut self, records: &[u8], out: &mut Output) -> Result<()> {
        out.clear();
        if let Some(e) = &self.failed {
            return Err(Error::Failed(e.clone()));
        }
        let applied = self.apply_records(records, out);
        let result = applied.and(self.flush());
        out.reply.clear();
        if let Err(Error::Store(e)) = &result {
            self.failed = Some(e.clone());
        }
        result
    }

    fn apply_records(&mut self, records: &[u8], out: &mut Output) -> Result<()> {
        let (frames, complete) = log::frames(records);
        if complete != records.len() {
            return Err(Error::InvalidRecords);
        }
        for frame in frames {
            match frame.kind {
                RESET => {
                    let head = history::reset(&self.store, self.cursor.log, frame.payload)?;
                    self.cursor.log = Some(head.log);
                    (self.cursor.base, self.cursor.history, self.cursor.tail) =
                        (head.base, head.blocks_at, 0);
                    (self.origin, self.sealed_end, self.end) =
                        (head.origin, head.origin, head.origin);
                }
                BLOCK => {
                    if self.cursor.history == 0 {
                        return Err(Error::InvalidRecords);
                    }
                    let block = history::append_block(
                        &self.store,
                        self.cursor.history,
                        self.sealed_end,
                        frame.payload,
                    )?;
                    self.cursor.history += block.len;
                    self.cursor.tail = 0;
                    (self.sealed_end, self.end) = (block.end, block.end);
                }
                TAIL => {
                    let (offset, bytes) = frame
                        .payload
                        .split_first_chunk::<8>()
                        .ok_or(Error::InvalidRecords)?;
                    let offset = u64::from_le_bytes(*offset);
                    if self.cursor.history == 0 || offset != self.cursor.tail {
                        return Err(Error::InvalidRecords);
                    }
                    self.end = history::write_tail(
                        &self.store,
                        self.cursor.base,
                        self.sealed_end,
                        self.end,
                        offset,
                        bytes,
                    )?;
                    self.cursor.tail += bytes.len() as u64;
                }
                IMAGE => {
                    let (hash, webp) = frame
                        .payload
                        .split_first_chunk::<32>()
                        .filter(|(_, webp)| !webp.is_empty())
                        .ok_or(Error::InvalidRecords)?;
                    let path = image_path(&ImageHash(*hash));
                    if self.store.size(&path).at(StoreOp::Size, &path)?.is_none() {
                        self.store.put(&path, webp).at(StoreOp::Put, &path)?;
                    }
                }
                OUTPUT | RESIZE | FOCUS | RESOLVED | TERMINAL | ANNOTATION | END => {
                    // Raw output follows a keyframe, and nothing follows the end.
                    if self.engine.is_none() || self.meta.finished.is_some() {
                        return Err(Error::InvalidRecords);
                    }
                    let Some((_, at_micros, _, _)) = log::record_head(frame.whole, self.out_at)
                    else {
                        return Err(Error::InvalidRecords);
                    };
                    let mut next_row = self.next_row;
                    let mut history_start = self.history_start;
                    let mut sink = |e: Effect<'_>| match e {
                        Effect::Frozen { .. } => next_row += 1,
                        Effect::HistoryErased { .. } => history_start = next_row,
                        _ => {}
                    };
                    let term = &mut self.term;
                    match (frame.kind, term) {
                        (OUTPUT, term) => {
                            if let Some(term) = term {
                                term.set_now(at_micros);
                                term.feed(frame.payload, &mut self.replay, out, &mut sink);
                            }
                            self.position += frame.payload.len() as u64;
                        }
                        (RESIZE, Some(term)) => term.resize(
                            check(log::decode_dims("records", frame.payload)?)?,
                            &mut sink,
                        ),
                        (TERMINAL, Some(term)) => {
                            term.set_terminal(log::decode_terminal("records", frame.payload)?)
                        }
                        (RESOLVED, Some(_)) => self
                            .replay
                            .0
                            .push_back(log::decode_resolved("records", frame.payload)?),
                        // The end freezes the final screen, as
                        // `Recorder::finish` did.
                        (END, term) => {
                            if let Some(term) = term {
                                term.finish(&mut sink);
                            }
                            self.meta.apply(END, at_micros, frame.payload, "records")?;
                        }
                        (ANNOTATION, _) => {
                            self.meta
                                .apply(ANNOTATION, at_micros, frame.payload, "records")?;
                        }
                        _ => {}
                    }
                    self.next_row = next_row;
                    self.history_start = history_start;
                    self.raw.extend_from_slice(frame.whole);
                    self.cursor.raw += frame.whole.len() as u64;
                    self.out_at = Some(at_micros);
                }
                KEYFRAME => {
                    self.flush()?;
                    let (head, annotations, len) = log::decode_key_meta("records", frame.payload)?;
                    if self.meta.finished.is_some() {
                        return Err(Error::InvalidRecords);
                    }
                    match self.cursor.log {
                        Some(log) if log != head.log => {
                            return Err(Error::OtherLog { found: head.log });
                        }
                        Some(_) => {}
                        // The history, which names the log, comes first.
                        None => return Err(Error::InvalidRecords),
                    }
                    // Another engine's state may not even decode here.
                    let state = (head.engine == ENGINE_VERSION)
                        .then(|| log::decode_keyframe("records", frame.payload))
                        .transpose()?
                        .map(|key| key.state);
                    if len != frame.payload.len() as u64
                        || self.cursor.keys.is_some_and(|(_, k)| k >= head.position)
                    {
                        return Err(Error::InvalidRecords);
                    }
                    // The keyframe counts rows and output the appends
                    // before it hold.
                    self.store.sync().at(StoreOp::Sync, "")?;
                    let path = replay_path(head.position);
                    self.store
                        .put(&path, frame.payload)
                        .at(StoreOp::Put, &path)?;
                    self.replay_path = path;
                    self.out_at = None;
                    self.meta.annotations = annotations;
                    self.engine = Some(head.engine);
                    // A running screen goes on: it holds what a keyframe
                    // leaves out, such as the character REP repeats.
                    let goes_on =
                        state.is_some() && self.term.is_some() && self.position == head.position;
                    if !goes_on {
                        if state.is_some() && self.position != head.position {
                            out.signals.push(Signal::Restarted);
                        }
                        self.term = state.map(Term::from_state);
                        self.replay = Replay::default();
                        self.position = head.position;
                        self.next_row = head.next_row;
                        self.history_start = head.history_start;
                    }
                    let first = self.cursor.keys.map_or(head.position, |(first, _)| first);
                    self.cursor.keys = Some((first, head.position));
                    self.cursor.raw = 0;
                }
                TRIM => {
                    self.flush()?;
                    let before = u64::from_le_bytes(
                        frame
                            .payload
                            .try_into()
                            .map_err(|_| Error::InvalidRecords)?,
                    );
                    let mut kept = Vec::new();
                    for position in log::numbers(&self.store, "replay", "")? {
                        if position >= before {
                            kept.push(position);
                            continue;
                        }
                        let path = replay_path(position);
                        self.store.remove(&path).at(StoreOp::Remove, &path)?;
                    }
                    self.cursor.keys = kept.first().zip(kept.last()).map(|(&a, &b)| (a, b));
                    if self.cursor.keys.is_none() {
                        // Raw output may only follow the next keyframe.
                        self.term = None;
                        self.engine = None;
                        self.cursor.raw = 0;
                    }
                }
                kind if log::raw_optional(kind) => {
                    // Stored for the replica's readers and replicas, not replayed.
                    let at = log::record_head(frame.whole, self.out_at).map(|h| h.1);
                    if self.engine.is_none() || self.meta.finished.is_some() || at.is_none() {
                        return Err(Error::InvalidRecords);
                    }
                    self.raw.extend_from_slice(frame.whole);
                    self.cursor.raw += frame.whole.len() as u64;
                    self.out_at = at;
                }
                FROM => {
                    // A page continues the replica's cursor; one from
                    // scratch meets the checks of the reset it starts with.
                    // A cursor this version cannot read is skipped, as
                    // optional records are.
                    if let Ok(from) = postcard::from_bytes::<Cursor>(frame.payload)
                        && from.log.is_some()
                        && from != self.cursor
                    {
                        return Err(Error::InvalidRecords);
                    }
                }
                kind if log::optional(kind) => {}
                kind => return Err(Error::UnknownRecord { kind }),
            }
        }
        Ok(())
    }

    /// Appends the raw output `apply` replayed to the newest replay file.
    fn flush(&mut self) -> Result<()> {
        if !self.raw.is_empty() {
            self.store
                .append(&self.replay_path, &self.raw)
                .at(StoreOp::Append, &self.replay_path)?;
            self.raw.clear();
        }
        Ok(())
    }

    /// What a new terminal needs, as `Recorder::restore` gives it.
    /// `Error::OtherEngine` while another engine version took the newest
    /// keyframe: this engine's replay could differ from the recorder's.
    pub fn restore(&self, target: &Target, history_rows: u64) -> Result<Restore> {
        let term = match (&self.term, self.engine) {
            (Some(term), _) => term,
            (None, Some(found)) => return Err(Error::OtherEngine { found }),
            (None, None) => return Err(Error::Missing),
        };
        // Rows the recorder has not sent yet are left out of the history.
        let end = self.next_row.min(self.end.row);
        restore_term(
            &self.store,
            self.cursor.log.ok_or(Error::Missing)?,
            term,
            self.position,
            self.history_start..end,
            target,
            history_rows,
        )
    }

    /// The log the replica holds; `None` while it holds nothing.
    pub fn log(&self) -> Option<LogId> {
        self.cursor.log
    }

    /// The program's titles, working directory and user variables, as the
    /// replayed screen holds them; `None` while the replica does not replay.
    pub fn status(&self) -> Option<Status> {
        self.term.as_ref().map(|t| t.state().status())
    }

    /// The rows a replica of this replica at `cursor` holds in sealed
    /// blocks, as `Recorder::rows_held` says.
    pub fn rows_held(&self, cursor: &Cursor) -> Result<u64> {
        rows_held(&self.store, cursor)
    }

    /// The engine version that took the newest keyframe the replica holds;
    /// `None` without one.
    pub fn engine(&self) -> Option<u32> {
        self.engine
    }

    /// Whether the replica replays the log, so it serves restores and live
    /// output: this engine version took the newest keyframe.
    pub fn replays(&self) -> bool {
        self.term.is_some()
    }

    /// The log's annotations, as far as the replica holds it.
    pub fn annotations(&self) -> &LogAnnotations {
        &self.meta.annotations
    }

    /// The `at_micros` of `Recorder::finish`, once the replica holds the end
    /// of the log: nothing follows.
    pub fn finished(&self) -> Option<u64> {
        self.meta.finished
    }

    /// The records a replica of this replica at `cursor` lacks, as
    /// `Recorder::records_since` gives them.
    pub fn records_since(&self, cursor: &Cursor, max_bytes: u64) -> Result<(Vec<u8>, Cursor)> {
        records_since(&self.store, cursor, max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::Reader;
    use crate::recorder::{Options, Recorder};
    use crate::store::MemStore;
    use crate::term::TerminalInfo;
    use crate::term::tests::dims;
    use crate::testgen::{Rng, Vocab, stream};

    const LOG: LogId = LogId([7; 16]);

    /// Keyframes, compaction and sealed blocks often enough to show in a
    /// short log.
    fn small() -> Options {
        Options {
            raw_rows: 200,
            keyframe_rows: 20,
            keyframe_micros: 0,
            block_bytes: 1_024,
            ..Options::default()
        }
    }

    /// A recorder in its own store and a clock.
    struct Source {
        rec: Recorder<MemStore>,
        store: MemStore,
        rng: Rng,
        now: u64,
    }

    impl Source {
        fn new(seed: u64) -> Source {
            let store = MemStore::default();
            let log = LogId([seed as u8; 16]);
            let rec = Recorder::create(store.clone(), log, dims(60, 16), 1, small()).unwrap();
            Source {
                rec,
                store,
                rng: Rng::new(seed),
                now: 1,
            }
        }

        fn tick(&mut self) -> u64 {
            self.now += 1;
            self.now
        }

        /// Records `len` bytes of generated output in calls of random size,
        /// with a resize and new terminal info first; `after` runs after
        /// every call. Returns the shared output.
        fn record(&mut self, len: usize, mut after: impl FnMut(&Recorder<MemStore>)) -> Vec<u8> {
            let size = dims(self.rng.range(40, 90) as u16, self.rng.range(8, 30) as u16);
            let at = self.tick();
            self.rec.resize(at, size).unwrap();
            let info = TerminalInfo {
                background: [self.rng.below(256) as u8, 0, 0],
                ..TerminalInfo::default()
            };
            let at = self.tick();
            self.rec.set_terminal(at, info).unwrap();
            let at = self.tick();
            self.rec.focus(at, true).unwrap();
            after(&self.rec);
            let input = stream(&mut self.rng, len, size, Vocab { kitty_ids: true });
            let (mut shared, mut out, mut start) = (Vec::new(), Output::default(), 0);
            while start < input.len() {
                let end = (start + self.rng.range(1, 4096) as usize).min(input.len());
                let at = self.tick();
                self.rec.output(at, &input[start..end], &mut out).unwrap();
                shared.extend_from_slice(&out.shared);
                after(&self.rec);
                start = end;
            }
            shared
        }
    }

    /// Applies what `since` sends in pages of `budget` bytes until the
    /// replica lacks nothing; the shared output the replica produced.
    fn sync(
        replica: &mut Replica<MemStore>,
        since: impl Fn(&Cursor, u64) -> Result<(Vec<u8>, Cursor)>,
        budget: u64,
    ) -> Vec<u8> {
        let (mut shared, mut out) = (Vec::new(), Output::default());
        loop {
            let (records, cursor) = since(&replica.cursor(), budget).unwrap();
            if records.is_empty() {
                assert_eq!(cursor, replica.cursor());
                return shared;
            }
            replica.apply(&records, &mut out).unwrap();
            assert_eq!(
                replica.cursor(),
                cursor,
                "the sender's cursor is the replica's"
            );
            shared.extend_from_slice(&out.shared);
        }
    }

    /// Both stores hold the same log: the history byte for byte, rows,
    /// placements, images, raw output and the screen a restore shows.
    fn assert_same(a: &MemStore, b: &MemStore) {
        for path in [history::HISTORY, history::TAIL] {
            let size = a.size(path).unwrap().unwrap();
            assert_eq!(
                a.read_at(path, 0, size).unwrap(),
                b.read_at(path, 0, u64::MAX).unwrap(),
                "{path}"
            );
        }
        let (a, b) = (
            Reader::open(a.clone()).unwrap(),
            Reader::open(b.clone()).unwrap(),
        );
        let rows = a.row_count().unwrap();
        assert_eq!(b.row_count().unwrap(), rows);
        assert_eq!(
            a.row_records(0..rows).unwrap(),
            b.row_records(0..rows).unwrap()
        );
        let count = a.placement_count().unwrap();
        let placements = a.placements(0..count).unwrap();
        assert_eq!(b.placements(0..count + 1).unwrap(), placements);
        for p in &placements {
            let hash = p.placement.image;
            assert_eq!(a.image(&hash).unwrap(), b.image(&hash).unwrap());
        }
        let oldest = a.oldest().unwrap();
        assert_eq!(b.oldest().unwrap(), oldest);
        assert_eq!(
            a.events(oldest, u64::MAX).unwrap(),
            b.events(oldest, u64::MAX).unwrap()
        );
        assert_eq!(
            a.restore(&Target::FULL, 500).unwrap(),
            b.restore(&Target::FULL, 500).unwrap()
        );
    }

    #[test]
    fn a_replica_follows_its_recorder() {
        let mut source = Source::new(11);
        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        let (mut recorded, mut replayed) = (Vec::new(), Vec::new());
        for _ in 0..5 {
            recorded.extend(source.record(60_000, |rec| {
                replayed.extend(sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20));
            }));
        }
        let reader = Reader::open(source.store.clone()).unwrap();
        assert!(reader.oldest().unwrap() > 0, "the log was compacted");
        assert!(
            reader.placement_count().unwrap() > 0,
            "the log holds images"
        );
        assert!(
            recorded == replayed,
            "the replica's live stream is the recorder's"
        );
        assert_eq!(
            replica.restore(&Target::FULL, 300).unwrap(),
            source.rec.restore(&Target::FULL, 300).unwrap()
        );
        assert_same(&source.store, &store);
    }

    #[test]
    fn a_replica_catches_up_past_compaction_in_small_pages() {
        let mut source = Source::new(12);
        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        source.record(10_000, |_| {});
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 4096);
        let behind = replica.cursor().keys.unwrap().1;
        for _ in 0..4 {
            source.record(30_000, |_| {});
        }
        let reader = Reader::open(source.store.clone()).unwrap();
        assert!(
            reader.oldest().unwrap() > behind,
            "the replica's keyframe is gone"
        );
        sync(&mut replica, |c, n| reader.records_since(c, n), 4096);
        assert_eq!(
            replica.restore(&Target::FULL, 300).unwrap(),
            source.rec.restore(&Target::FULL, 300).unwrap()
        );
        assert_same(&source.store, &store);
    }

    #[test]
    fn a_replica_feeds_a_replica_and_continues_after_reopening() {
        let mut source = Source::new(13);
        let (first_store, second_store) = (MemStore::default(), MemStore::default());
        let mut first = Replica::open(first_store.clone()).unwrap();
        let mut second = Replica::open(second_store.clone()).unwrap();
        for _ in 0..4 {
            source.record(20_000, |rec| {
                sync(&mut first, |c, n| rec.records_since(c, n), 1 << 20);
            });
            sync(&mut second, |c, n| first.records_since(c, n), 8192);
            second = Replica::open(second_store.clone()).unwrap();
        }
        assert_eq!(
            second.restore(&Target::FULL, 300).unwrap(),
            source.rec.restore(&Target::FULL, 300).unwrap()
        );
        assert_same(&source.store, &first_store);
        assert_same(&source.store, &second_store);
    }

    #[test]
    fn a_clear_resets_the_history_of_replicas() {
        let store = MemStore::default();
        let options = Options {
            keyframe_micros: 0,
            block_bytes: 64,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), LOG, dims(40, 8), 1, options).unwrap();
        let lines = |n: std::ops::RangeInclusive<u32>| -> String {
            n.map(|k| format!("{k}\r\n")).collect()
        };
        let png = crate::testgen::png(25, 45, &[9; 25 * 45 * 4]);
        let image = format!(
            "\x1b_Ga=T,f=100;{}\x1b\\\r\n",
            crate::image::base64_encode(&png)
        );
        // One replica follows every call, the other joins after the clear.
        let follower_store = MemStore::default();
        let mut follower = Replica::open(follower_store.clone()).unwrap();
        let mut out = Output::default();
        for (at, bytes) in [
            (2, image),
            (3, lines(1..=30)),
            (4, "\x1b[H\x1b[2J\x1b[3J".to_owned()),
            (5, lines(31..=40)),
        ] {
            rec.output(at, bytes.as_bytes(), &mut out).unwrap();
            sync(&mut follower, |c, n| rec.records_since(c, n), 1 << 20);
        }
        assert!(
            store.list("images").unwrap().is_empty(),
            "the clear took the image"
        );
        assert_eq!(follower.row_count(), rec.row_count());
        assert_same(&store, &follower_store);

        let replica_store = MemStore::default();
        let mut replica = Replica::open(replica_store.clone()).unwrap();
        sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        assert_eq!(
            History::load(&replica_store).unwrap().origin,
            History::load(&store).unwrap().origin,
            "the erased rows never reach the replica"
        );
        assert!(replica_store.list("images").unwrap().is_empty());
        assert_same(&store, &replica_store);

        rec.output(6, lines(41..=50).as_bytes(), &mut out).unwrap();
        sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        assert_same(&store, &replica_store);
        let again = Replica::open(replica_store.clone()).unwrap();
        assert_eq!(again.cursor(), replica.cursor());
        sync(&mut follower, |c, n| rec.records_since(c, n), 1 << 20);
        assert_same(&store, &follower_store);
    }

    /// `records` with every keyframe marked as another engine version's and
    /// its state undecodable here.
    fn foreign(mut records: Vec<u8>) -> Vec<u8> {
        let (frames, _) = log::frames(&records);
        let keys: Vec<usize> = frames
            .iter()
            .filter(|f| f.kind == KEYFRAME)
            .map(|f| f.payload.as_ptr() as usize - records.as_ptr() as usize)
            .collect();
        for at in keys {
            log::mark_other_engine(&mut records[at..], true);
        }
        records
    }

    #[test]
    fn a_replica_holds_another_engines_log_without_replaying_it() {
        let mut source = Source::new(14);
        let at = source.tick();
        source.rec.annotate(at, "command", "sh").unwrap();
        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        let mut live = Vec::new();
        for _ in 0..3 {
            source.record(20_000, |rec| {
                let since = |c: &Cursor, n| rec.records_since(c, n).map(|(r, c)| (foreign(r), c));
                live.extend(sync(&mut replica, since, 1 << 20));
            });
        }
        let other = ENGINE_VERSION + 1;
        assert!(live.is_empty(), "no live output without a replay");
        assert!(!replica.replays());
        assert_eq!(replica.engine(), Some(other));
        let refused = replica.restore(&Target::FULL, 10);
        assert!(matches!(refused, Err(Error::OtherEngine { found }) if found == other));
        assert_eq!(replica.position(), source.rec.position());
        assert_eq!(replica.row_count(), source.rec.row_count());
        let rows = 0..source.rec.row_count();
        assert_eq!(
            replica.rows(rows.clone(), &Target::FULL).unwrap(),
            source.rec.rows(rows, &Target::FULL).unwrap()
        );
        assert_eq!(replica.annotations(), source.rec.annotations());

        let (ours, theirs) = (
            Reader::open(store.clone()).unwrap(),
            Reader::open(source.store.clone()).unwrap(),
        );
        assert!(matches!(
            ours.restore(&Target::FULL, 10),
            Err(Error::OtherEngine { found }) if found == other
        ));
        let oldest = theirs.oldest().unwrap();
        assert_eq!(
            ours.events(oldest, u64::MAX).unwrap(),
            theirs.events(oldest, u64::MAX).unwrap()
        );
        assert_eq!(ours.annotations().unwrap(), theirs.annotations().unwrap());

        let reopened = Replica::open(store.clone()).unwrap();
        assert!(!reopened.replays());
        assert_eq!(reopened.position(), source.rec.position());
        let mut second = Replica::open(MemStore::default()).unwrap();
        sync(&mut second, |c, n| reopened.records_since(c, n), 8192);
        assert_eq!(second.engine(), Some(other));
        assert_eq!(second.row_count(), source.rec.row_count());
    }

    #[test]
    fn a_replica_replays_from_the_keyframes_of_its_engine_on() {
        let mut source = Source::new(20);
        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        source.record(10_000, |rec| {
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        });
        assert!(replica.replays());
        source.record(10_000, |rec| {
            let since = |c: &Cursor, n| rec.records_since(c, n).map(|(r, c)| (foreign(r), c));
            sync(&mut replica, since, 1 << 20);
        });
        assert!(!replica.replays(), "a keyframe of another engine came");
        source.record(10_000, |rec| {
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        });
        assert!(replica.replays(), "a keyframe of this engine came");
        assert_eq!(
            replica.restore(&Target::FULL, 300).unwrap(),
            source.rec.restore(&Target::FULL, 300).unwrap()
        );
        assert_same(&source.store, &store);
    }

    #[test]
    fn annotations_and_the_end_reach_replicas() {
        let mut source = Source::new(19);
        let at = source.tick();
        source.rec.annotate(at, "command", "sh").unwrap();
        source.record(5_000, |_| {});
        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 4096);
        assert_eq!(replica.annotations(), source.rec.annotations());

        // Records after a reopen take their times from the stored ones.
        let mut replica = Replica::open(store.clone()).unwrap();
        let at = source.tick();
        source.rec.annotate(at, "exit", "3").unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 4096);
        assert_eq!(replica.annotations(), source.rec.annotations());
        let end = source.tick();
        source.rec.finish(end).unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 4096);
        assert_eq!(source.rec.annotations().len(), 2);
        assert_eq!(replica.annotations(), source.rec.annotations());
        assert_eq!(replica.finished(), Some(end));
        assert_same(&source.store, &store);

        let mut second = Replica::open(MemStore::default()).unwrap();
        sync(&mut second, |c, n| replica.records_since(c, n), 4096);
        assert_eq!(second.annotations(), source.rec.annotations());
        assert_eq!(second.finished(), Some(end));
        let reopened = Replica::open(store).unwrap();
        assert_eq!(reopened.annotations(), source.rec.annotations());
        assert_eq!(reopened.finished(), Some(end));
    }

    #[test]
    fn a_replica_refuses_another_log_under_the_same_name() {
        let mut first = Source::new(17);
        first.record(5_000, |_| {});
        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        sync(&mut replica, |c, n| first.rec.records_since(c, n), 1 << 20);
        assert_eq!(replica.log(), Some(first.rec.log()));
        assert_eq!(
            Reader::open(store.clone()).unwrap().log().unwrap(),
            first.rec.log()
        );

        // A new log where the first one was, as after a reboot.
        let mut second = Source::new(18);
        second.record(5_000, |_| {});
        let refused = second.rec.records_since(&replica.cursor(), 1 << 20);
        assert!(
            matches!(refused, Err(Error::OtherLog { found }) if found == second.rec.log()),
            "{refused:?}"
        );
        let (records, _) = second
            .rec
            .records_since(&Cursor::default(), 1 << 20)
            .unwrap();
        let applied = replica.apply(&records, &mut Output::default());
        assert!(
            matches!(applied, Err(Error::OtherLog { found }) if found == second.rec.log()),
            "{applied:?}"
        );
        assert_same(&first.store, &store);
        let reopened = Replica::open(store.clone()).unwrap();
        assert_eq!(
            reopened.restore(&Target::FULL, 100).unwrap(),
            first.rec.restore(&Target::FULL, 100).unwrap()
        );
        assert_eq!(
            reopened.restore(&Target::FULL, 0).unwrap().log,
            first.rec.log()
        );
    }

    #[test]
    fn records_of_kinds_a_version_does_not_know_go_by_their_class() {
        let mut source = Source::new(16);
        source.record(5_000, |_| {});
        // An optional raw record, as a newer recorder writes one between
        // output: its time is the record's before it.
        let newest = *log::numbers(&source.store, "replay", "")
            .unwrap()
            .last()
            .unwrap();
        let path = replay_path(newest);
        let mut optional = Vec::new();
        log::record(150, 0, Some(0), b"newer", &mut optional);
        source.store.append(&path, &optional).unwrap();
        let at = source.tick();
        source
            .rec
            .output(at, b"after\r\n", &mut Output::default())
            .unwrap();

        let store = MemStore::default();
        let mut replica = Replica::open(store.clone()).unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 1 << 20);
        let raw = |s: &MemStore| s.read_at(&path, 0, u64::MAX).unwrap();
        assert!(
            raw(&store).windows(optional.len()).any(|w| w == optional),
            "the replica stores it"
        );
        assert_eq!(raw(&store), raw(&source.store));
        assert_same(&source.store, &store);
        Recorder::open(source.store.clone(), small()).unwrap();

        // An optional kind of the stream alone is skipped.
        let cursor = replica.cursor();
        let mut stream_only = Vec::new();
        push(&mut stream_only, 200, &[b"newer"]);
        replica.apply(&stream_only, &mut Output::default()).unwrap();
        assert_eq!(replica.cursor(), cursor);

        let mut required = Vec::new();
        push(&mut required, 100, &[b"newer"]);
        let applied = replica.apply(&required, &mut Output::default());
        assert!(
            matches!(applied, Err(Error::UnknownRecord { kind: 100 })),
            "{applied:?}"
        );
    }

    #[test]
    fn a_replica_ahead_of_the_log_has_diverged() {
        let mut source = Source::new(15);
        source.record(5_000, |_| {});
        let mut replica = Replica::open(MemStore::default()).unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 1 << 20);
        let fresh = Source::new(15);
        assert!(matches!(
            fresh.rec.records_since(&replica.cursor(), 1 << 20),
            Err(Error::Diverged)
        ));
    }

    /// Lines `numbers`, each in its own call, with an image after every
    /// 40th.
    fn numbered(source: &mut Source, numbers: std::ops::Range<u32>) {
        let png = crate::testgen::png(10, 30, &[9; 10 * 30 * 4]);
        let image = format!(
            "\x1b_Ga=T,f=100;{}\x1b\\\r\n",
            crate::image::base64_encode(&png)
        );
        for n in numbers {
            let mut bytes = format!("{n}\r\n");
            if n % 40 == 0 {
                bytes.push_str(&image);
            }
            let at = source.tick();
            source
                .rec
                .output(at, bytes.as_bytes(), &mut Output::default())
                .unwrap();
        }
    }

    #[test]
    fn a_release_keeps_the_placements_kept_rows_show() {
        let mut source = Source::new(22);
        numbered(&mut source, 1..400);
        let png = crate::testgen::png(10, 2000, &[7; 10 * 2000 * 4]);
        let tall = format!(
            "\x1b_Ga=T,f=100;{}\x1b\\\r\n",
            crate::image::base64_encode(&png)
        );
        let at = source.tick();
        source
            .rec
            .output(at, tall.as_bytes(), &mut Output::default())
            .unwrap();
        numbered(&mut source, 401..439);
        let reader = Reader::open(source.store.clone()).unwrap();
        let rows = reader.row_count().unwrap();
        let last = reader.placement_count().unwrap() - 1;
        let shown: Vec<u64> = reader
            .row_records(0..rows)
            .unwrap()
            .iter()
            .filter(|r| r.row.images.iter().any(|m| m.placement == last))
            .map(|r| r.id)
            .collect();
        assert!(shown.len() > 50, "a tall image: {shown:?}");

        // Every row before the image's last one may go, but its placement
        // stays with the block that holds it.
        let first = source.rec.release(shown[shown.len() - 1]).unwrap();
        assert!(
            first > 0 && first <= shown[0],
            "{first}, image at {}",
            shown[0]
        );
        for row in reader.row_records(first..rows).unwrap() {
            for mark in &row.row.images {
                let placement = reader
                    .placements(mark.placement..mark.placement + 1)
                    .unwrap();
                assert_eq!(placement.len(), 1, "row {} lost its placement", row.id);
                reader.image(&placement[0].placement.image).unwrap();
            }
        }
    }

    #[test]
    fn a_release_keeps_offsets_so_replicas_past_it_go_on() {
        let mut source = Source::new(21);
        numbered(&mut source, 1..100);
        let mut behind = Replica::open(MemStore::default()).unwrap();
        sync(&mut behind, |c, n| source.rec.records_since(c, n), 1 << 20);
        numbered(&mut source, 100..600);
        let ahead_store = MemStore::default();
        let mut ahead = Replica::open(ahead_store.clone()).unwrap();
        sync(&mut ahead, |c, n| source.rec.records_since(c, n), 1 << 20);

        let rows = source.rec.row_count();
        let first = source.rec.release(rows - 50).unwrap();
        assert!(first > 0 && first <= rows - 50, "{first} of {rows}");
        let reader = Reader::open(source.store.clone()).unwrap();
        assert_eq!(reader.history_start().unwrap(), first);
        let kept = reader.row_records(0..rows).unwrap();
        assert_eq!(kept.first().map(|r| r.id), Some(first));
        let copy = Reader::open(ahead_store.clone()).unwrap();
        assert_eq!(copy.row_records(first..rows).unwrap(), kept);
        // Every placement a kept row shows was kept, with its image.
        for mark in kept.iter().flat_map(|r| &r.row.images) {
            let placement = reader
                .placements(mark.placement..mark.placement + 1)
                .unwrap();
            let image = placement[0].placement.image;
            assert_eq!(reader.image(&image).unwrap(), copy.image(&image).unwrap());
        }
        let scrollback = rows - first;
        assert_eq!(
            reader.restore(&Target::FULL, scrollback).unwrap(),
            source.rec.restore(&Target::FULL, scrollback).unwrap()
        );
        assert_eq!(
            source.rec.restore(&Target::FULL, scrollback).unwrap(),
            ahead.restore(&Target::FULL, scrollback).unwrap()
        );

        // A replica past the dropped blocks goes on; one before them cannot.
        numbered(&mut source, 600..800);
        sync(&mut ahead, |c, n| source.rec.records_since(c, n), 1 << 20);
        assert_eq!(ahead.row_count(), source.rec.row_count());
        assert!(ahead.history_start() < first, "the replica keeps its copy");
        assert!(matches!(
            source.rec.records_since(&behind.cursor(), 1 << 20),
            Err(Error::Released { first_row }) if first_row == first
        ));
        // A new replica gets what is left.
        let fresh_store = MemStore::default();
        let mut fresh = Replica::open(fresh_store.clone()).unwrap();
        sync(&mut fresh, |c, n| source.rec.records_since(c, n), 8192);
        assert_eq!(fresh.history_start(), first);
        assert_same(&source.store, &fresh_store);
        Recorder::open(source.store.clone(), small()).unwrap();

        // A replica releases its own copy and still follows.
        assert_eq!(ahead.release(first).unwrap(), first);
        assert!(Replica::open(ahead_store.clone()).unwrap().history_start() == first);
        numbered(&mut source, 800..900);
        sync(&mut ahead, |c, n| source.rec.records_since(c, n), 1 << 20);
        assert_eq!(ahead.row_count(), source.rec.row_count());
    }

    #[test]
    fn a_release_before_the_rows_a_replica_holds_leaves_it_following() {
        let mut source = Source::new(23);
        let fresh = Replica::open(MemStore::default()).unwrap();
        assert_eq!(source.rec.rows_held(&fresh.cursor()).unwrap(), 0);
        numbered(&mut source, 1..300);
        let mut replica = Replica::open(MemStore::default()).unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 1 << 20);
        numbered(&mut source, 300..700);

        let held = source.rec.rows_held(&replica.cursor()).unwrap();
        assert!(held > 0 && held <= replica.row_count(), "{held}");
        let first = source.rec.release(held).unwrap();
        assert!(first > 0 && first <= held, "{first} of {held}");
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 1 << 20);
        assert_eq!(replica.row_count(), source.rec.row_count());
        assert_eq!(replica.history_start(), 0, "the replica keeps its copy");
        // A copy of another log holds none of this one.
        let other = Source::new(24);
        assert_eq!(other.rec.rows_held(&replica.cursor()).unwrap(), 0);
    }

    #[test]
    fn a_replica_shows_the_status_its_recorder_shows() {
        let mut source = Source::new(25);
        let at = source.tick();
        let bytes =
            b"\x1b]2;build\x07\x1b]1;b\x07\x1b]7;file://h/src\x07\x1b]1337;SetUserVar=job=MQ==\x07";
        source
            .rec
            .output(at, bytes, &mut Output::default())
            .unwrap();
        let status = source.rec.status();
        assert_eq!(
            (status.title.as_str(), status.icon.as_str()),
            ("build", "b")
        );
        assert_eq!(status.cwd.as_deref(), Some("file://h/src"));
        assert_eq!(
            status.user_vars.get("job").map(String::as_str),
            Some("MQ==")
        );
        let mut replica = Replica::open(MemStore::default()).unwrap();
        sync(&mut replica, |c, n| source.rec.records_since(c, n), 1 << 20);
        assert_eq!(replica.status(), Some(status));
    }

    mod release {
        use super::*;

        fn lines(range: std::ops::RangeInclusive<u64>) -> Vec<u8> {
            range
                .flat_map(|n| format!("{n}\r\n").into_bytes())
                .collect()
        }

        /// A kitty command with a PNG of `w x h` pixels of value `v`.
        fn kitty(keys: &str, w: u32, h: u32, v: u8) -> Vec<u8> {
            let png = crate::testgen::png(w, h, &vec![v; (w * h * 4) as usize]);
            let b64 = crate::image::base64_encode(&png);
            format!("\x1b_G{keys},f=100;{b64}\x1b\\").into_bytes()
        }

        /// A recorder whose blocks seal every few rows.
        fn recorder(store: &MemStore) -> Recorder<MemStore> {
            let options = Options {
                keyframe_micros: 0,
                block_bytes: 64,
                ..Options::default()
            };
            Recorder::create(store.clone(), LOG, dims(40, 8), 1, options).unwrap()
        }

        fn output(rec: &mut Recorder<MemStore>, bytes: &[u8]) {
            rec.output(2, bytes, &mut Output::default()).unwrap();
        }

        #[test]
        fn rows_still_on_screen_keep_their_placement() {
            let store = MemStore::default();
            let mut rec = recorder(&store);
            output(&mut rec, &lines(1..=7));
            output(&mut rec, &kitty("a=T", 10, 30, 9));
            output(&mut rec, b"\r\na\r\nb\r\nc");
            rec.release(rec.row_count()).unwrap();
            // The image's rows freeze after the release.
            output(&mut rec, &lines(100..=120));
            let reader = Reader::open(store.clone()).unwrap();
            let rows = reader.row_count().unwrap();
            reader.rows(0..rows, &Target::FULL).unwrap();
            rec.rows(0..rows, &Target::FULL).unwrap();
            for _ in 0..70 {
                output(&mut rec, &kitty("a=T", 10, 10, 1));
                output(&mut rec, b"\r\n");
            }
            rec.restore(&Target::FULL, 1_000).unwrap();
            reader.restore(&Target::FULL, 1_000).unwrap();
        }

        #[test]
        fn an_image_sent_again_after_its_release_is_stored_again() {
            let store = MemStore::default();
            let mut rec = recorder(&store);
            let logo = kitty("a=T", 10, 30, 9);
            output(&mut rec, &logo);
            output(&mut rec, b"\x1b_Ga=d\x1b\\");
            output(&mut rec, &lines(1..=50));
            let replica_store = MemStore::default();
            let mut replica = Replica::open(replica_store.clone()).unwrap();
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
            rec.release(rec.row_count()).unwrap();
            assert!(store.list("images").unwrap().is_empty());
            // The replica keeps its images through its own release.
            replica
                .release(rec.rows_held(&replica.cursor()).unwrap())
                .unwrap();
            assert_eq!(replica_store.list("images").unwrap().len(), 1);
            output(&mut rec, &logo);
            assert_eq!(store.list("images").unwrap().len(), 1);
            rec.restore(&Target::FULL, 0).unwrap();
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
            replica.restore(&Target::FULL, 0).unwrap();
        }

        #[test]
        fn a_new_replica_of_a_released_log_gets_the_images_the_screen_needs() {
            let store = MemStore::default();
            let mut rec = recorder(&store);
            // Transmitted under id 5, placed only later.
            output(&mut rec, &kitty("a=t,i=5", 10, 30, 9));
            output(&mut rec, &lines(1..=50));
            rec.release(rec.row_count()).unwrap();
            let mut replica = Replica::open(MemStore::default()).unwrap();
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
            replica.restore(&Target::FULL, 0).unwrap();
            output(&mut rec, b"\x1b_Ga=p,i=5\x1b\\\r\n");
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
            assert_eq!(
                replica.restore(&Target::FULL, 0).unwrap(),
                rec.restore(&Target::FULL, 0).unwrap()
            );
        }
    }

    mod durability {
        use super::*;
        use std::sync::{Arc, Mutex};

        /// Puts and removes are durable at once, appends and truncates only
        /// after `sync`: what a power loss leaves of a `DirStore`.
        #[derive(Clone, Default)]
        struct PowerLoss {
            live: MemStore,
            durable: Arc<Mutex<MemStore>>,
        }

        impl PowerLoss {
            /// What a power loss now leaves.
            fn lose_power(&self) -> MemStore {
                self.durable.lock().unwrap().snapshot()
            }
        }

        impl Store for PowerLoss {
            fn list(&self, dir: &str) -> std::io::Result<Vec<String>> {
                self.live.list(dir)
            }

            fn size(&self, path: &str) -> std::io::Result<Option<u64>> {
                self.live.size(path)
            }

            fn read_at(&self, path: &str, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
                self.live.read_at(path, offset, len)
            }

            fn append(&self, path: &str, bytes: &[u8]) -> std::io::Result<()> {
                self.live.append(path, bytes)
            }

            fn put(&self, path: &str, bytes: &[u8]) -> std::io::Result<()> {
                self.durable.lock().unwrap().put(path, bytes)?;
                self.live.put(path, bytes)
            }

            fn truncate(&self, path: &str, len: u64) -> std::io::Result<()> {
                self.live.truncate(path, len)
            }

            fn remove(&self, path: &str) -> std::io::Result<()> {
                self.durable.lock().unwrap().remove(path)?;
                self.live.remove(path)
            }

            fn sync(&self) -> std::io::Result<()> {
                *self.durable.lock().unwrap() = self.live.snapshot();
                Ok(())
            }
        }

        fn follow<S: Store>(
            replica: &mut Replica<S>,
            since: impl Fn(&Cursor, u64) -> Result<(Vec<u8>, Cursor)>,
        ) {
            loop {
                let (records, _) = since(&replica.cursor(), 1 << 20).unwrap();
                if records.is_empty() {
                    return;
                }
                replica.apply(&records, &mut Output::default()).unwrap();
            }
        }

        fn lines(range: std::ops::RangeInclusive<u64>) -> Vec<u8> {
            range
                .flat_map(|n| format!("{n}\r\n").into_bytes())
                .collect()
        }

        #[test]
        fn a_synced_replica_keeps_what_it_acknowledged_through_a_power_loss() {
            let store = MemStore::default();
            let options = Options {
                keyframe_micros: 0,
                block_bytes: 256,
                ..Options::default()
            };
            let mut rec = Recorder::create(store.clone(), LOG, dims(40, 8), 1, options).unwrap();
            rec.output(2, &lines(1..=300), &mut Output::default())
                .unwrap();
            let hub = PowerLoss::default();
            let mut replica = Replica::open(hub.clone()).unwrap();
            follow(&mut replica, |c, n| rec.records_since(c, n));
            replica.sync().unwrap();
            let held = rec.rows_held(&replica.cursor()).unwrap();
            assert!(held > 0);
            rec.release(held).unwrap();
            let mut reopened = Replica::open(hub.lose_power()).unwrap();
            assert!(reopened.row_count() >= held);
            follow(&mut reopened, |c, n| rec.records_since(c, n));
            assert_eq!(reopened.row_count(), rec.row_count());
        }

        #[test]
        fn a_recorder_opens_what_a_power_loss_leaves() {
            let options = Options {
                keyframe_rows: 10,
                keyframe_micros: 0,
                ..Options::default()
            };
            let store = PowerLoss::default();
            let mut rec =
                Recorder::create(store.clone(), LOG, dims(40, 8), 1, options.clone()).unwrap();
            rec.output(2, &lines(1..=40), &mut Output::default())
                .unwrap();
            Recorder::open(store.lose_power(), options).unwrap();
        }

        #[test]
        fn a_resolution_nothing_read_never_reaches_a_replica() {
            let store = MemStore::default();
            let mut rec =
                Recorder::create(store.clone(), LOG, dims(40, 8), 1, Options::default()).unwrap();
            rec.output(2, b"first\r\n", &mut Output::default()).unwrap();
            // A crash between a resolution and the output that read it.
            let newest = *log::numbers(&store, "replay", "").unwrap().last().unwrap();
            let path = replay_path(newest);
            let (_, raw_at) = log::read_key_head(&store, newest).unwrap();
            let (records, _) = log::read_records(&store, &path, raw_at).unwrap();
            let mut resolved = Vec::new();
            let payload = log::resolved_payload(Some(b"ab"));
            let last_at = records.last().unwrap().at_micros;
            log::record(log::RESOLVED, 3, Some(last_at), &payload, &mut resolved);
            store.append(&path, &resolved).unwrap();
            drop(rec);
            let mut replica = Replica::open(MemStore::default()).unwrap();
            let reader = Reader::open(store.clone()).unwrap();
            follow(&mut replica, |c, n| reader.records_since(c, n));
            // Opening cuts the resolution; output of its length follows.
            let mut rec = Recorder::open(store.clone(), Options::default()).unwrap();
            rec.output(3, b"X\r\n", &mut Output::default()).unwrap();
            rec.output(4, b"more\r\n", &mut Output::default()).unwrap();
            follow(&mut replica, |c, n| rec.records_since(c, n));
            assert_eq!(replica.position(), rec.position());
            assert_eq!(
                replica.restore(&Target::FULL, 10).unwrap(),
                rec.restore(&Target::FULL, 10).unwrap()
            );
        }
    }

    #[test]
    fn a_replica_that_skips_output_says_its_screen_restarted() {
        let options = Options {
            raw_rows: 10,
            keyframe_rows: 5,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec = Recorder::create(MemStore::default(), LOG, dims(40, 30), 1, options).unwrap();
        let lines = |from: u32, to: u32| -> Vec<u8> {
            (from..to)
                .flat_map(|n| format!("{n}\r\n").into_bytes())
                .collect()
        };
        let mut out = Output::default();
        rec.output(2, &lines(0, 40), &mut out).unwrap();
        let mut replica = Replica::open(MemStore::default()).unwrap();
        sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        // Following along, the screen goes on.
        rec.output(3, &lines(40, 45), &mut out).unwrap();
        let (page, _) = rec.records_since(&replica.cursor(), 1 << 20).unwrap();
        replica.apply(&page, &mut out).unwrap();
        assert!(!out.signals.contains(&Signal::Restarted));
        // Compaction passes the replica by while it is away.
        for k in 0..20u32 {
            let at = 4 + u64::from(k);
            rec.output(at, &lines(100 + 5 * k, 105 + 5 * k), &mut out)
                .unwrap();
        }
        let mut restarted = false;
        loop {
            let (page, _) = rec.records_since(&replica.cursor(), 1 << 20).unwrap();
            if page.is_empty() {
                break;
            }
            replica.apply(&page, &mut out).unwrap();
            restarted |= out.signals.contains(&Signal::Restarted);
        }
        assert!(restarted);
        assert_eq!(
            replica.restore(&Target::FULL, 0).unwrap(),
            rec.restore(&Target::FULL, 0).unwrap()
        );
    }

    /// Records from a sender that lies, repeats itself or is newer.
    mod received {
        use super::*;

        fn synced() -> (MemStore, Recorder<MemStore>, Replica<MemStore>) {
            let store = MemStore::default();
            let rec =
                Recorder::create(store.clone(), LOG, dims(40, 8), 1, Options::default()).unwrap();
            let mut replica = Replica::open(MemStore::default()).unwrap();
            sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
            (store, rec, replica)
        }

        #[test]
        fn a_page_applied_twice_is_refused() {
            let (_, mut rec, mut replica) = synced();
            rec.output(2, b"world\r\n", &mut Output::default()).unwrap();
            let (page, _) = rec.records_since(&replica.cursor(), 1 << 20).unwrap();
            replica.apply(&page, &mut Output::default()).unwrap();
            let mut out = Output::default();
            assert!(matches!(
                replica.apply(&page, &mut out),
                Err(Error::InvalidRecords)
            ));
            assert_eq!(out.shared, b"");
            assert_eq!(replica.position(), rec.position());
        }

        #[test]
        fn a_claimed_length_allocates_nothing_its_frame_lacks() {
            let (store, _, mut replica) = synced();
            let mut zstd = Vec::new();
            history::compress(&[], &mut zstd);
            let mut block = vec![0xb1];
            for v in [0u64, 0, 0, 0, 0, 0, 0, 0, 1 << 30, zstd.len() as u64] {
                crate::codec::put_varint(v, &mut block);
            }
            block.extend_from_slice(&zstd);
            let mut records = Vec::new();
            push(&mut records, BLOCK, &[&block]);
            let mut key = log::read_keyframe_bytes(&store, 0).unwrap();
            key[80..88].copy_from_slice(&(1u64 << 30).to_le_bytes());
            let mut keyframe = Vec::new();
            push(&mut keyframe, KEYFRAME, &[&key]);
            for records in [records, keyframe] {
                let (applied, largest) =
                    crate::testalloc::largest(|| replica.apply(&records, &mut Output::default()));
                assert!(applied.is_err());
                assert!(largest < 16 << 20, "{largest}");
            }
        }

        #[test]
        fn a_lying_header_is_invalid() {
            let (store, _, _) = synced();
            let mut head = History::load(&store).unwrap().head.clone();
            head[44..52].copy_from_slice(&u64::MAX.to_le_bytes());
            let mut records = Vec::new();
            push(&mut records, RESET, &[&head]);
            let mut replica = Replica::open(MemStore::default()).unwrap();
            assert!(matches!(
                replica.apply(&records, &mut Output::default()),
                Err(Error::InvalidRecords)
            ));
        }

        #[test]
        fn a_newer_history_kind_is_unknown_not_corrupt() {
            let (store, _, mut replica) = synced();
            let head = History::load(&store).unwrap().head.clone();
            let mut tail = replica.cursor().tail.to_le_bytes().to_vec();
            if replica.cursor().tail == 0 {
                tail.extend_from_slice(&head[28..36]);
                tail.extend_from_slice(&head[44..76]);
            }
            // A history record of required kind 100.
            tail.extend_from_slice(&[2, 100, 0]);
            let mut records = Vec::new();
            push(&mut records, TAIL, &[&tail]);
            assert!(matches!(
                replica.apply(&records, &mut Output::default()),
                Err(Error::UnknownRecord { kind: 100 })
            ));
        }
    }
}
