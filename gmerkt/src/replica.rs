//! Copies of a log on other nodes.
//!
//! A log travels as a stream of records. A replica says how far it holds the
//! log with a [`Cursor`]; `records_since` of the recorder, a reader or
//! another replica answers with the records it lacks, and [`Replica::apply`]
//! stores them and replays their raw output with the recorder's engine. The
//! replica then serves restores and a live stream itself, and everything
//! else through a `Reader` on its store.
//!
//! A record is framed as in the raw log, `head: varint` (`payload len << 4 |
//! kind`), `at: varint` and the payload, and the raw records travel as their
//! file holds them. A raw record's `at` is relative to the record before it
//! in its file; the stream does not decode it. The other kinds, with `at` 0:
//!
//! - keyframe (8): a keyframe as stored; the raw log after it follows.
//! - row (9), placement (10): the cursor's next row or placement as its key
//!   and `at_micros` varints and its body as a segment frame holds it.
//! - image (11): the 32-byte hash, then the WebP bytes; the hash alone for
//!   an image compaction removed since, which keeps its index entry.
//! - trim (12): a `u64 LE` output position; the keyframes and raw output
//!   before it are gone.
//! - erase (13): `u64 LE` rows, `u64 LE` placements: the rows and
//!   placements before them are gone (ED 3 erased the history).
//!
//! The images, placements and rows a replica lacks come first, in their
//! order, then the raw output, so a replica never holds output whose images
//! it lacks. A replica drops the rows and placements before a keyframe's
//! history boundary as the recorder does; it keeps the images.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::encode::Target;
use crate::error::{Error, Result, StoreContext, StoreError, StoreOp};
use crate::image::{ImageHash, Replay};
use crate::log::{
    self, ERASE, FOCUS, IMAGE, KEYFRAME, OUTPUT, PLACEMENT, PlacementRecord, RESIZE, RESOLVED, ROW,
    RowRecord, SegmentWriter, TERMINAL, TRIM, image_path, key_path, out_path, u64_at,
};
use crate::reader::{Restore, replay_newest, restore_term};
use crate::recorder::{Options, check};
use crate::store::Store;
use crate::term::{ENGINE_VERSION, Effect, Output, Term};

/// Placements and rows read from the store at once.
const BATCH: u64 = 256;
/// Raw log bytes read from the store at once, at least.
const RAW_READ: u64 = 64 << 10;

/// How far a replica holds a log; the records it lacks start there. Every
/// field only grows, except that a trim drops keyframes. New fields may come
/// in minor versions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Cursor {
    /// The output positions of the oldest and the newest keyframe; `None`
    /// before the first keyframe.
    pub keys: Option<(u64, u64)>,
    /// Bytes of the newest keyframe's raw log.
    pub raw: u64,
    pub rows: u64,
    pub placements: u64,
    pub images: u64,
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

/// The records of `store` that a replica at `cursor` lacks: at least one and
/// about `max_bytes` of them unless it lacks none, and the cursor after them.
pub(crate) fn records_since(
    store: &impl Store,
    cursor: &Cursor,
    max_bytes: u64,
) -> Result<(Vec<u8>, Cursor)> {
    let mut c = *cursor;
    let mut out = Vec::new();
    let full = |out: &Vec<u8>| !out.is_empty() && out.len() as u64 >= max_bytes;

    let placements = log::count::<PlacementRecord>(store)?;
    let rows = log::count::<RowRecord>(store)?;
    if c.images > log::image_count(store)? || c.placements > placements || c.rows > rows {
        return Err(Error::Diverged);
    }
    for hash in log::image_hashes(store, c.images)? {
        if full(&out) {
            return Ok((out, c));
        }
        let path = image_path(&hash);
        if store.size(&path).at(StoreOp::Size, &path)?.is_some() {
            push(&mut out, IMAGE, &[&hash.0, &log::read_image(store, &hash)?]);
        } else {
            push(&mut out, IMAGE, &[&hash.0]);
        }
        c.images += 1;
    }
    // Records compaction removed after an erased history are skipped.
    let first_placement = log::first::<PlacementRecord>(store)?;
    let first_row = log::first::<RowRecord>(store)?;
    if c.placements < first_placement || c.rows < first_row {
        if full(&out) {
            return Ok((out, c));
        }
        c.rows = c.rows.max(first_row);
        c.placements = c.placements.max(first_placement);
        push(
            &mut out,
            ERASE,
            &[&c.rows.to_le_bytes(), &c.placements.to_le_bytes()],
        );
    }
    let mut body = Vec::new();
    while c.placements < placements {
        let end = (c.placements + BATCH).min(placements);
        for record in log::read::<PlacementRecord>(store, c.placements..end)? {
            if full(&out) {
                return Ok((out, c));
            }
            body.clear();
            log::encode_streamed(&record, &mut body);
            push(&mut out, PLACEMENT, &[&body]);
            c.placements += 1;
        }
    }
    while c.rows < rows {
        let end = (c.rows + BATCH).min(rows);
        for record in log::read::<RowRecord>(store, c.rows..end)? {
            if full(&out) {
                return Ok((out, c));
            }
            body.clear();
            log::encode_streamed(&record, &mut body);
            push(&mut out, ROW, &[&body]);
            c.rows += 1;
        }
    }

    let keys = log::numbers(store, "keys", "")?;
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
        let path = out_path(keys[i]);
        let size = store.size(&path).at(StoreOp::Size, &path)?.unwrap_or(0);
        if c.raw > size {
            return Err(Error::Diverged);
        }
        while c.raw < size {
            if full(&out) {
                return Ok((out, c));
            }
            let want = RAW_READ.max(max_bytes.saturating_sub(out.len() as u64));
            let bytes = store
                .read_at(&path, c.raw, want.min(size - c.raw))
                .at(StoreOp::Read, &path)?;
            let (frames, _) = log::frames(&bytes);
            if frames.is_empty() {
                // A record longer than the read, unless it is a torn tail.
                let Some((_, _, payload_len, head_len)) = log::record_head(&bytes, None) else {
                    return Ok((out, c));
                };
                let len = head_len + payload_len;
                if len > size - c.raw {
                    return Ok((out, c));
                }
                let record = store.read_at(&path, c.raw, len).at(StoreOp::Read, &path)?;
                out.extend_from_slice(&record);
                c.raw += len;
                continue;
            }
            for frame in frames {
                if full(&out) {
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

/// A copy of a recorder's log, kept current by the records the recorder (or
/// a reader or replica of it) sends. It produces no rows or keyframes of its
/// own: it stores the recorder's and replays the recorder's raw output, with
/// this engine, which must be the recorder's.
///
/// Calls block on the store, as the recorder's do. After a store error every
/// call returns `Error::Failed`: open the store again.
pub struct Replica<S: Store> {
    store: S,
    /// The screen after the applied output; `None` without a keyframe.
    term: Option<Term>,
    /// Logged reads of the image source that no output has used yet.
    replay: Replay,
    position: u64,
    next_row: u64,
    /// The first row of the history: ED 3 erased the rows before it.
    history_start: u64,
    cursor: Cursor,
    rows: SegmentWriter<RowRecord>,
    placements: SegmentWriter<PlacementRecord>,
    images: HashSet<ImageHash>,
    failed: Option<StoreError>,
    /// Raw records applied but not yet appended to `out_path`.
    raw: Vec<u8>,
    /// The raw log of the newest keyframe.
    out_path: String,
}

impl<S: Store> Replica<S> {
    /// Continues the copy in `store`, which may be empty: cuts torn tails and
    /// replays the raw output after the newest keyframe.
    pub fn open(store: S) -> Result<Self> {
        let segment_rows = Options::default().segment_rows;
        let (indexed, images) = log::stored_images(&store)?;
        let mut rows = SegmentWriter::new(&store, segment_rows)?;
        let row_count = rows.repair(&store)?;
        let mut placements = SegmentWriter::new(&store, segment_rows)?;
        let placement_count = placements.repair(&store)?;
        let mut replica = Replica {
            cursor: Cursor {
                keys: None,
                raw: 0,
                rows: row_count,
                placements: placement_count,
                images: indexed,
            },
            store,
            term: None,
            replay: Replay::default(),
            position: 0,
            next_row: 0,
            history_start: 0,
            rows,
            placements,
            images,
            failed: None,
            raw: Vec::new(),
            out_path: String::new(),
        };
        let keys = log::numbers(&replica.store, "keys", "")?;
        if let (Some(&oldest), Some(&newest)) = (keys.first(), keys.last()) {
            let r = replay_newest(&replica.store, newest)?;
            if r.head.engine != ENGINE_VERSION {
                return Err(Error::OtherEngine {
                    found: r.head.engine,
                });
            }
            let path = out_path(newest);
            match replica.store.size(&path).at(StoreOp::Size, &path)? {
                None => replica
                    .store
                    .append(&path, &[])
                    .at(StoreOp::Append, &path)?,
                Some(size) if size > r.raw_len => replica
                    .store
                    .truncate(&path, r.raw_len)
                    .at(StoreOp::Truncate, &path)?,
                Some(_) => {}
            }
            replica.term = Some(r.term);
            replica.replay = r.replay;
            replica.position = r.position;
            replica.next_row = r.next_row;
            replica.history_start = r.history_start;
            replica.cursor.keys = Some((oldest, newest));
            replica.cursor.raw = r.raw_len;
            replica.out_path = path;
        }
        Ok(replica)
    }

    /// What the replica holds; the records it lacks start there.
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    /// Output bytes applied so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Rows the replica holds.
    pub fn row_count(&self) -> u64 {
        self.cursor.rows
    }

    /// The first row of the history: ED 3 (as `clear` sends) erased the rows
    /// before it.
    pub fn history_start(&self) -> u64 {
        self.history_start
    }

    /// The screen size, once a keyframe came.
    pub fn dims(&self) -> Option<crate::term::Dimensions> {
        self.term.as_ref().map(|t| t.state().dims())
    }

    /// Rows `range`, clamped to the history and the row count, as
    /// `Reader::rows` gives them.
    pub fn rows(&self, range: std::ops::Range<u64>, target: &Target) -> Result<Vec<u8>> {
        let bounds = self.history_start..self.cursor.rows;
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
                IMAGE => {
                    let (hash, webp) = frame
                        .payload
                        .split_first_chunk::<32>()
                        .ok_or(Error::InvalidRecords)?;
                    let hash = ImageHash(*hash);
                    // A removed image, or one stored again that this
                    // replica has not removed: only the index grows.
                    if webp.is_empty() || self.images.contains(&hash) {
                        log::index_image(&self.store, &hash)?;
                    } else {
                        log::store_image(&self.store, &mut self.images, &hash, webp)?;
                    }
                    self.cursor.images += 1;
                }
                ERASE => {
                    self.flush()?;
                    let bound = |at: usize| {
                        frame
                            .payload
                            .get(at..at + 8)
                            .filter(|_| frame.payload.len() == 16)
                            .map(|b| u64_at(b, 0))
                            .ok_or(Error::InvalidRecords)
                    };
                    let (rows, placements) = (bound(0)?, bound(8)?);
                    if rows < self.cursor.rows || placements < self.cursor.placements {
                        return Err(Error::InvalidRecords);
                    }
                    if rows > self.cursor.rows {
                        self.rows.restart(&self.store, rows)?;
                        self.cursor.rows = rows;
                    }
                    if placements > self.cursor.placements {
                        self.placements.restart(&self.store, placements)?;
                        self.cursor.placements = placements;
                    }
                }
                PLACEMENT => {
                    let record: PlacementRecord =
                        log::decode_streamed(self.cursor.placements, frame.payload)
                            .ok_or(Error::InvalidRecords)?;
                    self.placements.stage_record(&record);
                    self.cursor.placements += 1;
                }
                ROW => {
                    let record: RowRecord = log::decode_streamed(self.cursor.rows, frame.payload)
                        .ok_or(Error::InvalidRecords)?;
                    self.rows.stage_record(&record);
                    self.cursor.rows += 1;
                }
                OUTPUT | RESIZE | FOCUS | RESOLVED | TERMINAL => {
                    // Rows and placements before the output that follows them.
                    self.flush_segments()?;
                    let Some(term) = &mut self.term else {
                        return Err(Error::InvalidRecords);
                    };
                    let mut next_row = self.next_row;
                    let mut history_start = self.history_start;
                    let mut sink = |e: Effect<'_>| match e {
                        Effect::Frozen { .. } => next_row += 1,
                        Effect::HistoryErased { .. } => history_start = next_row,
                        _ => {}
                    };
                    match frame.kind {
                        OUTPUT => {
                            term.feed(frame.payload, &mut self.replay, out, &mut sink);
                            self.position += frame.payload.len() as u64;
                        }
                        RESIZE => term.resize(
                            check(log::decode_dims("records", frame.payload)?)?,
                            &mut sink,
                        ),
                        TERMINAL => {
                            term.set_terminal(log::decode_terminal("records", frame.payload)?)
                        }
                        RESOLVED => self
                            .replay
                            .0
                            .push_back(log::decode_resolved("records", frame.payload)?),
                        _ => {}
                    }
                    self.next_row = next_row;
                    self.history_start = history_start;
                    self.raw.extend_from_slice(frame.whole);
                    self.cursor.raw += frame.whole.len() as u64;
                }
                KEYFRAME => {
                    self.flush()?;
                    let (head, state) = log::decode_keyframe("records", frame.payload)?;
                    if head.engine != ENGINE_VERSION {
                        return Err(Error::OtherEngine { found: head.engine });
                    }
                    if self.cursor.keys.is_some_and(|(_, k)| k >= head.position) {
                        return Err(Error::InvalidRecords);
                    }
                    let key = key_path(head.position);
                    self.store.put(&key, frame.payload).at(StoreOp::Put, &key)?;
                    self.out_path = out_path(head.position);
                    self.store
                        .append(&self.out_path, &[])
                        .at(StoreOp::Append, &self.out_path)?;
                    // A running screen goes on: it holds what a keyframe
                    // leaves out, such as the character REP repeats.
                    if self.term.is_none() || self.position != head.position {
                        self.term = Some(Term::from_state(state));
                        self.replay = Replay::default();
                        self.position = head.position;
                        self.next_row = head.next_row;
                        self.history_start = head.history_start;
                    }
                    // What the recorder dropped at this keyframe goes here too.
                    log::drop_segments::<RowRecord>(&self.store, head.history_start)?;
                    log::drop_segments::<PlacementRecord>(&self.store, head.placement_start)?;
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
                    for position in log::numbers(&self.store, "keys", "")? {
                        if position >= before {
                            kept.push(position);
                            continue;
                        }
                        let (out, key) = (out_path(position), key_path(position));
                        self.store.remove(&out).at(StoreOp::Remove, &out)?;
                        self.store.remove(&key).at(StoreOp::Remove, &key)?;
                    }
                    self.cursor.keys = kept.first().zip(kept.last()).map(|(&a, &b)| (a, b));
                    if self.cursor.keys.is_none() {
                        // Raw output may only follow the next keyframe.
                        self.term = None;
                        self.cursor.raw = 0;
                    }
                }
                _ => return Err(Error::InvalidRecords),
            }
        }
        Ok(())
    }

    fn flush_segments(&mut self) -> Result<()> {
        self.placements
            .write(&self.store, self.placements.staged())?;
        self.rows.write(&self.store, self.rows.staged())
    }

    /// Writes what `apply` staged: the raw output, then the rows and
    /// placements that came after it.
    fn flush(&mut self) -> Result<()> {
        if !self.raw.is_empty() {
            self.store
                .append(&self.out_path, &self.raw)
                .at(StoreOp::Append, &self.out_path)?;
            self.raw.clear();
        }
        self.flush_segments()
    }

    /// What a new terminal needs, as `Recorder::restore` gives it.
    pub fn restore(&self, target: &Target, history_rows: u64) -> Result<Restore> {
        let term = self.term.as_ref().ok_or(Error::Missing)?;
        // Rows the recorder has not sent yet are left out of the history.
        let end = self.next_row.min(self.cursor.rows);
        restore_term(
            &self.store,
            term,
            self.position,
            self.history_start..end,
            target,
            history_rows,
        )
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
    use crate::recorder::Recorder;
    use crate::store::MemStore;
    use crate::term::TerminalInfo;
    use crate::term::tests::dims;
    use crate::testgen::{Rng, Vocab, stream};

    /// Keyframes, compaction and segments often enough to show in a short log.
    fn small() -> Options {
        Options {
            raw_rows: 200,
            keyframe_rows: 20,
            keyframe_micros: 0,
            segment_rows: 64,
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
            let rec = Recorder::create(store.clone(), dims(60, 16), 1, small()).unwrap();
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

    /// Both stores hold the same log: rows, placements, images, raw output
    /// and the screen a restore shows.
    fn assert_same(a: &MemStore, b: &MemStore) {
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
    fn a_replica_that_joins_after_a_clear_skips_the_erased_history() {
        let store = MemStore::default();
        let options = Options {
            keyframe_micros: 0,
            segment_rows: 4,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), dims(40, 8), 1, options).unwrap();
        let lines = |n: std::ops::RangeInclusive<u32>| -> String {
            n.map(|k| format!("{k}\r\n")).collect()
        };
        let png = crate::testgen::png(25, 45, &[9; 25 * 45 * 4]);
        let image = format!(
            "\x1b_Ga=T,f=100;{}\x1b\\\r\n",
            crate::image::base64_encode(&png)
        );
        let mut out = Output::default();
        for (at, bytes) in [
            (2, image),
            (3, lines(1..=30)),
            (4, "\x1b[H\x1b[2J\x1b[3J".to_owned()),
            (5, lines(31..=40)),
        ] {
            rec.output(at, bytes.as_bytes(), &mut out).unwrap();
        }
        assert!(
            store.list("images").unwrap().is_empty(),
            "the clear took the image"
        );

        let replica_store = MemStore::default();
        let mut replica = Replica::open(replica_store.clone()).unwrap();
        sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        assert_eq!(
            log::first::<RowRecord>(&replica_store).unwrap(),
            log::first::<RowRecord>(&store).unwrap(),
            "the erased rows never reach the replica"
        );
        assert!(replica_store.list("images").unwrap().is_empty());
        assert_same(&store, &replica_store);

        rec.output(6, lines(41..=50).as_bytes(), &mut out).unwrap();
        sync(&mut replica, |c, n| rec.records_since(c, n), 1 << 20);
        assert_same(&store, &replica_store);
        let again = Replica::open(replica_store.clone()).unwrap();
        assert_eq!(again.cursor(), replica.cursor());
    }

    #[test]
    fn a_keyframe_of_another_engine_is_refused() {
        let source = Source::new(14);
        let (mut records, _) = source
            .rec
            .records_since(&Cursor::default(), u64::MAX)
            .unwrap();
        let (kind, _, _, head) = log::record_head(&records, None).unwrap();
        assert_eq!(kind, KEYFRAME);
        // The payload starts with the format version, then the engine version.
        let engine = head as usize + 1;
        assert_eq!(records[engine] as u32, ENGINE_VERSION);
        records[engine] += 1;
        let mut replica = Replica::open(MemStore::default()).unwrap();
        let applied = replica.apply(&records, &mut Output::default());
        assert!(
            matches!(applied, Err(Error::OtherEngine { found }) if found == ENGINE_VERSION + 1),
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
}
